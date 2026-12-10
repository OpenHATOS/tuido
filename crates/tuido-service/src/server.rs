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
use tokio::task::JoinSet;
use tracing::field::Empty;
use tuido_core::model::{ListKey, Status};
use tuido_core::protocol::{
    Envelope, ErrorBody, ErrorCode, Event, EventFrame, Reply, ReplyBody, Request, Response,
};

use crate::ServiceError;
use crate::agents::{AgentReg, HeartbeatOutcome};
use crate::herdr::Herdr;
use crate::metrics::Metrics;
use crate::resources::Acquired;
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
    pub(crate) herdr: Option<Arc<dyn Herdr>>,
    /// Batch files and the helper command; `None` means sending ideas is off.
    pub(crate) ideas: Option<crate::ideas::IdeasSetup>,
    /// Which list a directory belongs to (git); tests swap it.
    pub(crate) resolve_cwd: fn(&Path) -> ListKey,
    /// Short-lived helper tasks (hc lookups, nudge attempts); `serve` stops
    /// them before it returns so none keeps the store open.
    tasks: Mutex<JoinSet<()>>,
    metrics: Metrics,
}

impl State {
    pub fn new(store: Store) -> State {
        State::with_herdr(store, None)
    }

    pub fn with_herdr(store: Store, herdr: Option<Arc<dyn Herdr>>) -> State {
        State {
            store: Mutex::new(store),
            events: broadcast::channel(256).0,
            herdr,
            ideas: None,
            resolve_cwd: tuido_core::context::resolve,
            tasks: Mutex::new(JoinSet::new()),
            metrics: Metrics::new(&opentelemetry::global::meter("tuido-service")),
        }
    }

    /// Enable sending ideas: batch files go in `setup.dir`.
    pub fn with_ideas(mut self, setup: Option<crate::ideas::IdeasSetup>) -> State {
        self.ideas = setup;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_cwd_resolver(mut self, f: fn(&Path) -> ListKey) -> State {
        self.resolve_cwd = f;
        self
    }

    /// Run `f` as a helper task. Outside a runtime it is dropped (nudges
    /// stay pending; hc facts arrive with the next watcher event).
    pub(crate) fn spawn(&self, f: impl Future<Output = ()> + Send + 'static) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Ok(mut tasks) = self.tasks.lock() else {
            return;
        };
        // Reap finished ones so the set doesn't grow.
        while tasks.try_join_next().is_some() {}
        tasks.spawn_on(f, &rt);
    }

    /// Abort helper tasks and wait for them.
    async fn stop_tasks(&self) {
        let tasks = match self.tasks.lock() {
            Ok(mut t) => std::mem::take(&mut *t),
            Err(_) => return,
        };
        let mut tasks = tasks;
        tasks.shutdown().await;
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

/// What `serve` runs besides accepting connections.
#[derive(Clone)]
pub struct ServeOptions {
    /// How often the agent GC runs.
    pub gc_tick: Duration,
    /// An agent unheard from for this long is gone.
    pub timeout: Duration,
    pub herdr: Option<Arc<dyn Herdr>>,
    /// Where batch files go and how the helper starts; `None` turns
    /// `SendIdeas` off.
    pub ideas: Option<crate::ideas::IdeasSetup>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        ServeOptions {
            gc_tick: Duration::from_secs(30),
            timeout: Duration::from_secs(300),
            herdr: None,
            ideas: None,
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
    let state =
        Arc::new(State::with_herdr(store, options.herdr.clone()).with_ideas(options.ideas.clone()));
    abandon_unspawned_batches(&state);
    // Aborted on every way out, so the GC and watcher never outlive `serve`.
    let mut gc = AbortOnDrop(Some(tokio::spawn(crate::liveness::gc_loop(
        state.clone(),
        options.gc_tick,
        options.timeout,
    ))));
    let mut watcher = AbortOnDrop(
        options
            .herdr
            .map(|h| tokio::spawn(crate::watcher::watch(state.clone(), h))),
    );
    let mut connections = JoinSet::new();
    // These tasks hold an Arc<State>: join them before returning so the store
    // closes here, not later on a worker thread (the next Store::open races it).
    let result = accept_until(&listener, &state, &mut connections, stop).await;
    connections.shutdown().await;
    gc.stop().await;
    watcher.stop().await;
    state.stop_tasks().await;
    result
}

/// A batch whose helper was never started (the service stopped between
/// creating it and hc answering) would lock its draft for good: end those
/// at startup, as the spawn failures they are.
fn abandon_unspawned_batches(state: &State) {
    let ended = {
        let Ok(mut store) = state.store.lock() else {
            return;
        };
        match store.abandon_unspawned(Utc::now(), UNSPAWNED_AFTER) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(code = e.code().as_str(), "unspawned batches not checked");
                return;
            }
        }
    };
    for b in ended {
        tracing::info!(batch = %b.id, "idea batch abandoned: its helper never started");
        crate::ideas::remove_batch_file(state.ideas.as_ref(), &b.id);
    }
}

/// How long a batch may have neither a terminal nor an agent before startup
/// gives up on it.
const UNSPAWNED_AFTER: Duration = Duration::from_secs(60);

async fn accept_until(
    listener: &UnixListener,
    state: &Arc<State>,
    connections: &mut JoinSet<()>,
    stop: impl Future<Output = Stop>,
) -> Result<Stop, ServiceError> {
    tokio::pin!(stop);
    loop {
        // Reap finished ones so the set doesn't grow.
        while connections.try_join_next().is_some() {}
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
                connections.spawn(async move {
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
        // SendIdeas awaits hc outside the store lock, so it is async.
        let reply = if matches!(env.req, Request::SendIdeas { .. }) {
            handle_send_ideas(&state, env).await
        } else {
            handle(&state, env)
        };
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
        | Event::IdeasChanged { key: k }
        | Event::AgentsChanged { key: k } => k == key,
        Event::ListMoved { from, to } => from == key || to == key,
        Event::ResourcesChanged | Event::Restarting => true,
    }
}

async fn write_json(w: &mut OwnedWriteHalf, v: &impl serde::Serialize) -> Result<(), ServiceError> {
    let mut s = serde_json::to_string(v).map_err(|e| ServiceError::Invalid(e.to_string()))?;
    s.push('\n');
    w.write_all(s.as_bytes()).await?;
    Ok(())
}

/// What a request produced besides its response.
#[derive(Default)]
struct Effects {
    events: Vec<Event>,
    notices: Vec<String>,
    /// (agent id, terminal) to look up with `hc get` after replying.
    lookup: Option<(String, String)>,
    /// Resource grants to announce once the store lock is released.
    grants: Vec<crate::resources::Grant>,
    /// (agent id, text) nudges to store once the store lock is released.
    nudges: Vec<(String, String)>,
    /// (list, text) nudges for one idle agent on the list, likewise.
    list_nudges: Vec<(ListKey, String)>,
    /// Batches whose `<id>.md` file should go, once the store lock is released.
    batch_files: Vec<String>,
}

/// Execute one request against the store and publish any resulting event.
/// A request carrying `agent` counts as a heartbeat for it, and its reply
/// carries the agent's pending nudges as `notices`.
pub fn handle(state: &Arc<State>, env: Envelope) -> Reply {
    let span = request_span(&env);
    let _enter = span.enter();
    let start = Instant::now();
    let Envelope {
        id,
        actor,
        req,
        agent,
        ..
    } = env;
    let (kind, action) = (req.kind(), change_action(&req));
    let mut fx = Effects::default();
    let body = match run(state, &actor, agent.as_deref(), req, &mut fx) {
        Ok(resp) => ReplyBody::Ok(resp),
        Err(e) => ReplyBody::Err(e.to_body()),
    };
    for ev in fx.events {
        // No subscribers is fine.
        let _ = state.events.send(ev);
    }
    if let Some((agent_id, terminal)) = fx.lookup {
        spawn_lookup(state, agent_id, terminal);
    }
    // `run` has returned, so the store lock is free for enqueue_nudge.
    for (agent_id, text) in &fx.nudges {
        if let Err(e) =
            crate::watcher::enqueue_nudge(state, crate::agents::NudgeTarget::Agent(agent_id), text)
        {
            tracing::warn!(agent = %agent_id, code = e.code().as_str(), "nudge failed");
        }
    }
    for (key, text) in &fx.list_nudges {
        if let Err(e) =
            crate::watcher::enqueue_nudge(state, crate::agents::NudgeTarget::List(key), text)
        {
            tracing::warn!(code = e.code().as_str(), "list nudge failed");
        }
    }
    for batch in &fx.batch_files {
        crate::ideas::remove_batch_file(state.ideas.as_ref(), batch);
    }
    crate::watcher::notify_grants(state, fx.grants);
    finish(&state.metrics, &span, kind, action, &body, start);
    Reply {
        id,
        body,
        notices: fx.notices,
    }
}

/// Fill a just-registered agent's hc facts in the background.
fn spawn_lookup(state: &Arc<State>, agent_id: String, terminal: String) {
    let Some(herdr) = state.herdr.clone() else {
        return;
    };
    let st = state.clone();
    state.spawn(async move {
        // hc failures were logged by the adapter; a terminal that isn't
        // live is left to the watcher.
        if let Ok(Some(info)) = herdr.get(&terminal).await
            && info.state == "live"
            && crate::watcher::record(&st, &agent_id, &info, Utc::now())
        {
            crate::watcher::try_nudge(&st, &*herdr, &agent_id).await;
        }
    });
}

fn run(
    state: &State,
    actor: &str,
    agent: Option<&str>,
    req: Request,
    fx: &mut Effects,
) -> Result<Response, ServiceError> {
    let mut store = state
        .store
        .lock()
        .map_err(|_| ServiceError::Invalid("store lock poisoned".into()))?;
    // The lifecycle requests manage the agent themselves.
    let lifecycle = matches!(
        req,
        Request::RegisterAgent { .. } | Request::Heartbeat { .. } | Request::DeregisterAgent { .. }
    );
    let agent = agent.filter(|_| !lifecycle);
    if let Some(a) = agent {
        // Unknown agents are fine here: the request still runs. A returning
        // agent's release notices stay pending for the footer below, so an
        // error reply doesn't lose them. Never fails the request.
        let r = store
            .revive(a, Utc::now())
            .and_then(|outcome| returned(&store, a, outcome, fx));
        if let Err(e) = r {
            tracing::warn!(agent = %a, code = e.code().as_str(), "request heartbeat failed");
        }
    }
    let caller = Caller { actor, agent };
    let hc = Hc {
        agents: state.herdr.is_some(),
        ideas: state.herdr.is_some() && state.ideas.is_some(),
    };
    let (resp, event) = execute(&mut store, caller, req, hc, fx)?;
    fx.events.extend(event);
    if let Some(a) = agent {
        // Only on success: clients drop the notices of an error reply. The
        // request has committed, so a failure here only skips notices.
        if let Err(e) = footer(&mut store, a, &mut fx.notices) {
            tracing::warn!(agent = %a, code = e.code().as_str(), "notices skipped");
        }
    }
    Ok(resp)
}

/// Deliver `agent`'s pending nudges into `notices`.
fn footer(store: &mut Store, agent: &str, notices: &mut Vec<String>) -> Result<(), ServiceError> {
    for (nid, text) in store.pending_nudges_for(agent)? {
        if store.deliver_nudge(&nid, agent, Utc::now())? {
            notices.push(text);
        }
    }
    Ok(())
}

/// A heartbeat brought a gone agent back: hand over its release notices.
fn returned(
    store: &Store,
    agent_id: &str,
    outcome: HeartbeatOutcome,
    fx: &mut Effects,
) -> Result<(), ServiceError> {
    if let HeartbeatOutcome::Returned { released } = outcome {
        tracing::info!(agent = %agent_id, notices = released.len(), "agent returned");
        fx.notices.extend(released);
        if let Some(a) = store.agent(agent_id)? {
            fx.events.push(Event::AgentsChanged { key: a.key });
        }
    }
    Ok(())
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

/// What hc makes possible.
#[derive(Clone, Copy)]
struct Hc {
    /// hc is on: agents' terminals can be looked up.
    agents: bool,
    /// hc is on and the ideas directory is set up: Send works.
    ideas: bool,
}

/// The message for a brainstorming helper that tries to start or finish work.
const HELPER_PLANS: &str = "brainstorming agents plan; they don't start or finish todos";

/// Refuse `what` from a brainstorming helper: any agent registered with an
/// idea batch, bound or not, finished or not. The planner role is for life.
fn refuse_helper(store: &Store, caller: Caller<'_>, msg: &str) -> Result<(), ServiceError> {
    match caller.agent {
        Some(a) if store.agent_idea_batch(a)?.is_some() => Err(ServiceError::Invalid(msg.into())),
        _ => Ok(()),
    }
}

/// Why `agent` can't finish: its batch ended (cancelled or otherwise), or it
/// is no brainstorming helper at all.
fn finish_refusal(store: &Store, agent: &str) -> Result<ServiceError, ServiceError> {
    let ended = match store.agent_idea_batch(agent)? {
        Some(b) => store.batch_end(&b)?,
        None => None,
    };
    Ok(ServiceError::Invalid(match ended {
        Some(Some(r)) if r == "cancelled" => "this brainstorm was cancelled by the user".into(),
        Some(_) => "this brainstorm already ended".into(),
        None => "only a brainstorming agent can finish ideas".into(),
    }))
}

/// Record that the caller's batch (if it is a helper) touched todo `id`. The
/// request has already committed, so a failure here is only logged.
fn note_batch_change(store: &mut Store, caller: Caller<'_>, id: &str, change: &str) {
    let Some(agent) = caller.agent else { return };
    let r = store
        .batch_for_agent(agent)
        .and_then(|b| b.map_or(Ok(()), |b| store.record_batch_change(&b, id, change)));
    if let Err(e) = r {
        tracing::warn!(agent = %agent, code = e.code().as_str(), "batch change not recorded");
    }
}

/// Let every todo id in `req` be a short form (`tuido ls` ids, or a unique
/// prefix): replace each with the full id before anything else looks at it.
fn resolve_ids(store: &Store, mut req: Request) -> Result<Request, ServiceError> {
    let fix = |key: &ListKey, id: &mut String| -> Result<(), ServiceError> {
        *id = store.resolve_todo_id(key, id)?;
        Ok(())
    };
    let fix_opt = |key: &ListKey, id: &mut Option<String>| -> Result<(), ServiceError> {
        if let Some(i) = id {
            *i = store.resolve_todo_id(key, i)?;
        }
        Ok(())
    };
    match &mut req {
        Request::AddTodo {
            key,
            parent_id,
            blocks,
            ..
        } => {
            fix_opt(key, parent_id)?;
            fix_opt(key, blocks)?;
        }
        Request::UpdateTodo { key, id, .. }
        | Request::DeleteTodo { key, id }
        | Request::Unclaim { key, id } => fix(key, id)?,
        Request::MoveTodo {
            key, id, parent_id, ..
        } => {
            fix(key, id)?;
            fix_opt(key, parent_id)?;
        }
        Request::AddLink {
            key,
            id,
            blocker_id,
        }
        | Request::RemoveLink {
            key,
            id,
            blocker_id,
        } => {
            fix(key, id)?;
            fix(key, blocker_id)?;
        }
        _ => {}
    }
    Ok(req)
}

fn execute(
    store: &mut Store,
    caller: Caller<'_>,
    req: Request,
    hc: Hc,
    fx: &mut Effects,
) -> Result<(Response, Option<Event>), ServiceError> {
    let has_hc = hc.agents;
    let actor = caller.actor;
    let req = resolve_ids(store, req)?;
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
            note_batch_change(store, caller, &todo.id, "added");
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
            if matches!(status, Some(Status::InProgress | Status::Done)) {
                refuse_helper(store, caller, HELPER_PLANS)?;
            }
            let ch = TodoChanges {
                title: title.as_deref(),
                note: note.as_deref(),
                status,
                url: url.as_deref(),
                description: description.as_deref(),
            };
            let todo = store.update_todo(&key, &id, ch, caller)?;
            note_batch_change(store, caller, &todo.id, "updated");
            changed(key, todo)
        }
        Request::MoveTodo {
            key,
            id,
            parent_id,
            position,
        } => {
            let todo = store.move_todo(&key, &id, parent_id.as_deref(), position, caller)?;
            note_batch_change(store, caller, &todo.id, "updated");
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
            note_batch_change(store, caller, &todo.id, "updated");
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
        Request::RegisterAgent {
            agent_id,
            key,
            pid,
            host_pid,
            hc_terminal,
            idea_batch,
        } => {
            let host_start = crate::liveness::process_start(host_pid);
            let reg = AgentReg {
                id: &agent_id,
                key: &key,
                pid,
                host_pid,
                host_start: host_start.as_deref(),
                hc_terminal: hc_terminal.as_deref(),
                idea_batch: idea_batch.as_deref(),
            };
            store.register_agent(reg, actor, Utc::now())?;
            tracing::info!(agent = %agent_id, terminal = ?hc_terminal, "agent registered");
            if let Some(batch) = idea_batch.as_deref() {
                // A stale batch (finished, or unknown) leaves the agent a
                // plain helper without a binding; registering still works.
                match store.bind_helper_agent(batch, &agent_id) {
                    Ok(()) => tracing::info!(agent = %agent_id, batch, "helper agent bound"),
                    Err(e) => tracing::warn!(
                        agent = %agent_id,
                        batch,
                        code = e.code().as_str(),
                        "helper agent not bound"
                    ),
                }
            }
            if let (true, Some(t)) = (has_hc, hc_terminal) {
                fx.lookup = Some((agent_id, t));
            }
            (Response::Ok, Some(Event::AgentsChanged { key }))
        }
        // Revive, not consume: the heartbeat loop runs in the background with
        // no reply to show notices in, so release notices stay pending for
        // the agent's next successful reply.
        Request::Heartbeat { agent_id } => match store.revive(&agent_id, Utc::now())? {
            HeartbeatOutcome::Unknown => return Err(ServiceError::NotFound("agent".into())),
            outcome => {
                returned(store, &agent_id, outcome, fx)?;
                (Response::Ok, None)
            }
        },
        Request::DeregisterAgent { agent_id } => {
            let rel = store.deregister_agent(&agent_id, Utc::now())?;
            tracing::info!(
                agent = %agent_id,
                released = rel.claims.len(),
                holds = rel.holds.len(),
                "agent deregistered"
            );
            fx.batch_files
                .extend(rel.abandoned.iter().map(|(_, b)| b.clone()));
            let (events, grants) = crate::liveness::released_events(store, rel);
            fx.events.extend(events);
            fx.grants.extend(grants);
            (Response::Ok, None)
        }
        Request::ListAgents { key, all } => (
            Response::Agents {
                agents: store.agents_on(&key, all)?,
            },
            None,
        ),
        Request::Unclaim { key, id } => {
            // The user override: agents release by setting done or pending.
            if caller.agent.is_some() {
                return Err(ServiceError::Invalid(
                    "only the user can unclaim; set the todo done or pending to release your claim"
                        .into(),
                ));
            }
            let todo = store.unclaim(&key, &id, actor)?;
            changed(key, todo)
        }
        // Resources are global. Names and counts may be logged; purposes
        // and descriptions are free text and never are.
        Request::DefineResource {
            name,
            slots,
            description,
        } => {
            // More slots may have freed room for the queue: granted in the
            // same transaction.
            let (r, grants) =
                store.define_resource(&name, slots, description.as_deref(), actor, Utc::now())?;
            tracing::info!(resource = %name, slots = r.slots, granted = grants.len(), "resource defined");
            fx.grants.extend(grants);
            (
                Response::Resources { resources: vec![r] },
                Some(Event::ResourcesChanged),
            )
        }
        Request::DeleteResource { name } => {
            if caller.agent.is_some() {
                return Err(ServiceError::Invalid(
                    "only the user can delete resources".into(),
                ));
            }
            store.delete_resource(&name, actor, Utc::now())?;
            tracing::info!(resource = %name, "resource deleted");
            (Response::Ok, Some(Event::ResourcesChanged))
        }
        Request::AcquireResource { name, purpose } => {
            refuse_helper(
                store,
                caller,
                "brainstorming agents plan; they don't acquire resources",
            )?;
            let holder = holder_of(store, caller)?;
            let acquired = store.acquire(&name, &holder, purpose.as_deref(), Utc::now())?;
            let resp = match acquired {
                Acquired::Held => Response::Acquired {
                    held: true,
                    position: None,
                    held_by: Vec::new(),
                },
                Acquired::Queued { position, held_by } => Response::Acquired {
                    held: false,
                    position: Some(position),
                    held_by,
                },
            };
            (resp, Some(Event::ResourcesChanged))
        }
        Request::ReleaseResource { name, holder } => {
            if let (Some(a), Some(h)) = (caller.agent, &holder)
                && h != a
            {
                return Err(ServiceError::Invalid(
                    "only the user can release another holder's hold".into(),
                ));
            }
            // Who asked: the agent itself, or the user (who may name anyone).
            let by = holder_of(store, caller)?;
            let target = holder
                .filter(|_| caller.agent.is_none())
                .unwrap_or_else(|| by.clone());
            let out = store.release(&name, &target, &by, Utc::now())?;
            tracing::info!(resource = %name, granted = out.grants.len(), "resource released");
            // The user evicted an agent: tell it, so it doesn't carry on.
            if by != target && store.agent(&target)?.is_some() {
                let text = if out.was_held {
                    format!(
                        "tuido: the user released your hold on \"{name}\"; acquire again before using it"
                    )
                } else {
                    format!("tuido: the user removed you from the queue for \"{name}\"")
                };
                fx.nudges.push((target, text));
            }
            fx.grants.extend(out.grants);
            (Response::Ok, Some(Event::ResourcesChanged))
        }
        Request::ListResources => (
            Response::Resources {
                resources: store.list_resources()?,
            },
            None,
        ),
        Request::ResourceActivity { limit } => {
            let limit = limit.unwrap_or(ACTIVITY_DEFAULT).min(ACTIVITY_MAX);
            (
                Response::ResourceActivity {
                    entries: store.resource_activity(limit)?,
                },
                None,
            )
        }
        Request::Subscribe { .. } => {
            return Err(ServiceError::Invalid(
                "Subscribe is handled per connection".into(),
            ));
        }
        // The async part runs in `handle_send_ideas`, never here.
        Request::SendIdeas { .. } => {
            return Err(ServiceError::Invalid(
                "SendIdeas is handled per connection".into(),
            ));
        }
        Request::CancelIdeas { key } => {
            if caller.agent.is_some() {
                return Err(ServiceError::Invalid(
                    "only the user can cancel brainstorming".into(),
                ));
            }
            let b = store
                .active_batch(&key)?
                .ok_or_else(|| ServiceError::NotFound("batch".into()))?;
            store.abandon_batch(&b.id, "cancelled", Utc::now())?;
            tracing::info!(batch = %b.id, "idea batch cancelled");
            fx.batch_files.push(b.id.clone());
            fx.events.push(Event::IdeasChanged { key: key.clone() });
            (
                ideas_response(store, &key, IDEAS_HISTORY, hc.ideas)?,
                Some(Event::NotesChanged { key }),
            )
        }
        Request::GetIdeas { key, history } => (
            ideas_response(store, &key, history.unwrap_or(IDEAS_HISTORY), hc.ideas)?,
            None,
        ),
        Request::FinishIdeas { summary } => {
            // The summary is free text: stored, never logged.
            let batch = match caller.agent {
                Some(a) => match store.batch_for_agent(a)? {
                    Some(b) => b,
                    None => return Err(finish_refusal(store, a)?),
                },
                None => {
                    return Err(ServiceError::Invalid(
                        "only a brainstorming agent can finish ideas".into(),
                    ));
                }
            };
            let (b, n) = store.finish_batch(&batch, &summary, Utc::now())?;
            tracing::info!(batch = %b.id, tasks = n, "idea batch finished");
            fx.batch_files.push(b.id);
            fx.events.push(Event::IdeasChanged { key: b.key.clone() });
            if n > 0 {
                fx.list_nudges.push((
                    b.key.clone(),
                    format!("tuido: {n} new tasks from your ideas — see list_todos"),
                ));
            }
            (
                Response::IdeasFinished { tasks: n },
                Some(Event::NotesChanged { key: b.key }),
            )
        }
    })
}

/// Finished batches `GetIdeas` returns when the request names no count.
const IDEAS_HISTORY: u32 = 10;
const IDEAS_HISTORY_MAX: u32 = 100;

fn ideas_response(
    store: &Store,
    key: &ListKey,
    history: u32,
    hc: bool,
) -> Result<Response, ServiceError> {
    let history = history.min(IDEAS_HISTORY_MAX);
    Ok(Response::Ideas {
        active: store.active_batch(key)?,
        history: if history == 0 {
            Vec::new()
        } else {
            store.list_batches(key, history)?
        },
        hc,
    })
}

/// `SendIdeas`: snapshot the draft, write it to a file, start the helper in
/// a new hc terminal. The hc calls are awaited without the store lock.
async fn handle_send_ideas(state: &Arc<State>, env: Envelope) -> Reply {
    use tracing::Instrument;
    let span = request_span(&env);
    let start = Instant::now();
    let Envelope {
        id,
        actor,
        req,
        agent,
        ..
    } = env;
    let kind = req.kind();
    let body = match send_ideas(state, &actor, agent.as_deref(), req)
        .instrument(span.clone())
        .await
    {
        Ok(resp) => ReplyBody::Ok(resp),
        Err(e) => ReplyBody::Err(e.to_body()),
    };
    finish(&state.metrics, &span, kind, None, &body, start);
    Reply {
        id,
        body,
        notices: Vec::new(),
    }
}

/// The last six characters of a batch id, for the helper's terminal name.
fn batch_tail(id: &str) -> String {
    let n = id.chars().count();
    id.chars()
        .skip(n.saturating_sub(6))
        .collect::<String>()
        .to_lowercase()
}

/// Write the draft to `<dir>/<batch id>.md`; the directory is `0700`, the
/// file `0600`.
fn write_batch_file(dir: &Path, batch_id: &str, body: &str) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    // An existing directory keeps its mode otherwise.
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let file = dir.join(format!("{batch_id}.md"));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&file)?;
    f.write_all(body.as_bytes())?;
    Ok(file)
}

fn lock_store(state: &State) -> Result<std::sync::MutexGuard<'_, Store>, ServiceError> {
    state
        .store
        .lock()
        .map_err(|_| ServiceError::Invalid("store lock poisoned".into()))
}

async fn send_ideas(
    state: &Arc<State>,
    actor: &str,
    agent: Option<&str>,
    req: Request,
) -> Result<Response, ServiceError> {
    let Request::SendIdeas { key, cwd, .. } = req else {
        return Err(ServiceError::Invalid("not a SendIdeas request".into()));
    };
    // `hc_terminal` (the TUI's terminal) is unused: `hc run` has no way to
    // pick a space or tab, so the helper gets hc's default placement.
    if agent.is_some() {
        return Err(ServiceError::Invalid("only the user can send ideas".into()));
    }
    let (Some(herdr), Some(setup)) = (state.herdr.clone(), state.ideas.clone()) else {
        return Err(ServiceError::Invalid("sending ideas needs hc".into()));
    };
    // A bad helper command fails before anything is created.
    setup
        .config
        .helper_argv(Path::new("batch.md"), "batch")
        .map_err(|e| ServiceError::Invalid(e.to_string()))?;
    // The helper reads the draft of the list its own checkout resolves to:
    // refuse a send whose cwd is on another list. git runs here, without
    // the store lock.
    let resolve = state.resolve_cwd;
    let cwd_for_key = cwd.clone();
    let there = tokio::task::spawn_blocking(move || resolve(&cwd_for_key))
        .await
        .map_err(|_| ServiceError::Invalid("could not resolve the working directory".into()))?;
    if there != key {
        let want = key.branch.as_deref().unwrap_or("this directory");
        return Err(ServiceError::Invalid(format!(
            "send ideas from a checkout of {want}"
        )));
    }
    let batch = lock_store(state)?.begin_batch(&key, actor, Utc::now())?;
    tracing::info!(batch = %batch.id, bytes = batch.body.len(), "idea batch started");
    // The draft is locked from here on: tell the TUIs now.
    publish_ideas(state, &key);

    // Everything from here until the helper is attached abandons the batch
    // if it fails.
    let started = async {
        let file = write_batch_file(&setup.dir, &batch.id, &batch.body).map_err(|e| {
            ServiceError::Io(std::io::Error::new(
                e.kind(),
                "could not write the ideas file",
            ))
        })?;
        let argv = setup
            .config
            .helper_argv(&file, &batch.id)
            .map_err(|e| ServiceError::Invalid(e.to_string()))?;
        let spec = crate::herdr::RunSpec {
            name: format!("tuido-ideas-{}", batch_tail(&batch.id)),
            cwd,
            argv,
            env: vec![("TUIDO_IDEA_BATCH".into(), batch.id.clone())],
            labels: vec![("tuido.batch".into(), batch.id.clone())],
        };
        herdr.run(spec).await.map_err(|e| {
            // hc may have created the terminal before timing out.
            tracing::warn!(
                batch = %batch.id,
                error = e.kind(),
                "starting the ideas helper failed; a helper terminal may be left running"
            );
            ServiceError::Io(std::io::Error::other(format!(
                "could not start the helper: {e}"
            )))
        })
    }
    .await;
    let addr = match started {
        Ok(addr) => addr,
        Err(e) => {
            if let Err(a) = lock_store(state)?.abandon_batch(&batch.id, "spawn failed", Utc::now())
            {
                tracing::warn!(batch = %batch.id, code = a.code().as_str(), "abandon failed");
            }
            crate::ideas::remove_batch_file(Some(&setup), &batch.id);
            // The batch changed (and unlocked the draft) either way.
            publish_ideas(state, &key);
            return Err(e);
        }
    };

    // Record the terminal at once, so the watcher can see it end. A cancel
    // may have won the race while hc was starting the terminal.
    let attached = lock_store(state)?.attach_helper(&batch.id, &addr, None);
    match attached {
        Ok(()) => {}
        Err(ServiceError::Invalid(_)) => {
            tracing::warn!(
                batch = %batch.id,
                terminal = %addr,
                "batch ended while its helper started; the helper terminal is left running"
            );
            let resp = {
                let store = lock_store(state)?;
                ideas_response(&store, &key, IDEAS_HISTORY, true)?
            };
            publish_ideas(state, &key);
            return Ok(resp);
        }
        Err(e) => {
            // Without a recorded terminal nothing could ever end the batch.
            tracing::warn!(batch = %batch.id, code = e.code().as_str(), "could not record the helper");
            if let Err(a) = lock_store(state)?.abandon_batch(&batch.id, "spawn failed", Utc::now())
            {
                tracing::warn!(batch = %batch.id, code = a.code().as_str(), "abandon failed");
            }
            crate::ideas::remove_batch_file(Some(&setup), &batch.id);
            publish_ideas(state, &key);
            return Err(e);
        }
    }

    // `where` is a nicety for the lock message; an hc failure just omits it.
    let info = herdr.get(&addr).await.ok().flatten();
    let helper_where = info.as_ref().and_then(|i| i.r#where.clone());
    let ended = info.as_ref().is_some_and(|i| i.state != "live");
    let resp = {
        let mut store = lock_store(state)?;
        // Invalid: the batch ended meanwhile; nothing left to record.
        if let Some(w) = helper_where.as_deref() {
            match store.attach_helper(&batch.id, &addr, Some(w)) {
                Ok(()) | Err(ServiceError::Invalid(_)) => {}
                Err(e) => return Err(e),
            }
        }
        if ended {
            match store.abandon_batch(&batch.id, "helper gone", Utc::now()) {
                Ok(_) => crate::ideas::remove_batch_file(Some(&setup), &batch.id),
                Err(ServiceError::Invalid(_)) => {}
                Err(e) => return Err(e),
            }
        }
        ideas_response(&store, &key, IDEAS_HISTORY, true)?
    };
    tracing::info!(batch = %batch.id, terminal = %addr, "ideas helper started");
    publish_ideas(state, &key);
    Ok(resp)
}

/// Tell subscribers the batch and the notes lock changed.
fn publish_ideas(state: &State, key: &ListKey) {
    let _ = state.events.send(Event::IdeasChanged { key: key.clone() });
    let _ = state.events.send(Event::NotesChanged { key: key.clone() });
}

/// Who holds or queues for a resource on this caller's behalf: its agent
/// (which must be known and live; `not_found` makes tuido-mcp register
/// again), else the user.
fn holder_of(store: &Store, caller: Caller<'_>) -> Result<String, ServiceError> {
    match caller.agent {
        Some(a) => match store.agent(a)?.filter(|ag| ag.gone_at.is_none()) {
            Some(_) => Ok(a.to_string()),
            None => Err(ServiceError::NotFound("agent".into())),
        },
        None => Ok(crate::resources::USER.to_string()),
    }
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

    fn state() -> (tempfile::TempDir, Arc<State>) {
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(&t.path().join("tuido.db")).unwrap();
        (t, Arc::new(State::new(store)))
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

    fn upd(id: &str) -> Request {
        Request::UpdateTodo {
            key: key(),
            id: id.into(),
            title: Some("renamed".into()),
            note: None,
            status: None,
            url: None,
            description: None,
        }
    }

    #[tokio::test]
    async fn short_ids_resolve_to_unique_todos() {
        let (_t, state) = state();
        let a = added_id(handle(&state, env(add("first", None), None)));
        let b = added_id(handle(&state, env(add("second", None), None)));
        // The id `tuido ls` shows: the last 8 characters.
        let short = &a[a.len() - 8..];
        match handle(&state, env(upd(short), None)).body {
            ReplyBody::Ok(Response::Todo { todo }) => {
                assert_eq!(todo.id, a);
                assert_eq!(todo.title, "renamed");
            }
            other => panic!("{other:?}"),
        }
        // As a parent too.
        let child = Request::AddTodo {
            key: key(),
            parent_id: Some(b[b.len() - 8..].to_string()),
            title: "kid".into(),
            note: None,
            url: None,
            description: None,
            blocks: None,
        };
        match handle(&state, env(child, None)).body {
            ReplyBody::Ok(Response::Todo { todo }) => assert_eq!(todo.parent_id, Some(b.clone())),
            other => panic!("{other:?}"),
        }
        // An id that matches nothing is still not found.
        match handle(&state, env(upd("zzzzzzzz"), None)).body {
            ReplyBody::Err(e) => assert_eq!(e.code, tuido_core::protocol::ErrorCode::NotFound),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn an_ambiguous_id_prefix_is_invalid() {
        let (_t, state) = state();
        let a = added_id(handle(&state, env(add("first", None), None)));
        let _b = added_id(handle(&state, env(add("second", None), None)));
        // Ids made together share their timestamp head.
        match handle(&state, env(upd(&a[..6]), None)).body {
            ReplyBody::Err(e) => {
                assert_eq!(e.code, tuido_core::protocol::ErrorCode::Invalid);
                assert!(e.message.contains("ambiguous id"), "{}", e.message);
            }
            other => panic!("{other:?}"),
        }
    }

    fn err_of(r: Reply) -> tuido_core::protocol::ErrorBody {
        match r.body {
            ReplyBody::Err(e) => e,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn too_short_ids_do_not_match() {
        use tuido_core::protocol::ErrorCode;
        let (_t, state) = state();
        let a = added_id(handle(&state, env(add("first", None), None)));
        let last = &a[a.len() - 1..];
        let del = Request::DeleteTodo {
            key: key(),
            id: last.into(),
        };
        assert_eq!(
            err_of(handle(&state, env(del, None))).code,
            ErrorCode::NotFound
        );
        let del3 = Request::DeleteTodo {
            key: key(),
            id: a[a.len() - 3..].into(),
        };
        assert_eq!(
            err_of(handle(&state, env(del3, None))).code,
            ErrorCode::NotFound
        );
    }

    #[tokio::test]
    async fn suffix_of_one_prefix_of_another_is_ambiguous() {
        use tuido_core::protocol::ErrorCode;
        let (_t, state) = state();
        let a = added_id(handle(&state, env(add("first", None), None)));
        let b = added_id(handle(&state, env(add("second", None), None)));
        // Craft a string that is a's prefix and b's suffix is not possible
        // with real ids; the shared rule is unit-tested in tuido-core. Here:
        // two prefix hits are refused.
        let e = err_of(handle(&state, env(upd(&a[..5]), None)));
        assert_eq!(e.code, ErrorCode::Invalid);
        assert!(e.message.contains("ambiguous id"), "{}", e.message);
        let _ = b;
    }

    #[tokio::test]
    async fn short_ids_in_links_and_moves_and_other_lists() {
        use tuido_core::protocol::ErrorCode;
        let (_t, state) = state();
        let a = added_id(handle(&state, env(add("a", None), None)));
        let b = added_id(handle(&state, env(add("b", None), None)));
        let sa = a[a.len() - 8..].to_string();
        let sb = b[b.len() - 8..].to_string();
        let link = Request::AddLink {
            key: key(),
            id: sa.clone(),
            blocker_id: sb.clone(),
        };
        match handle(&state, env(link, None)).body {
            ReplyBody::Ok(Response::Todo { todo }) => assert_eq!(todo.blocked_by, vec![b.clone()]),
            other => panic!("{other:?}"),
        }
        let unlink = Request::RemoveLink {
            key: key(),
            id: sa.clone(),
            blocker_id: sb.clone(),
        };
        match handle(&state, env(unlink, None)).body {
            ReplyBody::Ok(Response::Todo { todo }) => assert!(todo.blocked_by.is_empty()),
            other => panic!("{other:?}"),
        }
        let mv = Request::MoveTodo {
            key: key(),
            id: sa,
            parent_id: Some(sb),
            position: None,
        };
        match handle(&state, env(mv, None)).body {
            ReplyBody::Ok(Response::Todo { todo }) => assert_eq!(todo.parent_id, Some(b)),
            other => panic!("{other:?}"),
        }
        // An id from another list is not found here.
        let other_key = ListKey {
            project: "/r/.git".into(),
            branch: Some("other".into()),
        };
        let c = added_id(handle(
            &state,
            env(
                Request::AddTodo {
                    key: other_key,
                    parent_id: None,
                    title: "c".into(),
                    note: None,
                    url: None,
                    description: None,
                    blocks: None,
                },
                None,
            ),
        ));
        let e = err_of(handle(&state, env(upd(&c), None)));
        assert_eq!(e.code, ErrorCode::NotFound);
        let e = err_of(handle(&state, env(upd(&c[c.len() - 8..]), None)));
        assert_eq!(e.code, ErrorCode::NotFound);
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

    fn as_agent(req: Request, agent: &str) -> Envelope {
        Envelope {
            agent: Some(agent.into()),
            actor: "claude".into(),
            ..env(req, None)
        }
    }

    fn register(state: &Arc<State>, id: &str) {
        let reg = Request::RegisterAgent {
            agent_id: id.into(),
            key: key(),
            pid: 1,
            host_pid: std::process::id(),
            hc_terminal: None,
            idea_batch: None,
        };
        let r = handle(state, as_agent(reg, id));
        assert_eq!(r.body, ReplyBody::Ok(Response::Ok), "{r:?}");
    }

    fn start(id: &str) -> Request {
        Request::UpdateTodo {
            key: key(),
            id: id.into(),
            title: None,
            note: None,
            status: Some(Status::InProgress),
            url: None,
            description: None,
        }
    }

    fn err_code(r: &Reply) -> ErrorCode {
        match &r.body {
            ReplyBody::Err(e) => e.code,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn register_records_host_start() {
        let (_t, state) = state();
        register(&state, "a1");
        let s = state.store.lock().unwrap();
        let hosts = s.agent_hosts().unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(
            hosts[0].host_start,
            crate::liveness::process_start(std::process::id())
        );
    }

    #[tokio::test]
    async fn envelope_agent_claims_and_refuses_others() {
        let (_t, state) = state();
        register(&state, "a1");
        register(&state, "a2");
        let id = added_id(handle(&state, env(add("Work", None), None)));
        let r = handle(&state, as_agent(start(&id), "a1"));
        match &r.body {
            ReplyBody::Ok(Response::Todo { todo }) => assert!(todo.claimed_by.is_some()),
            other => panic!("{other:?}"),
        }
        let r = handle(&state, as_agent(start(&id), "a2"));
        assert_eq!(err_code(&r), ErrorCode::Conflict);
    }

    #[tokio::test]
    async fn unknown_agent_starting_is_not_found() {
        let (_t, state) = state();
        let id = added_id(handle(&state, env(add("Work", None), None)));
        let r = handle(&state, as_agent(start(&id), "ghost"));
        assert_eq!(err_code(&r), ErrorCode::NotFound);
        // Other requests from an unknown agent still work.
        let r = handle(&state, as_agent(Request::GetList { key: key() }, "ghost"));
        assert!(matches!(r.body, ReplyBody::Ok(_)), "{r:?}");
    }

    #[tokio::test]
    async fn unclaim_is_for_the_user_only() {
        let (_t, state) = state();
        register(&state, "a1");
        let id = added_id(handle(&state, env(add("Work", None), None)));
        handle(&state, as_agent(start(&id), "a1"));
        let un = || Request::Unclaim {
            key: key(),
            id: id.clone(),
        };
        let r = handle(&state, as_agent(un(), "a1"));
        assert_eq!(err_code(&r), ErrorCode::Invalid);
        let mut rx = state.events.subscribe();
        let r = handle(&state, env(un(), None));
        match &r.body {
            ReplyBody::Ok(Response::Todo { todo }) => {
                assert!(todo.claimed_by.is_none());
                assert_eq!(todo.status, Status::InProgress);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(rx.try_recv(), Ok(Event::TodoChanged { .. })));
    }

    #[tokio::test]
    async fn requests_and_heartbeats_keep_the_registered_actor() {
        let (_t, state) = state();
        let reg = Request::RegisterAgent {
            agent_id: "a1".into(),
            key: key(),
            pid: 1,
            host_pid: std::process::id(),
            hc_terminal: None,
            idea_batch: None,
        };
        let as_actor = |req: Request, actor: &str| Envelope {
            agent: Some("a1".into()),
            actor: actor.into(),
            ..env(req, None)
        };
        let r = handle(&state, as_actor(reg, "test:x"));
        assert_eq!(r.body, ReplyBody::Ok(Response::Ok), "{r:?}");
        handle(&state, as_actor(Request::GetList { key: key() }, "reader"));
        let hb = Request::Heartbeat {
            agent_id: "a1".into(),
        };
        let r = handle(&state, as_actor(hb, "reader"));
        assert_eq!(r.body, ReplyBody::Ok(Response::Ok), "{r:?}");
        let r = handle(
            &state,
            env(
                Request::ListAgents {
                    key: key(),
                    all: false,
                },
                None,
            ),
        );
        match &r.body {
            ReplyBody::Ok(Response::Agents { agents }) => {
                assert_eq!(agents.len(), 1);
                assert_eq!(agents[0].actor, "test:x");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn returning_agent_gets_release_notice_on_any_request() {
        let (_t, state) = state();
        register(&state, "a1");
        let id = added_id(handle(&state, env(add("Fix the parser", None), None)));
        handle(&state, as_agent(start(&id), "a1"));
        state
            .store
            .lock()
            .unwrap()
            .mark_gone("a1", "timed out", Utc::now())
            .unwrap();
        let mut rx = state.events.subscribe();
        let r = handle(&state, as_agent(Request::GetList { key: key() }, "a1"));
        assert!(matches!(r.body, ReplyBody::Ok(_)), "{r:?}");
        assert_eq!(r.notices.len(), 1, "{r:?}");
        assert!(r.notices[0].contains("Fix the parser"));
        assert!(matches!(rx.try_recv(), Ok(Event::AgentsChanged { .. })));
        let r = handle(&state, as_agent(Request::GetList { key: key() }, "a1"));
        assert!(r.notices.is_empty());
    }

    #[tokio::test]
    async fn release_notice_survives_an_error_reply() {
        let (_t, state) = state();
        register(&state, "a1");
        let id = added_id(handle(&state, env(add("Fix the parser", None), None)));
        handle(&state, as_agent(start(&id), "a1"));
        state
            .store
            .lock()
            .unwrap()
            .mark_gone("a1", "timed out", Utc::now())
            .unwrap();
        // The returning agent's first request fails: no notices, none lost.
        let r = handle(&state, as_agent(start("no-such-todo"), "a1"));
        assert_eq!(err_code(&r), ErrorCode::NotFound);
        assert!(r.notices.is_empty(), "{r:?}");
        let r = handle(&state, as_agent(Request::GetList { key: key() }, "a1"));
        assert_eq!(r.notices.len(), 1, "{r:?}");
        assert!(r.notices[0].contains("Fix the parser"));
    }

    #[tokio::test]
    async fn register_on_idle_terminal_types_pending_nudge() {
        use crate::herdr::{FakeHerdr, TerminalInfo};
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(&t.path().join("tuido.db")).unwrap();
        let fake = Arc::new(FakeHerdr::new());
        fake.set(
            "t1",
            Some(TerminalInfo {
                address: "t1".into(),
                state: "live".into(),
                status: Some("idle".into()),
                ..Default::default()
            }),
        );
        let herdr: Arc<dyn Herdr> = fake.clone();
        let state = Arc::new(State::with_herdr(store, Some(herdr)));
        state
            .store
            .lock()
            .unwrap()
            .add_nudge(
                crate::agents::NudgeTarget::List(&key()),
                "tuido: waiting",
                Utc::now(),
            )
            .unwrap();
        let reg = Request::RegisterAgent {
            agent_id: "a1".into(),
            key: key(),
            pid: 1,
            host_pid: std::process::id(),
            hc_terminal: Some("t1".into()),
            idea_batch: None,
        };
        let r = handle(&state, as_agent(reg, "a1"));
        assert_eq!(r.body, ReplyBody::Ok(Response::Ok));
        for _ in 0..200 {
            if !fake.sends().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            fake.sends(),
            [("t1".to_string(), "tuido: waiting".to_string())]
        );
    }

    #[tokio::test]
    async fn heartbeat_revives_and_leaves_release_notice_for_the_footer() {
        let (_t, state) = state();
        register(&state, "a1");
        let id = added_id(handle(&state, env(add("Fix the parser", None), None)));
        handle(&state, as_agent(start(&id), "a1"));
        state
            .store
            .lock()
            .unwrap()
            .mark_gone("a1", "timed out", Utc::now())
            .unwrap();
        let hb = Request::Heartbeat {
            agent_id: "a1".into(),
        };
        let r = handle(&state, as_agent(hb, "a1"));
        assert_eq!(r.body, ReplyBody::Ok(Response::Ok));
        // The heartbeat loop has nowhere to show notices: they stay pending.
        assert!(r.notices.is_empty(), "{r:?}");
        assert_eq!(
            state.store.lock().unwrap().list_agents(None).unwrap().len(),
            1
        );
        let r = handle(&state, as_agent(Request::GetList { key: key() }, "a1"));
        assert_eq!(r.notices.len(), 1, "{r:?}");
        assert!(r.notices[0].contains("Fix the parser"));
    }

    #[tokio::test]
    async fn deregister_releases_claims() {
        let (_t, state) = state();
        register(&state, "a1");
        let id = added_id(handle(&state, env(add("Work", None), None)));
        handle(&state, as_agent(start(&id), "a1"));
        let mut rx = state.events.subscribe();
        let de = Request::DeregisterAgent {
            agent_id: "a1".into(),
        };
        let r = handle(&state, as_agent(de, "a1"));
        assert_eq!(r.body, ReplyBody::Ok(Response::Ok));
        let mut evs = Vec::new();
        while let Ok(e) = rx.try_recv() {
            evs.push(e);
        }
        assert!(
            evs.iter().any(
                |e| matches!(e, Event::TodoChanged { todo, .. } if todo.status == Status::Pending)
            ),
            "{evs:?}"
        );
        assert!(
            evs.iter().any(|e| matches!(e, Event::AgentsChanged { .. })),
            "{evs:?}"
        );
    }

    #[tokio::test]
    async fn grant_nudge_falls_back_to_notice() {
        // No herdr: the grant nudge rides on C's next successful reply.
        let (_t, state) = state();
        register(&state, "a1");
        register(&state, "c1");
        {
            let mut s = state.store.lock().unwrap();
            s.define_resource("pi", None, None, "u", Utc::now())
                .unwrap();
            s.acquire("pi", "a1", None, Utc::now()).unwrap();
            s.acquire("pi", "c1", None, Utc::now()).unwrap();
        }
        let mut rx = state.events.subscribe();
        let de = Request::DeregisterAgent {
            agent_id: "a1".into(),
        };
        assert_eq!(
            handle(&state, as_agent(de, "a1")).body,
            ReplyBody::Ok(Response::Ok)
        );
        let mut evs = Vec::new();
        while let Ok(e) = rx.try_recv() {
            evs.push(e);
        }
        assert!(
            evs.iter().any(|e| matches!(e, Event::ResourcesChanged)),
            "{evs:?}"
        );
        let r = handle(&state, as_agent(Request::GetList { key: key() }, "c1"));
        assert_eq!(r.notices, ["tuido: resource \"pi\" is yours now"], "{r:?}");
        let r = handle(&state, as_agent(Request::GetList { key: key() }, "c1"));
        assert!(r.notices.is_empty(), "{r:?}");
    }

    fn define(name: &str, slots: Option<u32>) -> Request {
        Request::DefineResource {
            name: name.into(),
            slots,
            description: None,
        }
    }

    fn acquire(name: &str) -> Request {
        Request::AcquireResource {
            name: name.into(),
            purpose: None,
        }
    }

    fn release(name: &str, holder: Option<&str>) -> Request {
        Request::ReleaseResource {
            name: name.into(),
            holder: holder.map(Into::into),
        }
    }

    fn drain(rx: &mut broadcast::Receiver<Event>) -> Vec<Event> {
        let mut evs = Vec::new();
        while let Ok(e) = rx.try_recv() {
            evs.push(e);
        }
        evs
    }

    fn resources_changed(evs: &[Event]) -> bool {
        evs.iter().any(|e| matches!(e, Event::ResourcesChanged))
    }

    #[tokio::test]
    async fn acquire_queue_and_release_over_handle() {
        let (_t, state) = state();
        register(&state, "a1");
        let r = handle(&state, env(define("pi", None), None));
        assert!(
            matches!(&r.body, ReplyBody::Ok(Response::Resources { resources }) if resources.len() == 1 && resources[0].name == "pi"),
            "{r:?}"
        );
        let r = handle(&state, as_agent(acquire("pi"), "a1"));
        assert_eq!(
            r.body,
            ReplyBody::Ok(Response::Acquired {
                held: true,
                position: None,
                held_by: vec![]
            })
        );
        // The user (no agent) queues behind a1.
        let r = handle(&state, env(acquire("pi"), None));
        match &r.body {
            ReplyBody::Ok(Response::Acquired {
                held: false,
                position: Some(1),
                held_by,
            }) => assert_eq!(held_by[0].holder, "a1"),
            other => panic!("{other:?}"),
        }
        let r = handle(&state, as_agent(release("pi", None), "a1"));
        assert_eq!(r.body, ReplyBody::Ok(Response::Ok), "{r:?}");
        match handle(&state, env(Request::ListResources, None)).body {
            ReplyBody::Ok(Response::Resources { resources }) => {
                assert_eq!(resources[0].holders[0].holder, "user");
                assert!(resources[0].queue.is_empty());
            }
            other => panic!("{other:?}"),
        }
        match handle(
            &state,
            env(Request::ResourceActivity { limit: Some(2) }, None),
        )
        .body
        {
            ReplyBody::Ok(Response::ResourceActivity { entries }) => {
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].action, "granted");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn resource_requests_publish_resources_changed() {
        let (_t, state) = state();
        let mut rx = state.events.subscribe();
        for req in [
            define("pi", None),
            acquire("pi"),
            release("pi", None),
            Request::DeleteResource { name: "pi".into() },
        ] {
            let kind = req.kind();
            let r = handle(&state, env(req, None));
            assert!(matches!(r.body, ReplyBody::Ok(_)), "{kind}: {r:?}");
            assert!(resources_changed(&drain(&mut rx)), "{kind}");
        }
        // Reads publish nothing.
        handle(&state, env(Request::ListResources, None));
        assert!(drain(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn defining_more_slots_grants_the_queue() {
        let (_t, state) = state();
        register(&state, "a1");
        register(&state, "c1");
        handle(&state, env(define("pi", None), None));
        handle(&state, as_agent(acquire("pi"), "a1"));
        handle(&state, as_agent(acquire("pi"), "c1"));
        handle(&state, env(define("pi", Some(2)), None));
        match handle(&state, env(Request::ListResources, None)).body {
            ReplyBody::Ok(Response::Resources { resources }) => {
                assert_eq!(resources[0].holders.len(), 2);
                assert!(resources[0].queue.is_empty());
            }
            other => panic!("{other:?}"),
        }
        // No herdr: c1's grant rides on its next reply.
        let r = handle(&state, as_agent(Request::ListResources, "c1"));
        assert_eq!(r.notices, ["tuido: resource \"pi\" is yours now"], "{r:?}");
    }

    fn activity(state: &Arc<State>) -> Vec<tuido_core::model::ResourceActivity> {
        match handle(state, env(Request::ResourceActivity { limit: None }, None)).body {
            ReplyBody::Ok(Response::ResourceActivity { entries }) => entries,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn user_force_release_tells_the_evicted_agent() {
        let (_t, state) = state();
        register(&state, "a1");
        register(&state, "b1");
        handle(&state, env(define("pi", None), None));
        handle(&state, as_agent(acquire("pi"), "a1"));
        handle(&state, as_agent(acquire("pi"), "b1"));
        let r = handle(&state, env(release("pi", Some("a1")), None));
        assert_eq!(r.body, ReplyBody::Ok(Response::Ok), "{r:?}");
        let r = handle(&state, as_agent(Request::ListResources, "a1"));
        assert_eq!(
            r.notices,
            ["tuido: the user released your hold on \"pi\"; acquire again before using it"],
            "{r:?}"
        );
        let released = activity(&state)
            .into_iter()
            .find(|a| a.action == "released")
            .unwrap();
        assert_eq!(released.actor, "user");
        assert_eq!(released.summary, "you released claude's hold on \"pi\"");
    }

    #[tokio::test]
    async fn user_removing_an_agent_from_the_queue_tells_it() {
        let (_t, state) = state();
        register(&state, "a1");
        register(&state, "b1");
        handle(&state, env(define("pi", None), None));
        handle(&state, as_agent(acquire("pi"), "a1"));
        handle(&state, as_agent(acquire("pi"), "b1"));
        let r = handle(&state, env(release("pi", Some("b1")), None));
        assert_eq!(r.body, ReplyBody::Ok(Response::Ok), "{r:?}");
        let r = handle(&state, as_agent(Request::ListResources, "b1"));
        assert_eq!(
            r.notices,
            ["tuido: the user removed you from the queue for \"pi\""],
            "{r:?}"
        );
        let acts = activity(&state);
        assert_eq!(acts[0].actor, "user");
        assert_eq!(
            acts[0].summary,
            "you removed claude from the queue for \"pi\""
        );
        // a1 was not touched: nothing for it.
        let r = handle(&state, as_agent(Request::ListResources, "a1"));
        assert!(r.notices.is_empty(), "{r:?}");
    }

    #[tokio::test]
    async fn own_release_is_credited_to_the_holder_without_a_notice() {
        let (_t, state) = state();
        register(&state, "a1");
        handle(&state, env(define("pi", None), None));
        handle(&state, as_agent(acquire("pi"), "a1"));
        let r = handle(&state, as_agent(release("pi", Some("a1")), "a1"));
        assert!(r.notices.is_empty(), "{r:?}");
        let acts = activity(&state);
        assert_eq!(acts[0].actor, "a1");
        assert_eq!(acts[0].summary, "claude released \"pi\"");
    }

    #[tokio::test]
    async fn holder_of_refuses_a_gone_agent() {
        let (_t, state) = state();
        register(&state, "a1");
        let mut s = state.store.lock().unwrap();
        s.mark_gone("a1", "exited", Utc::now()).unwrap();
        let caller = Caller {
            actor: "claude",
            agent: Some("a1"),
        };
        assert!(
            matches!(holder_of(&s, caller), Err(ServiceError::NotFound(m)) if m == "agent"),
            "gone agent must not hold"
        );
    }

    #[tokio::test]
    async fn unknown_agent_acquiring_is_not_found() {
        let (_t, state) = state();
        handle(&state, env(define("pi", None), None));
        let r = handle(&state, as_agent(acquire("pi"), "ghost"));
        assert_eq!(err_code(&r), ErrorCode::NotFound);
        assert!(
            matches!(&r.body, ReplyBody::Err(e) if e.message.contains("agent")),
            "{r:?}"
        );
        let r = handle(&state, as_agent(release("pi", None), "ghost"));
        assert_eq!(err_code(&r), ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn agent_cannot_register_as_user() {
        let (_t, state) = state();
        let reg = Request::RegisterAgent {
            agent_id: "user".into(),
            key: key(),
            pid: 1,
            host_pid: std::process::id(),
            hc_terminal: None,
            idea_batch: None,
        };
        let r = handle(&state, as_agent(reg, "user"));
        assert_eq!(err_code(&r), ErrorCode::Invalid);
    }

    #[tokio::test]
    async fn purposes_and_descriptions_stay_off_spans() {
        let (_t, state) = state();
        register(&state, "a1");
        let cap = SpanCapture::start();
        handle(
            &state,
            env(
                Request::DefineResource {
                    name: "pi".into(),
                    slots: None,
                    description: Some("Secret desc 9a1".into()),
                },
                None,
            ),
        );
        handle(
            &state,
            as_agent(
                Request::AcquireResource {
                    name: "pi".into(),
                    purpose: Some("Secret purpose 9a2".into()),
                },
                "a1",
            ),
        );
        handle(
            &state,
            env(
                Request::AcquireResource {
                    name: "pi".into(),
                    purpose: Some("x".repeat(2000)),
                },
                None,
            ),
        );
        let spans = cap.finish();
        assert!(!spans.is_empty());
        for span in &spans {
            assert!(!leaks(span, "Secret desc 9a1"), "{span:?}");
            assert!(!leaks(span, "Secret purpose 9a2"), "{span:?}");
        }
    }

    #[test]
    fn resources_changed_concerns_every_list() {
        assert!(concerns(&Event::ResourcesChanged, &key()));
    }

    #[tokio::test]
    async fn notices_stay_off_spans() {
        let (_t, state) = state();
        register(&state, "a1");
        state
            .store
            .lock()
            .unwrap()
            .add_nudge(
                crate::agents::NudgeTarget::Agent("a1"),
                "tuido: Secret nudge 4d2",
                Utc::now(),
            )
            .unwrap();
        let cap = SpanCapture::start();
        let r = handle(&state, as_agent(Request::GetList { key: key() }, "a1"));
        let spans = cap.finish();
        assert_eq!(r.notices, ["tuido: Secret nudge 4d2"]);
        assert!(!spans.is_empty());
        for span in &spans {
            assert!(!leaks(span, "Secret nudge 4d2"), "{span:?}");
        }
    }

    // ---- brainstorming helpers (plan F, task 3) ----

    use crate::herdr::{FakeHerdr, TerminalInfo};
    use crate::ideas::IdeasSetup;
    use crate::store::Store as TStore;
    use tuido_core::model::{BatchStatus, IdeaBatch};

    fn ideas_state() -> (tempfile::TempDir, Arc<FakeHerdr>, Arc<State>) {
        let t = tempfile::tempdir().unwrap();
        let store = TStore::open(&t.path().join("tuido.db")).unwrap();
        let fake = Arc::new(FakeHerdr::new());
        let herdr: Arc<dyn Herdr> = fake.clone();
        let setup = IdeasSetup {
            dir: t.path().join("ideas"),
            config: tuido_core::config::IdeasConfig::default(),
        };
        let state = State::with_herdr(store, Some(herdr))
            .with_ideas(Some(setup))
            .with_cwd_resolver(|_| key());
        (t, fake, Arc::new(state))
    }

    fn body_ok(r: Reply) -> Response {
        match r.body {
            ReplyBody::Ok(resp) => resp,
            other => panic!("{other:?}"),
        }
    }

    fn send_req() -> Request {
        Request::SendIdeas {
            key: key(),
            cwd: "/work".into(),
            hc_terminal: None,
        }
    }

    fn active_of(state: &State) -> Option<IdeaBatch> {
        state.store.lock().unwrap().active_batch(&key()).unwrap()
    }

    fn batch_file(t: &tempfile::TempDir, id: &str) -> std::path::PathBuf {
        t.path().join("ideas").join(format!("{id}.md"))
    }

    /// Draft some notes, send them, and register `helper` bound to the batch.
    async fn start_helper(state: &Arc<State>, helper: &str) -> String {
        let r = handle(
            state,
            env(
                Request::SetNotes {
                    key: key(),
                    body: "ideas".into(),
                },
                None,
            ),
        );
        body_ok(r);
        body_ok(handle_send_ideas(state, env(send_req(), None)).await);
        let id = active_of(state).expect("active batch").id;
        let reg = Request::RegisterAgent {
            agent_id: helper.into(),
            key: key(),
            pid: 1,
            host_pid: std::process::id(),
            hc_terminal: None,
            idea_batch: Some(id.clone()),
        };
        body_ok(handle(state, as_agent(reg, helper)));
        id
    }

    fn change_of(state: &State, todo_id: &str) -> Option<String> {
        active_of(state)?
            .todos
            .into_iter()
            .find(|t| t.todo_id == todo_id)
            .map(|t| t.change)
    }

    fn user_todo(state: &Arc<State>, title: &str) -> String {
        added_id(handle(state, env(add(title, None), None)))
    }

    #[tokio::test]
    async fn helper_is_planner_only() {
        let (_t, _fake, state) = ideas_state();
        start_helper(&state, "h1").await;
        let existing = user_todo(&state, "Existing");

        // Adding is allowed and recorded as added.
        let added = added_id(handle(&state, as_agent(add("Planned", None), "h1")));
        assert_eq!(change_of(&state, &added).as_deref(), Some("added"));

        // Starting and finishing are refused, with the same message.
        for status in [Status::InProgress, Status::Done] {
            let req = Request::UpdateTodo {
                key: key(),
                id: added.clone(),
                title: None,
                note: None,
                status: Some(status),
                url: None,
                description: None,
            };
            let r = handle(&state, as_agent(req, "h1"));
            assert_eq!(err_code(&r), ErrorCode::Invalid);
            match r.body {
                ReplyBody::Err(e) => assert!(
                    e.message
                        .ends_with("brainstorming agents plan; they don't start or finish todos"),
                    "{}",
                    e.message
                ),
                other => panic!("{other:?}"),
            }
        }
        let r = handle(
            &state,
            as_agent(
                Request::AcquireResource {
                    name: "pi".into(),
                    purpose: None,
                },
                "h1",
            ),
        );
        assert_eq!(err_code(&r), ErrorCode::Invalid);

        // A title edit, a move and a link on a user's todo are allowed and
        // recorded as updated.
        let edit = Request::UpdateTodo {
            key: key(),
            id: existing.clone(),
            title: Some("Renamed".into()),
            note: None,
            status: None,
            url: None,
            description: None,
        };
        body_ok(handle(&state, as_agent(edit, "h1")));
        assert_eq!(change_of(&state, &existing).as_deref(), Some("updated"));

        let other = user_todo(&state, "Other");
        let mv = Request::MoveTodo {
            key: key(),
            id: other.clone(),
            parent_id: Some(existing.clone()),
            position: None,
        };
        body_ok(handle(&state, as_agent(mv, "h1")));
        assert_eq!(change_of(&state, &other).as_deref(), Some("updated"));

        let third = user_todo(&state, "Third");
        let link = Request::AddLink {
            key: key(),
            id: third.clone(),
            blocker_id: added.clone(),
        };
        body_ok(handle(&state, as_agent(link, "h1")));
        assert_eq!(change_of(&state, &third).as_deref(), Some("updated"));
        // A non-helper agent's changes are not recorded.
        register(&state, "a1");
        let by_a1 = added_id(handle(&state, as_agent(add("Not planned", None), "a1")));
        assert_eq!(change_of(&state, &by_a1), None);
    }

    /// Register `id` on terminal `t` with `status`, optionally bound to batch.
    fn term_agent(state: &State, fake: &FakeHerdr, id: &str, t: &str, status: &str) {
        let mut s = state.store.lock().unwrap();
        let k = key();
        s.register_agent(
            AgentReg {
                id,
                key: &k,
                pid: 1,
                host_pid: 1,
                host_start: None,
                hc_terminal: Some(t),
                idea_batch: None,
            },
            "claude",
            Utc::now(),
        )
        .unwrap();
        let i = TerminalInfo {
            address: t.into(),
            state: "live".into(),
            status: Some(status.into()),
            ..Default::default()
        };
        s.set_agent_hc(id, &i).unwrap();
        fake.set(t, Some(i));
    }

    fn go_idle(state: &Arc<State>, fake: &FakeHerdr, id: &str, t: &str) -> bool {
        let i = TerminalInfo {
            address: t.into(),
            state: "live".into(),
            status: Some("idle".into()),
            ..Default::default()
        };
        fake.set(t, Some(i.clone()));
        crate::watcher::on_terminal(state, id, Ok(Some(i)), Utc::now())
    }

    const NUDGE: &str = "tuido: 1 new tasks from your ideas — see list_todos";

    #[tokio::test]
    async fn finish_nudges_one_idle_non_helper() {
        let (t, fake, state) = ideas_state();
        let batch = start_helper(&state, "h1").await;
        term_agent(&state, &fake, "a1", "t1", "working");
        term_agent(&state, &fake, "a2", "t2", "working");
        // The helper's own terminal is idle: it must never get the list nudge.
        {
            let mut s = state.store.lock().unwrap();
            let i = TerminalInfo {
                address: "th".into(),
                state: "live".into(),
                status: Some("idle".into()),
                ..Default::default()
            };
            let k = key();
            s.register_agent(
                AgentReg {
                    id: "h1",
                    key: &k,
                    pid: 1,
                    host_pid: 1,
                    host_start: None,
                    hc_terminal: Some("th"),
                    idea_batch: Some(&batch),
                },
                "claude",
                Utc::now(),
            )
            .unwrap();
            s.set_agent_hc("h1", &i).unwrap();
            fake.set("th", Some(i));
        }
        body_ok(handle(&state, as_agent(add("Planned", None), "h1")));
        assert!(batch_file(&t, &batch).exists());

        let fin = Request::FinishIdeas {
            summary: "Secret summary 5e1".into(),
        };
        let r = handle(&state, as_agent(fin, "h1"));
        assert_eq!(body_ok(r), Response::IdeasFinished { tasks: 1 });
        assert!(!batch_file(&t, &batch).exists(), "batch file removed");
        assert!(active_of(&state).is_none());
        // Everyone non-helper is working: nothing sent yet.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(fake.sends().is_empty(), "{:?}", fake.sends());

        // The first to go idle gets exactly one send.
        assert!(go_idle(&state, &fake, "a2", "t2"));
        assert_eq!(crate::watcher::try_nudge(&state, &*fake, "a2").await, 1);
        assert!(go_idle(&state, &fake, "a1", "t1"));
        assert_eq!(crate::watcher::try_nudge(&state, &*fake, "a1").await, 0);
        assert_eq!(fake.sends(), [("t2".to_string(), NUDGE.to_string())]);
        assert_eq!(
            state
                .store
                .lock()
                .unwrap()
                .pending_nudges_for("h1")
                .unwrap(),
            []
        );
    }

    #[tokio::test]
    async fn finish_sends_at_once_to_an_idle_agent() {
        let (_t, fake, state) = ideas_state();
        start_helper(&state, "h1").await;
        term_agent(&state, &fake, "a1", "t1", "idle");
        body_ok(handle(&state, as_agent(add("Planned", None), "h1")));
        let fin = Request::FinishIdeas {
            summary: "done".into(),
        };
        body_ok(handle(&state, as_agent(fin, "h1")));
        for _ in 0..200 {
            if !fake.sends().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(fake.sends(), [("t1".to_string(), NUDGE.to_string())]);
    }

    #[tokio::test]
    async fn finish_with_no_changes_sends_no_nudge() {
        let (_t, fake, state) = ideas_state();
        start_helper(&state, "h1").await;
        term_agent(&state, &fake, "a1", "t1", "idle");
        let fin = Request::FinishIdeas {
            summary: "nothing to do".into(),
        };
        let r = handle(&state, as_agent(fin, "h1"));
        assert_eq!(body_ok(r), Response::IdeasFinished { tasks: 0 });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(fake.sends().is_empty());
        let s = state.store.lock().unwrap();
        assert!(s.pending_nudges_for("a1").unwrap().is_empty());
        let b = s.list_batches(&key(), 5).unwrap();
        assert_eq!(b[0].status, BatchStatus::Archived);
        assert_eq!(b[0].summary.as_deref(), Some("nothing to do"));
    }

    #[tokio::test]
    async fn finish_from_non_helper_refused() {
        let (_t, _fake, state) = ideas_state();
        start_helper(&state, "h1").await;
        register(&state, "a1");
        let fin = || Request::FinishIdeas {
            summary: "x".into(),
        };
        let r = handle(&state, as_agent(fin(), "a1"));
        assert_eq!(err_code(&r), ErrorCode::Invalid);
        // The user has no batch either.
        let r = handle(&state, env(fin(), None));
        assert_eq!(err_code(&r), ErrorCode::Invalid);
        // The batch is untouched, and the helper can still finish it.
        assert!(active_of(&state).is_some());
        let r = handle(&state, as_agent(fin(), "h1"));
        assert_eq!(body_ok(r), Response::IdeasFinished { tasks: 0 });
        // A second finish finds no batch.
        let r = handle(&state, as_agent(fin(), "h1"));
        assert_eq!(err_code(&r), ErrorCode::Invalid);
    }

    #[tokio::test]
    async fn finish_stays_off_spans() {
        let (_t, _fake, state) = ideas_state();
        start_helper(&state, "h1").await;
        let cap = SpanCapture::start();
        let fin = Request::FinishIdeas {
            summary: "Secret summary 5e1".into(),
        };
        body_ok(handle(&state, as_agent(fin, "h1")));
        let spans = cap.finish();
        assert!(spans.iter().any(|s| s.name == "FinishIdeas"));
        for span in &spans {
            assert!(!leaks(span, "Secret summary 5e1"), "{span:?}");
        }
    }

    #[tokio::test]
    async fn send_attaches_the_helper_before_asking_hc_where_it_is() {
        let (_t, fake, state) = ideas_state();
        body_ok(handle(
            &state,
            env(
                Request::SetNotes {
                    key: key(),
                    body: "ideas".into(),
                },
                None,
            ),
        ));
        fake.hang_gets(true);
        let st = state.clone();
        let send = tokio::spawn(async move { handle_send_ideas(&st, env(send_req(), None)).await });
        for _ in 0..200 {
            if !fake.runs().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        // `hc get` is still pending, but the terminal is already recorded.
        let terminals = state.store.lock().unwrap().helper_terminals().unwrap();
        assert_eq!(terminals.len(), 1, "{terminals:?}");
        assert_eq!(terminals[0].1, "t1");
        fake.hang_gets(false);
        body_ok(send.await.unwrap());
    }

    #[tokio::test]
    async fn cancel_while_the_helper_starts_ends_cleanly() {
        let (t, fake, state) = ideas_state();
        body_ok(handle(
            &state,
            env(
                Request::SetNotes {
                    key: key(),
                    body: "ideas".into(),
                },
                None,
            ),
        ));
        fake.hang_runs(true);
        let st = state.clone();
        let send = tokio::spawn(async move { handle_send_ideas(&st, env(send_req(), None)).await });
        for _ in 0..200 {
            if !fake.runs().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let id = active_of(&state).expect("batch while starting").id;
        body_ok(handle(
            &state,
            env(Request::CancelIdeas { key: key() }, None),
        ));
        fake.hang_runs(false);
        // The cancel won the race: not an error, and the batch stays cancelled.
        let resp = body_ok(send.await.unwrap());
        let Response::Ideas {
            active, history, ..
        } = resp
        else {
            panic!("expected Ideas")
        };
        assert!(active.is_none());
        assert_eq!(history[0].summary.as_deref(), Some("cancelled"));
        assert!(!batch_file(&t, &id).exists());
    }

    #[tokio::test]
    async fn ideas_response_reports_hc_only_with_hc_and_ideas() {
        // hc present but no ideas setup: Send is not possible.
        let t = tempfile::tempdir().unwrap();
        let store = TStore::open(&t.path().join("tuido.db")).unwrap();
        let herdr: Arc<dyn Herdr> = Arc::new(FakeHerdr::new());
        let state = Arc::new(State::with_herdr(store, Some(herdr)));
        let r = handle(
            &state,
            env(
                Request::GetIdeas {
                    key: key(),
                    history: None,
                },
                None,
            ),
        );
        match body_ok(r) {
            Response::Ideas { hc, .. } => assert!(!hc),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn invalid_helper_command_creates_no_batch() {
        let (_t, _fake, state) = ideas_state();
        let mut state = Arc::try_unwrap(state).ok().expect("sole owner");
        if let Some(setup) = state.ideas.as_mut() {
            setup.config.helper_command = Some("claude \"oops".into());
        }
        let state = Arc::new(state);
        body_ok(handle(
            &state,
            env(
                Request::SetNotes {
                    key: key(),
                    body: "ideas".into(),
                },
                None,
            ),
        ));
        let r = handle_send_ideas(&state, env(send_req(), None)).await;
        assert_eq!(err_code(&r), ErrorCode::Invalid);
        assert!(
            state
                .store
                .lock()
                .unwrap()
                .list_batches(&key(), 5)
                .unwrap()
                .is_empty()
        );
    }
    fn finish_req() -> Request {
        Request::FinishIdeas {
            summary: "done".into(),
        }
    }

    fn msg_of(r: &Reply) -> String {
        match &r.body {
            ReplyBody::Err(e) => e.message.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn helper_stays_a_planner_after_finish() {
        let (_t, _fake, state) = ideas_state();
        start_helper(&state, "h1").await;
        let todo = user_todo(&state, "Existing");
        body_ok(handle(&state, as_agent(finish_req(), "h1")));
        assert!(active_of(&state).is_none());

        let start = Request::UpdateTodo {
            key: key(),
            id: todo,
            title: None,
            note: None,
            status: Some(Status::InProgress),
            url: None,
            description: None,
        };
        let r = handle(&state, as_agent(start, "h1"));
        assert_eq!(err_code(&r), ErrorCode::Invalid);
        assert!(
            msg_of(&r).ends_with("brainstorming agents plan; they don't start or finish todos"),
            "{}",
            msg_of(&r)
        );
        let acquire = Request::AcquireResource {
            name: "pi".into(),
            purpose: None,
        };
        let r = handle(&state, as_agent(acquire, "h1"));
        assert_eq!(err_code(&r), ErrorCode::Invalid);
        assert!(
            msg_of(&r).ends_with("brainstorming agents plan; they don't acquire resources"),
            "{}",
            msg_of(&r)
        );
    }

    #[tokio::test]
    async fn unbound_sub_agent_of_the_helper_is_refused_too() {
        let (_t, _fake, state) = ideas_state();
        let batch = start_helper(&state, "h1").await;
        let todo = user_todo(&state, "Existing");
        // A sub-agent inherits TUIDO_IDEA_BATCH: it registers with the batch
        // but never gets bound (the helper holds the binding).
        let reg = Request::RegisterAgent {
            agent_id: "sub".into(),
            key: key(),
            pid: 1,
            host_pid: std::process::id(),
            hc_terminal: None,
            idea_batch: Some(batch),
        };
        body_ok(handle(&state, as_agent(reg, "sub")));
        let start = Request::UpdateTodo {
            key: key(),
            id: todo,
            title: None,
            note: None,
            status: Some(Status::Done),
            url: None,
            description: None,
        };
        let r = handle(&state, as_agent(start, "sub"));
        assert_eq!(err_code(&r), ErrorCode::Invalid);
        assert!(msg_of(&r).ends_with("they don't start or finish todos"));
    }

    #[tokio::test]
    async fn finish_after_the_batch_ended_says_why() {
        let (_t, _fake, state) = ideas_state();
        let batch = start_helper(&state, "h1").await;
        body_ok(handle(
            &state,
            env(Request::CancelIdeas { key: key() }, None),
        ));
        let r = handle(&state, as_agent(finish_req(), "h1"));
        assert_eq!(err_code(&r), ErrorCode::Invalid);
        assert!(msg_of(&r).ends_with("this brainstorm was cancelled by the user"));

        // Another batch that was archived or abandoned some other way.
        let (_t2, _f2, state2) = ideas_state();
        start_helper(&state2, "h2").await;
        body_ok(handle(&state2, as_agent(finish_req(), "h2")));
        let r = handle(&state2, as_agent(finish_req(), "h2"));
        assert!(msg_of(&r).ends_with("this brainstorm already ended"));
        let _ = batch;
    }

    #[tokio::test]
    async fn send_ideas_stays_off_spans() {
        let (_t, _fake, state) = ideas_state();
        body_ok(handle(
            &state,
            env(
                Request::SetNotes {
                    key: key(),
                    body: "Secret draft 6f3".into(),
                },
                None,
            ),
        ));
        let cap = SpanCapture::start();
        body_ok(handle_send_ideas(&state, env(send_req(), None)).await);
        let spans = cap.finish();
        assert!(spans.iter().any(|s| s.name == "SendIdeas"));
        for span in &spans {
            assert!(!leaks(span, "Secret draft 6f3"), "{span:?}");
        }
    }
}
