//! The interactive pane: live view of the list, with light editing.
//!
//! Three moving parts feed one channel: a thread reading the terminal, a sync
//! task that keeps a subscription to the service and refetches on every
//! change, and short-lived tasks that send the user's edits.

pub mod app;
pub mod ui;

use std::time::Duration;

use anyhow::Result;
use ratatui::crossterm::event::{self, Event as TermEvent, KeyEvent, KeyEventKind};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tuido_core::client::{ServiceClient, ensure_running};
use tuido_core::config::Config;
use tuido_core::model::{Activity, ListKey, Todo};
use tuido_core::paths::Paths;
use tuido_core::protocol::{Request, Response};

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
}

pub async fn run(paths: Paths, config: Config, key: ListKey) -> Result<()> {
    let (tx, mut rx) = unbounded_channel();
    spawn_input(tx.clone());
    tokio::spawn(sync(paths.clone(), config.clone(), key.clone(), tx.clone()));

    let mut terminal = ratatui::init();
    let mut app = App::new(&key);
    let result = loop {
        if let Err(e) = terminal.draw(|f| ui::render(f, &app)) {
            break Err(e.into());
        }
        let Some(msg) = rx.recv().await else {
            break Ok(());
        };
        match msg {
            Msg::Key(k) => match app.on_key(k) {
                Some(Action::Quit) => break Ok(()),
                Some(action) => {
                    let (paths, config, key, tx) =
                        (paths.clone(), config.clone(), key.clone(), tx.clone());
                    tokio::spawn(async move {
                        if let Err(e) = perform(&paths, &config, key, action).await {
                            let _ = tx.send(Msg::Error(e.to_string()));
                        }
                    });
                }
                None => {}
            },
            Msg::Redraw => {}
            Msg::Snapshot(todos, activity) => app.set_snapshot(todos, activity),
            Msg::Connection(c) => app.connection = c,
            Msg::Error(e) => app.message = Some(e),
        }
    };
    ratatui::restore();
    result
}

/// Forward terminal key presses and resizes. Ends when the UI is gone.
fn spawn_input(tx: UnboundedSender<Msg>) {
    std::thread::spawn(move || {
        loop {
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

/// Keep the pane current: fetch, subscribe, refetch on each event; on any
/// failure show offline and retry every second.
async fn sync(paths: Paths, config: Config, key: ListKey, tx: UnboundedSender<Msg>) {
    loop {
        let result: tuido_core::Result<()> = async {
            let mut client = ensure_running(&paths, &config).await?;
            let mut events = ServiceClient::connect(&paths)
                .await?
                .subscribe(USER, key.clone())
                .await?;
            send_snapshot(&mut client, &key, &tx).await?;
            let _ = tx.send(Msg::Connection(Connection::Live));
            while let Some(ev) = events.next().await {
                ev?;
                send_snapshot(&mut client, &key, &tx).await?;
            }
            Ok(())
        }
        .await;
        if tx.send(Msg::Connection(Connection::Offline)).is_err() {
            return;
        }
        if let Err(e) = result {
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
    Ok(())
}

async fn perform(
    paths: &Paths,
    config: &Config,
    key: ListKey,
    action: Action,
) -> tuido_core::Result<()> {
    let req = match action {
        Action::Quit => return Ok(()),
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
    };
    ensure_running(paths, config).await?.call(USER, req).await?;
    Ok(())
}
