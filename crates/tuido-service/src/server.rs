//! The Unix-socket server: one task per connection, NDJSON in and out.

use std::fs::File;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast;
use tracing::field::Empty;
use tuido_core::model::ListKey;
use tuido_core::protocol::{
    Envelope, ErrorBody, ErrorCode, Event, EventFrame, Reply, ReplyBody, Request, Response,
};

use crate::ServiceError;
use crate::metrics::Metrics;
use crate::store::{Caller, NewTodo, Notes, Store, TodoChanges};
use crate::upgrade;

/// Default and maximum number of hits returned by `Search`.
const SEARCH_DEFAULT: u32 = 20;
const SEARCH_MAX: u32 = 100;
/// Default and maximum number of activity entries returned by `GetActivity`.
pub const ACTIVITY_DEFAULT: u32 = 20;
pub const ACTIVITY_MAX: u32 = 500;

/// Shared by every connection.
pub struct State {
    pub(crate) store: Mutex<Store>,
    pub(crate) events: broadcast::Sender<Event>,
    metrics: Metrics,
}

impl State {
    pub fn new(store: Store) -> State {
        State {
            store: Mutex::new(store),
            events: broadcast::channel(256).0,
            metrics: Metrics::new(&opentelemetry::global::meter("tuido-service")),
        }
    }
}

/// Take the single-instance lock and record this process's pid in it. Held
/// for as long as the returned file lives.
pub fn acquire_lock(path: &Path) -> Result<File, ServiceError> {
    let f = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    match f.try_lock() {
        Ok(()) => {
            use std::io::Write;
            f.set_len(0)?;
            writeln!(&f, "{}", std::process::id())?;
            Ok(f)
        }
        Err(std::fs::TryLockError::WouldBlock) => Err(ServiceError::AlreadyRunning),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Bind the socket, replacing a stale socket file left by a crashed service.
pub async fn bind(socket: &Path) -> Result<UnixListener, ServiceError> {
    if socket.exists() {
        if UnixStream::connect(socket).await.is_ok() {
            return Err(ServiceError::AlreadyRunning);
        }
        std::fs::remove_file(socket)?;
    }
    Ok(UnixListener::bind(socket)?)
}

/// Why [`serve`] stopped accepting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// A signal asked the service to exit.
    Shutdown,
    /// A new binary was installed; the caller re-execs it.
    Upgrade(upgrade::Fingerprint),
}

/// How long subscriber tasks get to write `Restarting` before `serve` returns.
const RESTART_NOTICE: Duration = Duration::from_millis(200);

/// Terminal-multiplexer knowledge (herdr's `hc`). The implementation arrives
/// with the nudge work; `serve` only carries it.
pub trait Herdr: Send + Sync {}

/// What `serve` runs besides accepting connections.
#[derive(Clone)]
pub struct ServeOptions {
    /// How often the agent GC runs.
    pub gc_tick: Duration,
    /// An agent unheard from for this long is gone.
    pub timeout: Duration,
    pub herdr: Option<Arc<dyn Herdr>>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        ServeOptions {
            gc_tick: Duration::from_secs(30),
            timeout: Duration::from_secs(300),
            herdr: None,
        }
    }
}

/// Accept until `stop` resolves. On `Stop::Upgrade`, first broadcast
/// `Event::Restarting`, then wait 200 ms so subscriber tasks can write it.
pub async fn serve(
    listener: UnixListener,
    store: Store,
    options: ServeOptions,
    stop: impl Future<Output = Stop>,
) -> Result<Stop, ServiceError> {
    let state = Arc::new(State::new(store));
    // Aborted on every way out, so the GC never outlives `serve`.
    let mut gc = AbortOnDrop(Some(tokio::spawn(crate::liveness::gc_loop(
        state.clone(),
        options.gc_tick,
        options.timeout,
    ))));
    // The GC task holds an Arc<State>: join it before returning so the store
    // closes here, not later on a worker thread (the next Store::open races it).
    let result = accept_until(&listener, &state, stop).await;
    gc.stop().await;
    result
}

async fn accept_until(
    listener: &UnixListener,
    state: &Arc<State>,
    stop: impl Future<Output = Stop>,
) -> Result<Stop, ServiceError> {
    tokio::pin!(stop);
    loop {
        tokio::select! {
            why = &mut stop => {
                if let Stop::Upgrade(_) = why {
                    // No subscribers is fine.
                    let _ = state.events.send(Event::Restarting);
                    tokio::time::sleep(RESTART_NOTICE).await;
                }
                return Ok(why);
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let state = state.clone();
                tokio::spawn(async move {
                    // `e` is only I/O or serialization: it must never carry store
                    // errors (they name todos by title), since this reaches OTLP at debug.
                    if let Err(e) = connection(state, stream).await {
                        tracing::debug!("connection ended: {e}");
                    }
                });
            }
        }
    }
}

/// Aborts the task if dropped; `stop` aborts and waits for it.
struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    async fn stop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
            let _ = h.await;
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(h) = &self.0 {
            h.abort();
        }
    }
}

async fn connection(state: Arc<State>, stream: UnixStream) -> Result<(), ServiceError> {
    let _live = state.metrics.connection();
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    while let Some(line) = lines.next_line().await? {
        let env: Envelope = match serde_json::from_str(&line) {
            Ok(e) => e,
            Err(e) => {
                let body = ErrorBody {
                    code: ErrorCode::Invalid,
                    message: format!("malformed request: {e}"),
                };
                write_json(
                    &mut w,
                    &Reply {
                        id: 0,
                        body: ReplyBody::Err(body),
                        notices: Vec::new(),
                    },
                )
                .await?;
                continue;
            }
        };
        if let Request::Subscribe { key } = &env.req {
            let key = key.clone();
            // The span covers subscribing, not the stream that follows.
            let span = request_span(&env);
            let start = Instant::now();
            let rx = state.events.subscribe();
            let body = ReplyBody::Ok(Response::Subscribed);
            finish(&state.metrics, &span, env.req.kind(), None, &body, start);
            drop(span);
            write_json(
                &mut w,
                &Reply {
                    id: env.id,
                    body,
                    notices: Vec::new(),
                },
            )
            .await?;
            return stream_events(&state.metrics, rx, key, lines, w).await;
        }
        let reply = handle(&state, env);
        write_json(&mut w, &reply).await?;
    }
    Ok(())
}

/// Forward events for `key` until the client hangs up.
async fn stream_events(
    metrics: &Metrics,
    mut rx: broadcast::Receiver<Event>,
    key: ListKey,
    mut lines: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    mut w: OwnedWriteHalf,
) -> Result<(), ServiceError> {
    let _live = metrics.subscriber();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                // Input after Subscribe is ignored; EOF ends the subscription.
                if line?.is_none() {
                    return Ok(());
                }
            }
            ev = rx.recv() => match ev {
                Ok(ev) if concerns(&ev, &key) => write_json(&mut w, &EventFrame { event: ev }).await?,
                Ok(_) => {}
                // Missed events: clients refetch on any event, so the next one resyncs them.
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            }
        }
    }
}

fn concerns(ev: &Event, key: &ListKey) -> bool {
    match ev {
        Event::TodoChanged { key: k, .. }
        | Event::TodoDeleted { key: k, .. }
        | Event::NotesChanged { key: k }
        | Event::AgentsChanged { key: k } => k == key,
        Event::ListMoved { from, to } => from == key || to == key,
        Event::Restarting => true,
    }
}

async fn write_json(w: &mut OwnedWriteHalf, v: &impl serde::Serialize) -> Result<(), ServiceError> {
    let mut s = serde_json::to_string(v).map_err(|e| ServiceError::Invalid(e.to_string()))?;
    s.push('\n');
    w.write_all(s.as_bytes()).await?;
    Ok(())
}

/// Execute one request against the store and publish any resulting event.
pub fn handle(state: &State, env: Envelope) -> Reply {
    let span = request_span(&env);
    let _enter = span.enter();
    let start = Instant::now();
    let Envelope { id, actor, req, .. } = env;
    let (kind, action) = (req.kind(), change_action(&req));
    let body = match execute(state, &actor, req) {
        Ok((resp, event)) => {
            if let Some(ev) = event {
                // No subscribers is fine.
                let _ = state.events.send(ev);
            }
            ReplyBody::Ok(resp)
        }
        Err(e) => ReplyBody::Err(e.to_body()),
    };
    finish(&state.metrics, &span, kind, action, &body, start);
    Reply {
        id,
        body,
        notices: Vec::new(),
    }
}

/// The span of one request, named by its type. Carries ids, the actor and
/// the list key only: never todo text, queries, notes or error messages.
/// A child of the caller's span when the envelope has a `traceparent`.
fn request_span(env: &Envelope) -> tracing::Span {
    let kind = env.req.kind();
    let span = tracing::info_span!(
        "request",
        otel.name = kind,
        request.type = kind,
        actor = env.actor.as_str(),
        list.project = Empty,
        list.branch = Empty,
        outcome = Empty,
        error.code = Empty,
        otel.status_code = Empty,
    );
    if let Some(key) = env.req.list_key() {
        span.record("list.project", key.project.as_str());
        if let Some(b) = &key.branch {
            span.record("list.branch", b.as_str());
        }
    }
    if let Some(tp) = env.traceparent.as_deref() {
        tuido_core::telemetry::set_remote_parent(&span, tp);
    }
    span
}

/// Record the outcome on the span (the error code, never its message) and
/// count the request and any change.
fn finish(
    metrics: &Metrics,
    span: &tracing::Span,
    kind: &'static str,
    action: Option<&'static str>,
    body: &ReplyBody,
    start: Instant,
) {
    let outcome = match body {
        ReplyBody::Ok(_) => "ok",
        ReplyBody::Err(e) => {
            let code = e.code.as_str();
            span.record("error.code", code);
            span.record("otel.status_code", "ERROR");
            code
        }
    };
    span.record("outcome", outcome);
    metrics.request(kind, outcome, start.elapsed().as_secs_f64() * 1000.0);
    if let (Some(action), ReplyBody::Ok(resp)) = (action, body) {
        let status = match resp {
            Response::Todo { todo } => Some(todo.effective_status()),
            _ => None,
        };
        metrics.todo_changed(action, status);
    }
}

/// The `tuido.todos.changed` action of a request that changes a todo:
/// "added" | "status" (UpdateTodo with status set) | "moved" | "deleted" |
/// "linked" | "unlinked". `None` otherwise.
pub(crate) fn change_action(req: &Request) -> Option<&'static str> {
    match req {
        Request::AddTodo { .. } => Some("added"),
        Request::UpdateTodo {
            status: Some(_), ..
        } => Some("status"),
        Request::MoveTodo { .. } => Some("moved"),
        Request::DeleteTodo { .. } => Some("deleted"),
        Request::AddLink { .. } => Some("linked"),
        Request::RemoveLink { .. } => Some("unlinked"),
        _ => None,
    }
}

fn execute(
    state: &State,
    actor: &str,
    req: Request,
) -> Result<(Response, Option<Event>), ServiceError> {
    let mut store = state
        .store
        .lock()
        .map_err(|_| ServiceError::Invalid("store lock poisoned".into()))?;
    // Task 6 wires the envelope's agent through; until then everyone is the user.
    let caller = Caller { actor, agent: None };
    Ok(match req {
        Request::Ping => (Response::Pong, None),
        Request::Version => (
            Response::Version {
                protocol: tuido_core::protocol::PROTOCOL_VERSION,
            },
            None,
        ),
        Request::GetList { key } => {
            let (list, todos) = store.get_list(&key)?;
            (Response::List { list, todos }, None)
        }
        Request::AddTodo {
            key,
            parent_id,
            title,
            note,
            url,
            description,
            blocks,
        } => {
            let new = NewTodo {
                parent_id: parent_id.as_deref(),
                title: &title,
                note: note.as_deref(),
                url: url.as_deref(),
                description: description.as_deref(),
                blocks: blocks.as_deref(),
            };
            let todo = store.add_todo(&key, new, actor)?;
            changed(key, todo)
        }
        Request::UpdateTodo {
            key,
            id,
            title,
            note,
            status,
            url,
            description,
        } => {
            let ch = TodoChanges {
                title: title.as_deref(),
                note: note.as_deref(),
                status,
                url: url.as_deref(),
                description: description.as_deref(),
            };
            let todo = store.update_todo(&key, &id, ch, caller)?;
            changed(key, todo)
        }
        Request::MoveTodo {
            key,
            id,
            parent_id,
            position,
        } => {
            let todo = store.move_todo(&key, &id, parent_id.as_deref(), position, caller)?;
            changed(key, todo)
        }
        Request::DeleteTodo { key, id } => {
            store.delete_todo(&key, &id, caller)?;
            (
                Response::Deleted { id: id.clone() },
                Some(Event::TodoDeleted { key, id }),
            )
        }
        Request::GetActivity { key, limit } => {
            let limit = limit.unwrap_or(ACTIVITY_DEFAULT).min(ACTIVITY_MAX);
            (
                Response::Activity {
                    entries: store.activity(&key, limit)?,
                },
                None,
            )
        }
        Request::MoveList { from, to } => {
            store.move_list(&from, &to, actor)?;
            (Response::ListMoved, Some(Event::ListMoved { from, to }))
        }
        Request::AddLink {
            key,
            id,
            blocker_id,
        } => {
            let todo = store.add_link(&key, &id, &blocker_id, actor)?;
            changed(key, todo)
        }
        Request::RemoveLink {
            key,
            id,
            blocker_id,
        } => {
            let todo = store.remove_link(&key, &id, &blocker_id, actor)?;
            changed(key, todo)
        }
        Request::Search {
            key,
            query,
            all_lists,
            include_done,
            limit,
        } => {
            let limit = limit.unwrap_or(SEARCH_DEFAULT).min(SEARCH_MAX);
            let hits = store.search(&key, &query, all_lists, include_done, limit)?;
            (Response::SearchResults { hits }, None)
        }
        Request::GetNotes { key } => (notes_response(store.get_notes(&key)?), None),
        Request::SetNotes { key, body } => {
            let notes = store.set_notes(&key, &body, actor, Utc::now())?;
            (notes_response(notes), Some(Event::NotesChanged { key }))
        }
        // TEMPORARY (plan D task 1): task 6 implements the agent requests.
        Request::RegisterAgent { .. }
        | Request::Heartbeat { .. }
        | Request::DeregisterAgent { .. }
        | Request::ListAgents { .. }
        | Request::Unclaim { .. } => {
            return Err(tuido_core::Error::NotImplemented("agents").into());
        }
        Request::Subscribe { .. } => {
            return Err(ServiceError::Invalid(
                "Subscribe is handled per connection".into(),
            ));
        }
    })
}

fn notes_response(n: Notes) -> Response {
    Response::Notes {
        body: n.body,
        updated_at: n.updated_at,
        updated_by: n.updated_by,
    }
}

fn changed(key: ListKey, todo: tuido_core::model::Todo) -> (Response, Option<Event>) {
    let ev = Event::TodoChanged {
        key,
        todo: todo.clone(),
    };
    (Response::Todo { todo }, Some(ev))
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::Status as SpanStatus;
    use opentelemetry_sdk::trace::SpanData;
    use tuido_core::model::Status;
    use tuido_core::telemetry::current_traceparent;
    use tuido_core::telemetry::test_support::SpanCapture;

    use super::*;

    fn state() -> (tempfile::TempDir, State) {
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(&t.path().join("tuido.db")).unwrap();
        (t, State::new(store))
    }

    fn key() -> ListKey {
        ListKey {
            project: "/r/.git".into(),
            branch: Some("main".into()),
        }
    }

    fn env(req: Request, traceparent: Option<String>) -> Envelope {
        Envelope {
            id: 1,
            actor: "agent-a".into(),
            req,
            traceparent,
            agent: None,
        }
    }

    fn add(title: &str, blocks: Option<String>) -> Request {
        Request::AddTodo {
            key: key(),
            parent_id: None,
            title: title.into(),
            note: None,
            url: None,
            description: None,
            blocks,
        }
    }

    fn update(status: Option<Status>, title: Option<&str>) -> Request {
        Request::UpdateTodo {
            key: key(),
            id: "x".into(),
            title: title.map(Into::into),
            note: None,
            status,
            url: None,
            description: None,
        }
    }

    fn added_id(reply: Reply) -> String {
        match reply.body {
            ReplyBody::Ok(Response::Todo { todo }) => todo.id,
            other => panic!("{other:?}"),
        }
    }

    fn attr(span: &SpanData, k: &str) -> Option<String> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == k)
            .map(|kv| kv.value.to_string())
    }

    /// Whether `needle` appears in any attribute, event or status of `span`.
    fn leaks(span: &SpanData, needle: &str) -> bool {
        let in_attrs = span
            .attributes
            .iter()
            .any(|kv| kv.value.to_string().contains(needle));
        let in_events = span.events.events.iter().any(|e| {
            e.name.contains(needle)
                || e.attributes
                    .iter()
                    .any(|kv| kv.value.to_string().contains(needle))
        });
        let in_status = matches!(&span.status, SpanStatus::Error { description } if description.contains(needle));
        in_attrs || in_events || in_status
    }

    #[test]
    fn change_action_by_request() {
        let k = key();
        let id = || "x".to_string();
        assert_eq!(change_action(&add("t", None)), Some("added"));
        assert_eq!(
            change_action(&update(Some(Status::Done), None)),
            Some("status")
        );
        assert_eq!(change_action(&update(None, Some("new title"))), None);
        let moved = Request::MoveTodo {
            key: k.clone(),
            id: id(),
            parent_id: None,
            position: Some(0),
        };
        assert_eq!(change_action(&moved), Some("moved"));
        let deleted = Request::DeleteTodo {
            key: k.clone(),
            id: id(),
        };
        assert_eq!(change_action(&deleted), Some("deleted"));
        let linked = Request::AddLink {
            key: k.clone(),
            id: id(),
            blocker_id: "y".into(),
        };
        assert_eq!(change_action(&linked), Some("linked"));
        let unlinked = Request::RemoveLink {
            key: k.clone(),
            id: id(),
            blocker_id: "y".into(),
        };
        assert_eq!(change_action(&unlinked), Some("unlinked"));
        assert_eq!(change_action(&Request::GetList { key: k }), None);
    }

    #[tokio::test]
    async fn request_span_has_type_outcome_and_parent() {
        let (_t, state) = state();
        let cap = SpanCapture::start();
        let client = tracing::info_span!(target: "tuido_core", "client");
        let tp = client.in_scope(|| current_traceparent().expect("traceparent"));
        let reply = handle(&state, env(add("Secret plan 7f3", None), Some(tp)));
        assert!(matches!(reply.body, ReplyBody::Ok(_)), "{reply:?}");
        drop(client);
        let spans = cap.finish();

        let c = spans.iter().find(|s| s.name == "client").unwrap();
        let reqs: Vec<&SpanData> = spans.iter().filter(|s| s.name == "AddTodo").collect();
        assert_eq!(reqs.len(), 1, "{spans:?}");
        let s = reqs[0];
        assert_eq!(attr(s, "request.type").as_deref(), Some("AddTodo"));
        assert_eq!(attr(s, "actor").as_deref(), Some("agent-a"));
        assert_eq!(attr(s, "list.project").as_deref(), Some("/r/.git"));
        assert_eq!(attr(s, "list.branch").as_deref(), Some("main"));
        assert_eq!(attr(s, "outcome").as_deref(), Some("ok"));
        assert_eq!(attr(s, "error.code"), None);
        assert_eq!(s.parent_span_id, c.span_context.span_id());
        assert_eq!(s.span_context.trace_id(), c.span_context.trace_id());
        for span in &spans {
            assert!(!leaks(span, "Secret plan 7f3"), "{span:?}");
        }
    }

    #[tokio::test]
    async fn refused_request_records_code_not_message() {
        let (_t, state) = state();
        let a = added_id(handle(&state, env(add("first", None), None)));
        let _b = added_id(handle(
            &state,
            env(add("Blocker title 9c1", Some(a.clone())), None),
        ));

        let cap = SpanCapture::start();
        let start = Request::UpdateTodo {
            key: key(),
            id: a,
            title: None,
            note: None,
            status: Some(Status::InProgress),
            url: None,
            description: None,
        };
        let reply = handle(&state, env(start, None));
        let spans = cap.finish();

        match &reply.body {
            ReplyBody::Err(e) => {
                assert_eq!(e.code, ErrorCode::Invalid);
                // The refusal names the blocker, which is why it stays off the span.
                assert!(e.message.contains("Blocker title 9c1"), "{e:?}");
            }
            other => panic!("{other:?}"),
        }
        let s = spans.iter().find(|s| s.name == "UpdateTodo").unwrap();
        assert_eq!(attr(s, "outcome").as_deref(), Some("invalid"));
        assert_eq!(attr(s, "error.code").as_deref(), Some("invalid"));
        assert!(
            matches!(s.status, SpanStatus::Error { .. }),
            "{:?}",
            s.status
        );
        for span in &spans {
            assert!(!leaks(span, "Blocker title 9c1"), "{span:?}");
        }
    }
}
