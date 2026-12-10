//! The interactive pane: live view of the list, with light editing.
//!
//! Three moving parts feed one channel: a thread reading the terminal, a sync
//! task that keeps a subscription to the service and refetches on every
//! change, and short-lived tasks that send the user's edits.

pub mod app;
pub mod notes;
pub mod ui;

use std::ffi::OsString;
use std::ops::ControlFlow;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Utc};
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event as TermEvent, KeyEvent, KeyEventKind,
    MouseEvent,
};
use ratatui::crossterm::execute;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tuido_core::client::{ServiceClient, ensure_running};
use tuido_core::config::Config;
use tuido_core::exec::check_exec_format;
use tuido_core::model::{Activity, ListKey, Todo};
use tuido_core::paths::Paths;
use tuido_core::protocol::{Event, Request, Response, SearchHit};

use crate::commands::USER;
use app::{Action, App, Connection};

/// How many activity entries the pane fetches.
const ACTIVITY_FETCH: u32 = 20;

/// How many past idea batches the pane fetches.
const IDEAS_HISTORY: u32 = 50;

enum Msg {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Redraw,
    Snapshot(Vec<Todo>, Vec<Activity>),
    Connection(Connection),
    Error(String),
    /// The service is about to exec a new version.
    Restart,
    SearchResults {
        seq: u64,
        hits: Vec<SearchHit>,
    },
    Other {
        key: ListKey,
        id: String,
        todos: Vec<Todo>,
    },
    /// The list's notes and their `updated_at`, from `GetNotes`.
    Notes(String, Option<DateTime<Utc>>),
    /// The list's live agents, from `ListAgents`.
    Agents(Vec<tuido_core::model::Agent>),
    /// Every shared resource, from `ListResources`.
    Resources(Vec<tuido_core::model::Resource>),
    /// The list's idea batches, from `GetIdeas`.
    Ideas {
        active: Option<tuido_core::model::IdeaBatch>,
        history: Vec<tuido_core::model::IdeaBatch>,
        hc: bool,
    },
    NotesSaved {
        body: String,
        updated_at: Option<DateTime<Utc>>,
    },
    NotesSaveFailed(String),
}

/// State carried across a self-restart, from the hidden CLI flags.
pub struct Restore {
    pub select: Option<String>,
    pub restarted: bool,
}

/// Footer notice in the process a restart started.
const RESTARTED: &str = "restarted: new version";

pub async fn run(paths: Paths, config: Config, key: ListKey, restore: Restore) -> Result<()> {
    // Captured first: once an upgrade replaces the file, /proc/self/exe
    // names the deleted inode, not the new binary.
    let exe = std::env::current_exe();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let (tx, mut rx) = unbounded_channel();
    let input = Arc::new(InputGate::default());
    spawn_input(tx.clone(), input.clone());
    tokio::spawn(sync(
        paths.clone(),
        config.clone(),
        key.clone(),
        tx.clone(),
        restore.restarted,
    ));

    let (saves, save_rx) = unbounded_channel();
    {
        let (paths, config, key) = (paths.clone(), config.clone(), key.clone());
        tokio::spawn(save_worker(save_rx, tx.clone(), move |body| {
            let (paths, config, key) = (paths.clone(), config.clone(), key.clone());
            async move {
                match perform(&paths, &config, key, Action::SaveNotes { body }).await {
                    Ok(Some(msg)) => msg,
                    Ok(None) => Msg::NotesSaveFailed("no reply to SetNotes".into()),
                    Err(e) => Msg::NotesSaveFailed(e.to_string()),
                }
            }
        }));
    }

    let mut terminal = enter_terminal();
    let mut app = App::new(&key);
    let mut quit_done = false;
    if restore.restarted {
        app.message = Some(RESTARTED.into());
    }
    if let Some(id) = restore.select {
        app.select_on_load(id);
    }
    let result = loop {
        if let Err(e) = terminal.draw(|f| ui::render(f, &mut app)) {
            break Err(e.into());
        }
        let deadline = app.save_deadline();
        let msg = tokio::select! {
            msg = rx.recv() => msg,
            () = async {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d.into()).await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(action) = app.autosave_due(Instant::now()) {
                    spawn_action(&paths, &config, &key, &tx, &saves, action);
                }
                continue;
            }
        };
        let Some(msg) = msg else {
            break Ok(());
        };
        match msg {
            Msg::Key(_) | Msg::Mouse(_) => match input_action(&mut app, &msg) {
                Some(Action::Quit) if quit_held(&mut app) => {}
                Some(Action::Quit) => {
                    let save = match quit_save(&app) {
                        Some(body) => save_notes(&saves, body).await,
                        None => Ok(()),
                    };
                    if quit_now(&mut app, save) {
                        quit_done = true;
                        break Ok(());
                    }
                }
                // The prompt that held a restart back just closed: send its
                // edit first (awaited, so it lands before the exec), then go.
                action if app.take_due_restart() => {
                    if let Some(save @ Action::SaveNotes { .. }) = action {
                        // Through the worker, so the awaited save below lands after it.
                        spawn_action(&paths, &config, &key, &tx, &saves, save);
                    } else if let Some(action) = action {
                        match perform(&paths, &config, key.clone(), action).await {
                            Ok(Some(msg)) => {
                                let _ = tx.send(msg);
                            }
                            Ok(None) => {}
                            Err(e) => {
                                // Show the error; restart on the next key instead.
                                app.message = Some(e.to_string());
                                app.hold_restart();
                                let _ = app.restart_requested(); // re-arm: now pending
                                continue;
                            }
                        }
                    }
                    let save = save_before_restart(&saves, &app).await;
                    if !restart_after_save(&mut app, save) {
                        continue;
                    }
                    let err = reexec(&exe, &args, &app);
                    terminal = enter_terminal();
                    app.message = Some(format!("restart failed: {err}"));
                }
                Some(Action::Restart) => {}
                Some(Action::OpenUrl { url }) => {
                    if let Err(e) = open_url(&url) {
                        app.message = Some(e.to_string());
                    }
                }
                Some(Action::EditDescription { id, current }) => {
                    // Stop the input thread reading keys meant for the editor,
                    // hand it the terminal, then take the terminal back.
                    // `pause` returns once any read already under way is over.
                    let gate = input.clone();
                    let _ = tokio::task::spawn_blocking(move || gate.pause()).await;
                    leave_terminal();
                    let edited =
                        tokio::task::spawn_blocking(move || crate::editor::edit(&current)).await;
                    terminal = enter_terminal();
                    input.resume();
                    match edited {
                        Ok(Ok(Some(description))) => {
                            // Awaited, not spawned: a restart queued while the
                            // editor was open runs next and must not lose it.
                            let description_kept = description.clone();
                            let req = Request::UpdateTodo {
                                key: key.clone(),
                                id,
                                title: None,
                                note: None,
                                status: None,
                                url: None,
                                description: Some(description),
                            };
                            let r = async {
                                ensure_running(&paths, &config).await?.call(USER, req).await
                            }
                            .await;
                            if let Err(e) = r {
                                // A restart may be queued behind the editor:
                                // hold it so this error is seen first.
                                app.message =
                                    Some(crate::editor::unsaved_message(&e, &description_kept));
                                app.hold_restart();
                            }
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => app.message = Some(format!("{e:#}")),
                        Err(e) => app.message = Some(e.to_string()),
                    }
                }
                Some(action) => spawn_action(&paths, &config, &key, &tx, &saves, action),
                None => {}
            },
            Msg::Redraw => {}
            Msg::Agents(agents) => app.set_agents(agents),
            Msg::Resources(resources) => app.set_resources(resources),
            Msg::Snapshot(todos, activity) => app.set_snapshot(todos, activity),
            Msg::Connection(c) => app.connection = c,
            Msg::Error(e) => {
                app.send_failed();
                app.message = Some(e);
            }
            Msg::SearchResults { seq, hits } => app.set_hits(seq, hits),
            Msg::Other { key, id, todos } => app.show_other(key, id, todos),
            Msg::Notes(body, updated_at) => {
                if let Some(action) = app.set_notes(body, updated_at) {
                    spawn_action(&paths, &config, &key, &tx, &saves, action);
                }
            }
            Msg::NotesSaved { body, updated_at } => {
                if let Some(action) = app.notes_saved(body, updated_at) {
                    spawn_action(&paths, &config, &key, &tx, &saves, action);
                }
            }
            Msg::NotesSaveFailed(err) => app.notes_save_failed(err, Instant::now()),
            Msg::Ideas {
                active,
                history,
                hc,
            } => {
                if let Some(action) = app.set_ideas(active, history, hc) {
                    spawn_action(&paths, &config, &key, &tx, &saves, action);
                }
            }
            Msg::Restart => {
                if let Some(Action::Restart) = app.restart_requested() {
                    let save = save_before_restart(&saves, &app).await;
                    if !restart_after_save(&mut app, save) {
                        continue;
                    }
                    let err = reexec(&exe, &args, &app);
                    terminal = enter_terminal();
                    app.message = Some(format!("restart failed: {err}"));
                }
            }
        }
    };
    leave_terminal();
    if !quit_done {
        // Best effort: the loop ended without the quit path's save.
        let _ = save_unsaved(&saves, &app).await;
    }
    result
}

/// The terminal in raw mode on the alternate screen, with mouse capture.
fn enter_terminal() -> DefaultTerminal {
    let terminal = ratatui::init();
    // ratatui's panic hook restores the terminal but doesn't release the mouse.
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = execute!(std::io::stdout(), DisableMouseCapture);
            previous(info);
        }));
    });
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    terminal
}

/// Undo `enter_terminal`.
fn leave_terminal() {
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
}

/// A key or mouse message, run through the app; every other message does nothing.
fn input_action(app: &mut App, msg: &Msg) -> Option<Action> {
    match msg {
        Msg::Key(k) => app.on_key(*k),
        Msg::Mouse(m) => app.on_mouse(*m, Instant::now()),
        _ => None,
    }
}

/// A notes save for `save_worker`. With `done`, the result goes there
/// (an awaited save: quit, re-exec) instead of back on the message channel.
struct SaveJob {
    body: String,
    done: Option<oneshot::Sender<std::result::Result<(), String>>>,
}

/// Run notes saves one at a time, in order: each opens its own connection
/// and the service serves connections concurrently, so only this keeps a
/// later save from landing before an earlier one.
async fn save_worker<F, Fut>(
    mut jobs: UnboundedReceiver<SaveJob>,
    tx: UnboundedSender<Msg>,
    save: F,
) where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Msg>,
{
    while let Some(job) = jobs.recv().await {
        let msg = save(job.body).await;
        match job.done {
            None => {
                let _ = tx.send(msg);
            }
            Some(done) => {
                let _ = done.send(match msg {
                    Msg::NotesSaveFailed(e) => Err(e),
                    _ => Ok(()),
                });
            }
        }
    }
}

/// Run `action` on a task; its reply (or error) comes back on `tx`. Notes
/// saves go to the save worker instead.
fn spawn_action(
    paths: &Paths,
    config: &Config,
    key: &ListKey,
    tx: &UnboundedSender<Msg>,
    saves: &UnboundedSender<SaveJob>,
    action: Action,
) {
    if let Action::SaveNotes { body } = action {
        if saves.send(SaveJob { body, done: None }).is_err() {
            let _ = tx.send(Msg::NotesSaveFailed("save task gone".into()));
        }
        return;
    }
    let (paths, config, key, tx) = (paths.clone(), config.clone(), key.clone(), tx.clone());
    tokio::spawn(async move {
        match perform(&paths, &config, key, action).await {
            Ok(Some(msg)) => {
                let _ = tx.send(msg);
            }
            Ok(None) => {}
            Err(e) => {
                let _ = tx.send(Msg::Error(e.to_string()));
            }
        }
    });
}

/// Write `body` as this list's notes, awaited. Queued behind any save in
/// flight, so it lands last.
async fn save_notes(
    saves: &UnboundedSender<SaveJob>,
    body: String,
) -> std::result::Result<(), String> {
    let (done, wait) = oneshot::channel();
    saves
        .send(SaveJob {
            body,
            done: Some(done),
        })
        .map_err(|_| "save task gone".to_string())?;
    wait.await.map_err(|_| "save task gone".to_string())?
}

/// Retry `save` with backoff (100, 200, 400 ms…) while the next try still
/// starts within `budget`; the last error otherwise.
async fn save_with_retry<F, Fut>(mut save: F, budget: Duration) -> std::result::Result<(), String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<(), String>>,
{
    let start = Instant::now();
    let mut delay = Duration::from_millis(100);
    loop {
        let err = match save().await {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        if start.elapsed() + delay > budget {
            return Err(err);
        }
        tokio::time::sleep(delay).await;
        delay *= 2;
    }
}

/// Save the unsaved notes, if any, before a re-exec. The service is in its
/// own restart window (it stops accepting, then drops the listener), so the
/// first tries are often reset: retry for up to `RESTART_QUIET`, still
/// through the FIFO save worker.
async fn save_before_restart(
    saves: &UnboundedSender<SaveJob>,
    app: &App,
) -> std::result::Result<(), String> {
    match app.unsaved_notes() {
        Some(body) => save_with_retry(|| save_notes(saves, body.clone()), RESTART_QUIET).await,
        None => Ok(()),
    }
}

/// Save the unsaved notes, if any, before a re-exec.
async fn save_unsaved(
    saves: &UnboundedSender<SaveJob>,
    app: &App,
) -> std::result::Result<(), String> {
    match app.unsaved_notes() {
        Some(body) => save_notes(saves, body).await,
        None => Ok(()),
    }
}

/// Text typed before a brainstorm locked the draft can't be saved: the first
/// quit says so and stays, a second in a row (`quit_anyway`) goes.
fn quit_held(app: &mut App) -> bool {
    if app.held_notes() && !app.quit_anyway {
        app.quit_anyway = true;
        app.message =
            Some("unsaved ideas can't be saved while brainstorming — q again quits anyway".into());
        return true;
    }
    false
}

/// What a quit must save first: always tried, even after a failed attempt.
fn quit_save(app: &App) -> Option<String> {
    app.unsaved_notes()
}

/// Whether to quit, given the save of unsaved notes (`Ok` when none was
/// needed). A failed save keeps the pane open once; a second quit in a row
/// (`quit_anyway`) goes despite another failure.
fn quit_now(app: &mut App, save: std::result::Result<(), String>) -> bool {
    match save {
        Ok(()) => true,
        Err(_) if app.quit_anyway => true,
        Err(e) => {
            app.quit_anyway = true;
            app.message = Some(format!("notes not saved: {e} — q again quits anyway"));
            false
        }
    }
}

/// Whether to re-exec, given the save of unsaved notes. A failed save shows
/// the error and holds the restart until the next key.
fn restart_after_save(app: &mut App, save: std::result::Result<(), String>) -> bool {
    match save {
        Ok(()) => true,
        Err(e) => {
            app.message = Some(format!("notes not saved: {e}"));
            app.hold_restart();
            let _ = app.restart_requested(); // re-arm: now pending
            false
        }
    }
}

/// Hand the terminal back and replace this process with `exe`, keeping the
/// selection. Returns only on failure, with the terminal restored (the caller
/// re-inits it).
fn reexec(exe: &std::io::Result<PathBuf>, args: &[OsString], app: &App) -> std::io::Error {
    let selected = app.selected_node().map(|n| n.todo.id.clone());
    leave_terminal();
    let exe = match exe {
        Ok(p) => p,
        Err(e) => return std::io::Error::new(e.kind(), e.to_string()),
    };
    // `exec` runs non-ELF files with /bin/sh (execvp's ENOEXEC fallback), so
    // refuse those rather than become a shell.
    if let Err(e) = check_exec_format(exe) {
        return e;
    }
    // Last chance to export: exec discards the SDK's batches.
    tuido_core::telemetry::flush();
    Command::new(exe)
        .args(restart_args(args, selected.as_deref()))
        .exec()
}

/// Original args minus any --select <v> / --restarted, plus `--restarted` and `--select <id>` if given.
fn restart_args(original: &[OsString], select: Option<&str>) -> Vec<OsString> {
    let mut out = Vec::with_capacity(original.len() + 3);
    let mut it = original.iter();
    while let Some(a) = it.next() {
        if a == "--restarted" {
            continue;
        }
        if a == "--select" {
            it.next();
            continue;
        }
        if a.to_str().is_some_and(|s| s.starts_with("--select=")) {
            continue;
        }
        out.push(a.clone());
    }
    out.push("--restarted".into());
    if let Some(id) = select {
        out.push("--select".into());
        out.push(id.into());
    }
    out
}

/// How often the input thread checks whether it is paused, and how long it
/// waits for a key before looking again.
const INPUT_POLL: Duration = Duration::from_millis(50);

/// Lets the UI take the terminal away from the input thread. The thread does
/// each poll-and-read inside `read`; `pause` returns only once a read that
/// was under way has finished, and no later one starts until `resume`. That
/// is what makes a fixed sleep before handing the terminal to an editor
/// unnecessary.
#[derive(Default)]
struct InputGate {
    paused: AtomicBool,
    busy: std::sync::Mutex<()>,
}

impl InputGate {
    /// Run `f` unless paused; `None` if it didn't run.
    fn read<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        if self.paused.load(Ordering::SeqCst) {
            return None;
        }
        let _busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        // `pause` may have set the flag between the check and the lock.
        if self.paused.load(Ordering::SeqCst) {
            return None;
        }
        Some(f())
    }

    /// Stop reads, waiting out one that is in flight (at most `INPUT_POLL`).
    fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        drop(self.busy.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }
}

/// Forward terminal key presses and resizes. Ends when the UI is gone.
/// While the gate is paused (an editor owns the terminal) it reads nothing.
fn spawn_input(tx: UnboundedSender<Msg>, gate: Arc<InputGate>) {
    std::thread::spawn(move || {
        loop {
            // Break: the terminal is gone. Continue(None): nothing to forward.
            let polled = gate.read(|| match event::poll(INPUT_POLL) {
                Ok(true) => match event::read() {
                    Ok(TermEvent::Key(k)) if k.kind == KeyEventKind::Press => {
                        ControlFlow::Continue(Some(Msg::Key(k)))
                    }
                    Ok(TermEvent::Mouse(m)) => ControlFlow::Continue(Some(Msg::Mouse(m))),
                    Ok(TermEvent::Resize(..)) => ControlFlow::Continue(Some(Msg::Redraw)),
                    Ok(_) => ControlFlow::Continue(None),
                    Err(_) => ControlFlow::Break(()),
                },
                Ok(false) => ControlFlow::Continue(None),
                Err(_) => ControlFlow::Break(()),
            });
            match polled {
                None => std::thread::sleep(INPUT_POLL),
                Some(ControlFlow::Continue(None)) => {}
                Some(ControlFlow::Continue(Some(msg))) => {
                    if tx.send(msg).is_err() {
                        return;
                    }
                }
                Some(ControlFlow::Break(())) => return,
            }
        }
    });
}

/// After a self-restart, how long reconnect errors stay out of the footer.
/// The new process starts while the old service is still in its pre-exec
/// grace period, so its first connection is usually reset.
const RESTART_QUIET: Duration = Duration::from_secs(3);

/// Keep the pane current: fetch, subscribe, refetch on each event; on any
/// failure show offline and retry every second. When `restarted`, errors
/// before the first live connection (within `RESTART_QUIET`) are not shown,
/// so they don't replace the "restarted" notice.
async fn sync(
    paths: Paths,
    config: Config,
    key: ListKey,
    tx: UnboundedSender<Msg>,
    restarted: bool,
) {
    let mut quiet_until = restarted.then(|| Instant::now() + RESTART_QUIET);
    loop {
        let result: tuido_core::Result<()> = async {
            let mut client = ensure_running(&paths, &config).await?;
            let mut events = ServiceClient::connect(&paths)
                .await?
                .subscribe(USER, key.clone())
                .await?;
            send_snapshot(&mut client, &key, &tx, true).await?;
            let _ = tx.send(Msg::Connection(Connection::Live));
            quiet_until = None;
            while let Some(ev) = events.next().await {
                match ev? {
                    Event::Restarting => {
                        // The connection drops next; if the restart is
                        // deferred, the usual reconnect follows.
                        let _ = tx.send(Msg::Restart);
                    }
                    // Global: only the strip needs refetching.
                    Event::ResourcesChanged => send_resources(&mut client, &tx).await,
                    // The batches change only with these two events.
                    Event::IdeasChanged { .. } | Event::NotesChanged { .. } => {
                        send_snapshot(&mut client, &key, &tx, true).await?
                    }
                    _ => send_snapshot(&mut client, &key, &tx, false).await?,
                }
            }
            Ok(())
        }
        .await;
        if tx.send(Msg::Connection(Connection::Offline)).is_err() {
            return;
        }
        if let Err(e) = result
            && !quiet_until.is_some_and(|t| Instant::now() < t)
        {
            let _ = tx.send(Msg::Error(e.to_string()));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn send_snapshot(
    client: &mut ServiceClient,
    key: &ListKey,
    tx: &UnboundedSender<Msg>,
    ideas: bool,
) -> tuido_core::Result<()> {
    let Response::List { todos, .. } = client
        .call(USER, Request::GetList { key: key.clone() })
        .await?
    else {
        return Err(tuido_core::Error::Protocol(
            "unexpected reply to GetList".into(),
        ));
    };
    let Response::Activity { entries } = client
        .call(
            USER,
            Request::GetActivity {
                key: key.clone(),
                limit: Some(ACTIVITY_FETCH),
            },
        )
        .await?
    else {
        return Err(tuido_core::Error::Protocol(
            "unexpected reply to GetActivity".into(),
        ));
    };
    let _ = tx.send(Msg::Snapshot(todos, entries));
    let Response::Notes {
        body, updated_at, ..
    } = client
        .call(USER, Request::GetNotes { key: key.clone() })
        .await?
    else {
        return Err(tuido_core::Error::Protocol(
            "unexpected reply to GetNotes".into(),
        ));
    };
    let _ = tx.send(Msg::Notes(body, updated_at));
    // An error reply (an old service) leaves the draft unlocked.
    if ideas
        && let Ok(Response::Ideas {
            active,
            history,
            hc,
        }) = client
            .call(
                USER,
                Request::GetIdeas {
                    key: key.clone(),
                    history: Some(IDEAS_HISTORY),
                },
            )
            .await
    {
        let _ = tx.send(Msg::Ideas {
            active,
            history,
            hc,
        });
    }
    // An error reply (an old service) leaves the strip empty.
    let agents = match client
        .call(
            USER,
            Request::ListAgents {
                key: key.clone(),
                all: false,
            },
        )
        .await
    {
        Ok(Response::Agents { agents }) => agents,
        _ => Vec::new(),
    };
    let _ = tx.send(Msg::Agents(agents));
    send_resources(client, tx).await;
    Ok(())
}

/// Fetch the resources strip. An error reply (an old service, a failed
/// call) leaves the previous strip in place.
async fn send_resources(client: &mut ServiceClient, tx: &UnboundedSender<Msg>) {
    if let Ok(Response::Resources { resources }) = client.call(USER, Request::ListResources).await {
        let _ = tx.send(Msg::Resources(resources));
    }
}

/// Run `action` inside a `tui_action` span, so the service request shares its trace.
async fn perform(
    paths: &Paths,
    config: &Config,
    key: ListKey,
    action: Action,
) -> tuido_core::Result<Option<Msg>> {
    use tracing::Instrument as _;
    let name = action.name();
    let span = tracing::info_span!(
        "tui_action",
        otel.name = %format!("tui {name}"),
        action = name,
    );
    perform_inner(paths, config, key, action)
        .instrument(span)
        .await
}

async fn perform_inner(
    paths: &Paths,
    config: &Config,
    key: ListKey,
    action: Action,
) -> tuido_core::Result<Option<Msg>> {
    let req = match action {
        Action::Quit => return Ok(None),
        Action::Add { parent_id, title } => Request::AddTodo {
            key,
            parent_id,
            title,
            note: None,
            url: None,
            description: None,
            blocks: None,
        },
        Action::SetStatus { id, status } => Request::UpdateTodo {
            key,
            id,
            title: None,
            note: None,
            status: Some(status),
            url: None,
            description: None,
        },
        Action::Rename { id, title } => Request::UpdateTodo {
            key,
            id,
            title: Some(title),
            note: None,
            status: None,
            url: None,
            description: None,
        },
        Action::Delete { id } => Request::DeleteTodo { key, id },
        Action::Unclaim(id) => Request::Unclaim { key, id },
        Action::ForceRelease { name, holder } => Request::ReleaseResource {
            name,
            holder: Some(holder),
        },
        Action::AddBlocker {
            blocks,
            parent_id,
            title,
        } => Request::AddTodo {
            key,
            parent_id,
            title,
            note: None,
            url: None,
            description: None,
            blocks: Some(blocks),
        },
        Action::SetUrl { id, url } => Request::UpdateTodo {
            key,
            id,
            title: None,
            note: None,
            status: None,
            url: Some(url),
            description: None,
        },
        Action::SendIdeas => {
            let cwd = std::env::current_dir()?;
            // The TUI's own terminal, if it runs under herdr.
            let hc_terminal = std::env::var("HC_TERMINAL_ID")
                .ok()
                .filter(|t| !t.is_empty());
            Request::SendIdeas {
                key,
                cwd,
                hc_terminal,
            }
        }
        Action::CancelIdeas => Request::CancelIdeas { key },
        // Handled in the event loop: they need the terminal or the process.
        Action::OpenUrl { .. } | Action::EditDescription { .. } | Action::Restart => {
            return Ok(None);
        }
        Action::Search {
            seq,
            query,
            all_lists,
            include_done,
        } => {
            let reply = ensure_running(paths, config)
                .await?
                .call(
                    USER,
                    Request::Search {
                        key,
                        query,
                        all_lists,
                        include_done,
                        limit: None,
                    },
                )
                .await?;
            let Response::SearchResults { hits } = reply else {
                return Err(tuido_core::Error::Protocol(
                    "unexpected reply to Search".into(),
                ));
            };
            return Ok(Some(Msg::SearchResults { seq, hits }));
        }
        Action::OpenOther { key, id } => {
            let reply = ensure_running(paths, config)
                .await?
                .call(USER, Request::GetList { key: key.clone() })
                .await?;
            let Response::List { todos, .. } = reply else {
                return Err(tuido_core::Error::Protocol(
                    "unexpected reply to GetList".into(),
                ));
            };
            return Ok(Some(Msg::Other { key, id, todos }));
        }
        // A failure comes back as a message, so the editor can retry.
        Action::SaveNotes { body } => {
            let reply = async {
                ensure_running(paths, config)
                    .await?
                    .call(
                        USER,
                        Request::SetNotes {
                            key,
                            body: body.clone(),
                        },
                    )
                    .await
            }
            .await;
            return Ok(Some(match reply {
                Ok(Response::Notes { updated_at, .. }) => Msg::NotesSaved { body, updated_at },
                Ok(_) => Msg::NotesSaveFailed("unexpected reply to SetNotes".into()),
                Err(e) => Msg::NotesSaveFailed(e.to_string()),
            }));
        }
    };
    let is_ideas = matches!(req, Request::SendIdeas { .. } | Request::CancelIdeas { .. });
    let reply = ensure_running(paths, config).await?.call(USER, req).await?;
    if is_ideas
        && let Response::Ideas {
            active,
            history,
            hc,
        } = reply
    {
        return Ok(Some(Msg::Ideas {
            active,
            history,
            hc,
        }));
    }
    Ok(None)
}

/// Open `url` in the desktop's browser, detached; reaped on a thread.
fn open_url(url: &str) -> std::io::Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut child = std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pausing_input_waits_for_the_read_in_flight_and_stops_later_ones() {
        let gate = Arc::new(InputGate::default());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (g, r) = (gate.clone(), reads.clone());
        let reader = std::thread::spawn(move || {
            // One slow read, then keep trying.
            g.read(|| {
                started_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(200));
                r.fetch_add(1, Ordering::SeqCst);
            });
            // Keep trying until a read gets through after the resume.
            for _ in 0..500 {
                g.read(|| {
                    r.fetch_add(1, Ordering::SeqCst);
                });
                if r.load(Ordering::SeqCst) > 1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        started_rx.recv().unwrap();
        gate.pause();
        // pause() returned, so the slow read is over and counted.
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(reads.load(Ordering::SeqCst), 1, "no read while paused");
        gate.resume();
        reader.join().unwrap();
        assert!(reads.load(Ordering::SeqCst) > 1, "reads resume");
    }

    #[test]
    fn restart_args_replaces_old_flags() {
        let orig: Vec<OsString> = ["-b", "main", "--select", "old", "--restarted"]
            .map(Into::into)
            .into();
        assert_eq!(
            restart_args(&orig, Some("new")),
            ["-b", "main", "--restarted", "--select", "new"]
                .map(OsString::from)
                .to_vec()
        );
        assert_eq!(
            restart_args(&orig, None),
            ["-b", "main", "--restarted"].map(OsString::from).to_vec()
        );
    }

    fn with_unsaved_notes() -> App {
        use ratatui::crossterm::event::KeyCode;
        let mut app = App::new(&app::fixtures::key());
        app.set_notes(String::new(), None);
        for c in ['2', 'i', 'x'] {
            app.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
        app.on_key(KeyEvent::from(KeyCode::Esc));
        assert_eq!(app.unsaved_notes(), Some("x".into()));
        app
    }

    #[test]
    fn quit_saves_unsaved_notes_first() {
        let mut app = with_unsaved_notes();
        assert!(quit_now(&mut app, Ok(())));
    }

    #[test]
    fn quit_after_failed_save_needs_second_q() {
        let mut app = with_unsaved_notes();
        assert!(!quit_now(&mut app, Err("offline".into())));
        assert!(app.quit_anyway);
        assert_eq!(
            app.message.as_deref(),
            Some("notes not saved: offline — q again quits anyway")
        );
        assert!(quit_now(&mut app, Ok(())));
    }

    #[test]
    fn quit_with_text_held_by_the_lock_needs_a_second_q() {
        use ratatui::crossterm::event::KeyCode;
        use tuido_core::model::{BatchStatus, IdeaBatch};
        let mut app = with_unsaved_notes();
        let batch = IdeaBatch {
            id: "01HXYZABCDEF".into(),
            key: app::fixtures::key(),
            body: "x".into(),
            status: BatchStatus::Brainstorming,
            helper_where: None,
            summary: None,
            started_at: Utc::now(),
            finished_at: None,
            todos: Vec::new(),
        };
        app.set_ideas(Some(batch), Vec::new(), true);
        assert!(app.held_notes());
        assert_eq!(
            app.on_key(KeyEvent::from(KeyCode::Char('q'))),
            Some(Action::Quit)
        );
        assert!(quit_held(&mut app), "first q stays");
        assert_eq!(
            app.message.as_deref(),
            Some("unsaved ideas can't be saved while brainstorming — q again quits anyway")
        );
        assert_eq!(
            app.on_key(KeyEvent::from(KeyCode::Char('q'))),
            Some(Action::Quit)
        );
        assert!(!quit_held(&mut app), "second q goes");
        // Nothing held: a quit is never stopped.
        let mut plain = with_unsaved_notes();
        assert!(!quit_held(&mut plain));
    }

    #[test]
    fn restart_waits_when_notes_save_fails() {
        use ratatui::crossterm::event::KeyCode;
        let mut app = with_unsaved_notes();
        assert_eq!(app.restart_requested(), Some(Action::Restart));
        assert!(!restart_after_save(&mut app, Err("offline".into())));
        assert_eq!(app.message.as_deref(), Some("notes not saved: offline"));
        assert!(app.restart_pending);
        assert!(!app.take_due_restart(), "held until the next key");
        app.on_key(KeyEvent::from(KeyCode::Char('j')));
        assert!(app.take_due_restart());
    }

    #[test]
    fn restart_goes_ahead_when_notes_saved() {
        let mut app = with_unsaved_notes();
        assert!(restart_after_save(&mut app, Ok(())));
        assert!(app.message.is_none());
    }

    #[test]
    fn quit_retries_save_after_more_typing() {
        use ratatui::crossterm::event::KeyCode;
        let mut app = with_unsaved_notes();
        assert!(!quit_now(&mut app, Err("offline".into())));
        for c in ['a', 'y'] {
            app.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
        app.on_key(KeyEvent::from(KeyCode::Esc));
        assert!(!app.quit_anyway, "typing clears it");
        assert_eq!(
            app.on_key(KeyEvent::from(KeyCode::Char('q'))),
            Some(Action::Quit)
        );
        assert_eq!(quit_save(&app), Some("xy".into()), "a save is attempted");
        assert!(!quit_now(&mut app, Err("offline".into())));
        assert!(
            quit_now(&mut app, Err("offline".into())),
            "q again quits anyway"
        );
    }

    #[tokio::test]
    async fn saves_run_one_at_a_time_in_order() {
        use std::sync::Mutex;
        let order = Arc::new(Mutex::new(Vec::new()));
        let (tx, mut rx) = unbounded_channel();
        let (jobs, jobs_rx) = unbounded_channel();
        let o = order.clone();
        tokio::spawn(save_worker(jobs_rx, tx, move |body: String| {
            let o = o.clone();
            async move {
                if body == "a" {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                o.lock().unwrap().push(body.clone());
                Msg::NotesSaved {
                    body,
                    updated_at: None,
                }
            }
        }));
        jobs.send(SaveJob {
            body: "a".into(),
            done: None,
        })
        .unwrap();
        let (done, wait) = tokio::sync::oneshot::channel();
        jobs.send(SaveJob {
            body: "ab".into(),
            done: Some(done),
        })
        .unwrap();
        assert_eq!(wait.await.unwrap(), Ok(()));
        assert_eq!(*order.lock().unwrap(), ["a", "ab"]);
        assert!(matches!(rx.recv().await, Some(Msg::NotesSaved { body, .. }) if body == "a"));
    }

    /// A fake save failing `fails` times, then Ok; counts its calls.
    fn flaky(
        fails: usize,
        calls: &std::cell::Cell<usize>,
    ) -> impl FnMut() -> std::future::Ready<std::result::Result<(), String>> + '_ {
        move || {
            calls.set(calls.get() + 1);
            std::future::ready(if calls.get() <= fails {
                Err("Connection reset by peer".into())
            } else {
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn restart_save_retries_through_the_service_restart() {
        let calls = std::cell::Cell::new(0);
        let r = save_with_retry(flaky(2, &calls), Duration::from_secs(1)).await;
        assert_eq!(r, Ok(()));
        assert_eq!(calls.get(), 3);
        let mut app = with_unsaved_notes();
        assert!(restart_after_save(&mut app, r));
    }

    #[tokio::test]
    async fn restart_save_gives_up_after_the_budget() {
        let calls = std::cell::Cell::new(0);
        let start = Instant::now();
        let r = save_with_retry(flaky(usize::MAX, &calls), Duration::from_millis(350)).await;
        assert_eq!(r, Err("Connection reset by peer".into()));
        assert!(start.elapsed() <= Duration::from_millis(350) + Duration::from_millis(100));
        assert_eq!(calls.get(), 3, "tries at 0, 100 and 300 ms");
        let mut app = with_unsaved_notes();
        assert_eq!(app.restart_requested(), Some(Action::Restart));
        assert!(!restart_after_save(&mut app, r));
        assert!(app.restart_pending);
        assert_eq!(
            app.message.as_deref(),
            Some("notes not saved: Connection reset by peer")
        );
    }
}
