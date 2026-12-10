//! The interactive pane: live view of the list, with light editing.
//!
//! Three moving parts feed one channel: a thread reading the terminal, a sync
//! task that keeps a subscription to the service and refetches on every
//! change, and short-lived tasks that send the user's edits.

pub mod app;
pub mod notes;
pub mod ui;

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Utc};
use ratatui::crossterm::event::{self, Event as TermEvent, KeyEvent, KeyEventKind};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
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

enum Msg {
    Key(KeyEvent),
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
    /// The list's notes, from `GetNotes`.
    Notes(String),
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
    let paused = Arc::new(AtomicBool::new(false));
    spawn_input(tx.clone(), paused.clone());
    tokio::spawn(sync(
        paths.clone(),
        config.clone(),
        key.clone(),
        tx.clone(),
        restore.restarted,
    ));

    let mut terminal = ratatui::init();
    let mut app = App::new(&key);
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
                    spawn_action(&paths, &config, &key, &tx, action);
                }
                continue;
            }
        };
        let Some(msg) = msg else {
            break Ok(());
        };
        match msg {
            Msg::Key(k) => match app.on_key(k) {
                Some(Action::Quit) => {
                    let save = match app.unsaved_notes() {
                        Some(body) if !app.quit_anyway => {
                            save_notes(&paths, &config, &key, body).await
                        }
                        _ => Ok(()),
                    };
                    if quit_now(&mut app, save) {
                        break Ok(());
                    }
                }
                // The prompt that held a restart back just closed: send its
                // edit first (awaited, so it lands before the exec), then go.
                action if app.take_due_restart() => {
                    if let Some(action) = action {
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
                    let save = save_unsaved(&paths, &config, &key, &app).await;
                    if !restart_after_save(&mut app, save) {
                        continue;
                    }
                    let err = reexec(&exe, &args, &app);
                    terminal = ratatui::init();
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
                    paused.store(true, Ordering::SeqCst);
                    tokio::time::sleep(INPUT_POLL * 2).await;
                    ratatui::restore();
                    let edited =
                        tokio::task::spawn_blocking(move || crate::editor::edit(&current)).await;
                    terminal = ratatui::init();
                    paused.store(false, Ordering::SeqCst);
                    match edited {
                        Ok(Ok(Some(description))) => {
                            // Awaited, not spawned: a restart queued while the
                            // editor was open runs next and must not lose it.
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
                                app.message = Some(e.to_string());
                                app.hold_restart();
                            }
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => app.message = Some(format!("{e:#}")),
                        Err(e) => app.message = Some(e.to_string()),
                    }
                }
                Some(action) => spawn_action(&paths, &config, &key, &tx, action),
                None => {}
            },
            Msg::Redraw => {}
            Msg::Snapshot(todos, activity) => app.set_snapshot(todos, activity),
            Msg::Connection(c) => app.connection = c,
            Msg::Error(e) => app.message = Some(e),
            Msg::SearchResults { seq, hits } => app.set_hits(seq, hits),
            Msg::Other { key, id, todos } => app.show_other(key, id, todos),
            Msg::Notes(body) => {
                if let Some(action) = app.set_notes(body) {
                    spawn_action(&paths, &config, &key, &tx, action);
                }
            }
            Msg::NotesSaved { body, updated_at } => app.notes_saved(body, updated_at),
            Msg::NotesSaveFailed(err) => app.notes_save_failed(err, Instant::now()),
            Msg::Restart => {
                if let Some(Action::Restart) = app.restart_requested() {
                    let save = save_unsaved(&paths, &config, &key, &app).await;
                    if !restart_after_save(&mut app, save) {
                        continue;
                    }
                    let err = reexec(&exe, &args, &app);
                    terminal = ratatui::init();
                    app.message = Some(format!("restart failed: {err}"));
                }
            }
        }
    };
    ratatui::restore();
    result
}

/// Run `action` on a task; its reply (or error) comes back on `tx`.
fn spawn_action(
    paths: &Paths,
    config: &Config,
    key: &ListKey,
    tx: &UnboundedSender<Msg>,
    action: Action,
) {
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

/// Write `body` as this list's notes, awaited.
async fn save_notes(
    paths: &Paths,
    config: &Config,
    key: &ListKey,
    body: String,
) -> std::result::Result<(), String> {
    match perform(paths, config, key.clone(), Action::SaveNotes { body }).await {
        Ok(Some(Msg::NotesSaveFailed(e))) => Err(e),
        Ok(_) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Save the unsaved notes, if any, before a re-exec.
async fn save_unsaved(
    paths: &Paths,
    config: &Config,
    key: &ListKey,
    app: &App,
) -> std::result::Result<(), String> {
    match app.unsaved_notes() {
        Some(body) => save_notes(paths, config, key, body).await,
        None => Ok(()),
    }
}

/// Whether to quit, given the save of unsaved notes (`Ok` when none was
/// needed). A failed save keeps the pane open once; the next quit goes.
fn quit_now(app: &mut App, save: std::result::Result<(), String>) -> bool {
    if app.quit_anyway {
        return true;
    }
    match save {
        Ok(()) => true,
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
    ratatui::restore();
    let exe = match exe {
        Ok(p) => p,
        Err(e) => return std::io::Error::new(e.kind(), e.to_string()),
    };
    // `exec` runs non-ELF files with /bin/sh (execvp's ENOEXEC fallback), so
    // refuse those rather than become a shell.
    if let Err(e) = check_exec_format(exe) {
        return e;
    }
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

/// How often the input thread checks whether it is paused.
const INPUT_POLL: Duration = Duration::from_millis(50);

/// Forward terminal key presses and resizes. Ends when the UI is gone.
/// While `paused` (an editor owns the terminal) it reads nothing.
fn spawn_input(tx: UnboundedSender<Msg>, paused: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        loop {
            if paused.load(Ordering::SeqCst) {
                std::thread::sleep(INPUT_POLL);
                continue;
            }
            match event::poll(INPUT_POLL) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => return,
            }
            let msg = match event::read() {
                Ok(TermEvent::Key(k)) if k.kind == KeyEventKind::Press => Msg::Key(k),
                Ok(TermEvent::Resize(..)) => Msg::Redraw,
                Ok(_) => continue,
                Err(_) => return,
            };
            if tx.send(msg).is_err() {
                return;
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
            send_snapshot(&mut client, &key, &tx).await?;
            let _ = tx.send(Msg::Connection(Connection::Live));
            quiet_until = None;
            while let Some(ev) = events.next().await {
                if let Event::Restarting = ev? {
                    // The connection drops next; if the restart is deferred,
                    // the usual reconnect follows.
                    let _ = tx.send(Msg::Restart);
                    continue;
                }
                send_snapshot(&mut client, &key, &tx).await?;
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
    let Response::Notes { body, .. } = client
        .call(USER, Request::GetNotes { key: key.clone() })
        .await?
    else {
        return Err(tuido_core::Error::Protocol(
            "unexpected reply to GetNotes".into(),
        ));
    };
    let _ = tx.send(Msg::Notes(body));
    Ok(())
}

async fn perform(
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
    ensure_running(paths, config).await?.call(USER, req).await?;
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
        app.set_notes(String::new());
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
}
