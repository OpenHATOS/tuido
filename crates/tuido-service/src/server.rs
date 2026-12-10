//! The Unix-socket server: one task per connection, NDJSON in and out.

use std::fs::File;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast;
use tuido_core::model::ListKey;
use tuido_core::protocol::{
    Envelope, ErrorBody, ErrorCode, Event, EventFrame, Reply, ReplyBody, Request, Response,
};

use crate::ServiceError;
use crate::store::{NewTodo, Notes, Store, TodoChanges};
use crate::upgrade;

/// Default and maximum number of hits returned by `Search`.
const SEARCH_DEFAULT: u32 = 20;
const SEARCH_MAX: u32 = 100;
/// Default and maximum number of activity entries returned by `GetActivity`.
pub const ACTIVITY_DEFAULT: u32 = 20;
pub const ACTIVITY_MAX: u32 = 500;

/// Shared by every connection.
pub struct State {
    store: Mutex<Store>,
    events: broadcast::Sender<Event>,
}

impl State {
    pub fn new(store: Store) -> State {
        State {
            store: Mutex::new(store),
            events: broadcast::channel(256).0,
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

/// Accept until `stop` resolves. On `Stop::Upgrade`, first broadcast
/// `Event::Restarting`, then wait 200 ms so subscriber tasks can write it.
pub async fn serve(
    listener: UnixListener,
    store: Store,
    stop: impl Future<Output = Stop>,
) -> Result<Stop, ServiceError> {
    let state = Arc::new(State::new(store));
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
                    if let Err(e) = connection(state, stream).await {
                        tracing::debug!("connection ended: {e}");
                    }
                });
            }
        }
    }
}

async fn connection(state: Arc<State>, stream: UnixStream) -> Result<(), ServiceError> {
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
                    },
                )
                .await?;
                continue;
            }
        };
        if let Request::Subscribe { key } = &env.req {
            let key = key.clone();
            let rx = state.events.subscribe();
            write_json(
                &mut w,
                &Reply {
                    id: env.id,
                    body: ReplyBody::Ok(Response::Subscribed),
                },
            )
            .await?;
            return stream_events(rx, key, lines, w).await;
        }
        let reply = handle(&state, env);
        write_json(&mut w, &reply).await?;
    }
    Ok(())
}

/// Forward events for `key` until the client hangs up.
async fn stream_events(
    mut rx: broadcast::Receiver<Event>,
    key: ListKey,
    mut lines: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    mut w: OwnedWriteHalf,
) -> Result<(), ServiceError> {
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
        | Event::NotesChanged { key: k } => k == key,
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
    let body = match execute(state, &env.actor, env.req) {
        Ok((resp, event)) => {
            if let Some(ev) = event {
                // No subscribers is fine.
                let _ = state.events.send(ev);
            }
            ReplyBody::Ok(resp)
        }
        Err(e) => ReplyBody::Err(e.to_body()),
    };
    Reply { id: env.id, body }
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
            let todo = store.update_todo(&key, &id, ch, actor)?;
            changed(key, todo)
        }
        Request::MoveTodo {
            key,
            id,
            parent_id,
            position,
        } => {
            let todo = store.move_todo(&key, &id, parent_id.as_deref(), position, actor)?;
            changed(key, todo)
        }
        Request::DeleteTodo { key, id } => {
            store.delete_todo(&key, &id, actor)?;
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
