//! Non-interactive subcommands.

use std::io::{IsTerminal, Read};

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use tuido_core::client::{ServiceClient, ensure_running};
use tuido_core::config::Config;
use tuido_core::model::{Agent, ListKey, Status, Todo, dependents};
use tuido_core::paths::{self, Paths};
use tuido_core::protocol::{Request, Response, SearchHit};
use tuido_core::tree::{build_tree, flatten};

use crate::cli::{Command, NotesCommand};

/// Actor recorded for changes made from the CLI and TUI.
pub const USER: &str = "user";

/// The clap subcommand name, for the command span.
pub fn command_name(c: &Command) -> &'static str {
    match c {
        Command::Init => "init",
        Command::Add { .. } => "add",
        Command::Block { .. } => "block",
        Command::Unblock { .. } => "unblock",
        Command::Show { .. } => "show",
        Command::Describe { .. } => "describe",
        Command::Search { .. } => "search",
        Command::Ls => "ls",
        Command::Done { .. } => "done",
        Command::Rm { .. } => "rm",
        Command::MoveList { .. } => "move-list",
        Command::Agents { .. } => "agents",
        Command::Unclaim { .. } => "unclaim",
        Command::Notes { .. } => "notes",
    }
}

/// Run a subcommand against `key`'s list.
pub async fn run(command: Command, paths: &Paths, config: &Config, key: ListKey) -> Result<()> {
    if let Command::Init = command {
        return init(paths);
    }
    let mut c = ensure_running(paths, config).await?;
    match command {
        Command::Init => unreachable!("handled above"),
        Command::Ls => print!("{}", render_ls(todos(&mut c, &key).await?)),
        Command::Add {
            title,
            parent,
            blocks,
            url,
            description,
        } => {
            let list = todos(&mut c, &key).await?;
            let parent_id = parent.map(|p| resolve_id(&list, &p)).transpose()?;
            let blocks = blocks.map(|b| resolve_id(&list, &b)).transpose()?;
            let req = Request::AddTodo {
                key,
                parent_id,
                title,
                note: None,
                url,
                description,
                blocks,
            };
            if let Response::Todo { todo } = c.call(USER, req).await? {
                println!("added {}  {}", short_id(&todo.id), todo.title);
            }
        }
        Command::Done { id } => {
            let id = resolve_id(&todos(&mut c, &key).await?, &id)?;
            let req = Request::UpdateTodo {
                key,
                id,
                title: None,
                note: None,
                status: Some(Status::Done),
                url: None,
                description: None,
            };
            if let Response::Todo { todo } = c.call(USER, req).await? {
                println!("done {}  {}", short_id(&todo.id), todo.title);
            }
        }
        Command::Rm { id } => {
            let id = resolve_id(&todos(&mut c, &key).await?, &id)?;
            c.call(
                USER,
                Request::DeleteTodo {
                    key,
                    id: id.clone(),
                },
            )
            .await?;
            println!("deleted {}", short_id(&id));
        }
        cmd @ (Command::Block { .. } | Command::Unblock { .. }) => {
            let block = matches!(cmd, Command::Block { .. });
            let (Command::Block { id, blocker } | Command::Unblock { id, blocker }) = cmd else {
                unreachable!("matched above")
            };
            let list = todos(&mut c, &key).await?;
            let (id, blocker_id) = (resolve_id(&list, &id)?, resolve_id(&list, &blocker)?);
            let title = |i: &str| {
                list.iter()
                    .find(|t| t.id == i)
                    .map_or_else(String::new, |t| t.title.clone())
            };
            let (a, b) = (title(&id), title(&blocker_id));
            let req = if block {
                Request::AddLink {
                    key,
                    id,
                    blocker_id,
                }
            } else {
                Request::RemoveLink {
                    key,
                    id,
                    blocker_id,
                }
            };
            c.call(USER, req).await?;
            let verb = if block {
                "now waits on"
            } else {
                "no longer waits on"
            };
            println!("\"{a}\" {verb} \"{b}\"");
        }
        Command::Show { id } => {
            let list = todos(&mut c, &key).await?;
            let id = resolve_id(&list, &id)?;
            print!("{}", render_show(&list, &id));
        }
        Command::Describe { id, text } => {
            let list = todos(&mut c, &key).await?;
            let id = resolve_id(&list, &id)?;
            let new = match text {
                Some(t) => Some(t),
                None if !std::io::stdin().is_terminal() => {
                    let mut s = String::new();
                    std::io::stdin().read_to_string(&mut s)?;
                    Some(s.strip_suffix('\n').unwrap_or(&s).to_string())
                }
                None => {
                    let current = list
                        .iter()
                        .find(|t| t.id == id)
                        .and_then(|t| t.description.clone())
                        .unwrap_or_default();
                    crate::editor::edit(&current)?
                }
            };
            let Some(description) = new else {
                println!("unchanged");
                return Ok(());
            };
            let req = Request::UpdateTodo {
                key,
                id,
                title: None,
                note: None,
                status: None,
                url: None,
                description: Some(description),
            };
            if let Response::Todo { todo } = c.call(USER, req).await? {
                println!("described {}  {}", short_id(&todo.id), todo.title);
            }
        }
        Command::Search { words, all, done } => {
            let req = Request::Search {
                key: key.clone(),
                query: words.join(" "),
                all_lists: all,
                include_done: done,
                limit: None,
            };
            match c.call(USER, req).await? {
                Response::SearchResults { hits } => print!("{}", render_hits(&hits, &key)),
                other => bail!("unexpected reply: {other:?}"),
            }
        }
        Command::Agents { all } => match c.call(USER, Request::ListAgents { key, all }).await? {
            Response::Agents { agents } => print!("{}", render_agents(&agents, Utc::now())),
            other => bail!("unexpected reply: {other:?}"),
        },
        Command::Unclaim { id } => {
            let list = todos(&mut c, &key).await?;
            let id = resolve_id(&list, &id)?;
            let before = list.iter().find(|t| t.id == id);
            let title = before.map_or_else(String::new, |t| t.title.clone());
            let was_claimed = before.is_some_and(|t| t.claimed_by.is_some());
            c.call(
                USER,
                Request::Unclaim {
                    key,
                    id: id.clone(),
                },
            )
            .await?;
            if was_claimed {
                println!("unclaimed {}  {title}", short_id(&id));
            } else {
                println!("not claimed: {}", short_id(&id));
            }
        }
        Command::Notes { action } => {
            let body = match c.call(USER, Request::GetNotes { key: key.clone() }).await? {
                Response::Notes { body, .. } => body,
                other => bail!("unexpected reply: {other:?}"),
            };
            match action {
                None => {
                    print!("{body}");
                    if !body.is_empty() && !body.ends_with('\n') {
                        println!();
                    }
                }
                Some(NotesCommand::Edit) => {
                    if let Some(new) = crate::editor::edit(&body)? {
                        c.call(USER, Request::SetNotes { key, body: new }).await?;
                        println!("notes saved");
                    }
                }
            }
        }
        Command::MoveList { from, to } => {
            let from = ListKey {
                project: key.project.clone(),
                branch: Some(from),
            };
            let to = ListKey {
                project: key.project,
                branch: Some(to),
            };
            c.call(USER, Request::MoveList { from, to }).await?;
            println!("moved");
        }
    }
    Ok(())
}

fn init(paths: &Paths) -> Result<()> {
    paths::bootstrap(paths)?;
    println!("home:   {}", paths.home.display());
    println!("config: {}", paths.config.display());
    println!("db:     {}", paths.db.display());
    println!("socket: {}", paths.socket.display());
    Ok(())
}

async fn todos(c: &mut ServiceClient, key: &ListKey) -> Result<Vec<Todo>> {
    match c.call(USER, Request::GetList { key: key.clone() }).await? {
        Response::List { todos, .. } => Ok(todos),
        other => bail!("unexpected reply: {other:?}"),
    }
}

/// The last 8 characters of an id: the random tail of a UUIDv7.
pub fn short_id(id: &str) -> &str {
    &id[id.len().saturating_sub(8)..]
}

/// Match `given` against todo ids: exact, then unique suffix, then unique prefix.
pub fn resolve_id(todos: &[Todo], given: &str) -> Result<String> {
    let given = given.trim();
    if given.is_empty() {
        bail!("an id is required");
    }
    if let Some(t) = todos.iter().find(|t| t.id == given) {
        return Ok(t.id.clone());
    }
    let suffix = |id: &str| id.ends_with(given);
    let prefix = |id: &str| id.starts_with(given);
    for matcher in [&suffix as &dyn Fn(&str) -> bool, &prefix] {
        let hits: Vec<_> = todos.iter().filter(|t| matcher(&t.id)).collect();
        match hits.len() {
            0 => continue,
            1 => return Ok(hits[0].id.clone()),
            n => bail!("id {given:?} is ambiguous ({n} todos match)"),
        }
    }
    bail!("no todo matches id {given:?}")
}

pub fn status_glyph(s: Status) -> &'static str {
    match s {
        Status::Pending => "[ ]",
        Status::InProgress => "[~]",
        Status::Done => "[x]",
        Status::Blocked => "[!]",
    }
}

/// `tuido ls` output: one line per todo, two spaces of indent per level,
/// what a blocked todo waits on, and its url.
pub fn render_ls(todos: Vec<Todo>) -> String {
    let titles: std::collections::HashMap<String, String> = todos
        .iter()
        .map(|t| (t.id.clone(), t.title.clone()))
        .collect();
    let roots = build_tree(todos);
    let mut out = String::new();
    for (depth, n) in flatten(&roots, &|_| false) {
        let t = &n.todo;
        out.push_str(&format!(
            "{}{} {}  {}",
            "  ".repeat(depth),
            status_glyph(t.effective_status()),
            t.title,
            short_id(&t.id)
        ));
        if t.effective_status() == Status::Blocked {
            let names: Vec<&str> = t
                .waiting_on
                .iter()
                .map(|b| titles.get(b).map_or(b.as_str(), String::as_str))
                .collect();
            out.push_str(&format!("  waiting on: {}", names.join(", ")));
        }
        if let Some(u) = &t.url {
            out.push_str(&format!("  {u}"));
        }
        if let Some(label) = &t.claimed_by {
            out.push_str(&format!("  ⚑ {label}"));
        }
        out.push('\n');
    }
    out
}

/// `12s ago`, `3m ago`, `2h ago`, `4d ago`.
pub fn ago(then: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let s = (now - then).num_seconds().max(0);
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

/// `tuido agents`: `<label>  <actor>  <state or ->  <branch>  seen 12s ago`.
pub fn render_agents(agents: &[Agent], now: DateTime<Utc>) -> String {
    if agents.is_empty() {
        return "no agents\n".into();
    }
    let mut out = String::new();
    for a in agents {
        out.push_str(&format!(
            "{}  {}  {}  {}  seen {}\n",
            a.label(),
            a.actor,
            a.shown_state().unwrap_or("-"),
            a.key.branch.as_deref().unwrap_or("-"),
            ago(a.last_seen, now)
        ));
    }
    out
}

pub fn status_name(s: Status) -> &'static str {
    match s {
        Status::Pending => "pending",
        Status::InProgress => "in progress",
        Status::Done => "done",
        Status::Blocked => "blocked",
    }
}

/// `tuido show`: every field, what it waits on and blocks, then the
/// description.
pub fn render_show(todos: &[Todo], id: &str) -> String {
    let Some(t) = todos.iter().find(|t| t.id == id) else {
        return format!("no todo {id}\n");
    };
    let line = |o: &Todo| {
        format!(
            "  {} {}  {}\n",
            status_glyph(o.effective_status()),
            o.title,
            short_id(&o.id)
        )
    };
    let mut out = format!(
        "{}\nstatus: {}\nid: {}\n",
        t.title,
        status_name(t.effective_status()),
        t.id
    );
    if let Some(u) = &t.url {
        out.push_str(&format!("url: {u}\n"));
    }
    let waits: Vec<&Todo> = t
        .blocked_by
        .iter()
        .filter_map(|b| todos.iter().find(|o| &o.id == b))
        .collect();
    if !waits.is_empty() {
        out.push_str("waits on:\n");
        waits.into_iter().for_each(|o| out.push_str(&line(o)));
    }
    let blocks = dependents(todos, id);
    if !blocks.is_empty() {
        out.push_str("blocks:\n");
        blocks.into_iter().for_each(|o| out.push_str(&line(o)));
    }
    if let Some(n) = &t.note {
        out.push_str(&format!("note: {n}\n"));
    }
    if let Some(d) = &t.description {
        out.push_str(&format!("\n{d}\n"));
    }
    out
}

/// `tuido search`: one hit per line; hits from other lists name their list.
pub fn render_hits(hits: &[SearchHit], current: &ListKey) -> String {
    if hits.is_empty() {
        return "no matches\n".into();
    }
    let mut out = String::new();
    for h in hits {
        out.push_str(&format!(
            "{} {}  {}  {}",
            status_glyph(h.status),
            h.title,
            short_id(&h.id),
            h.snippet
        ));
        if &h.key != current {
            let label = match &h.key.branch {
                Some(b) => format!("{} @ {b}", h.key.display_name()),
                None => h.key.display_name(),
            };
            out.push_str(&format!("  ({label})"));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_agents_shows_nudged_as_working() {
        let now = Utc::now();
        let a = tuido_core::model::Agent {
            id: "a".into(),
            actor: "claude".into(),
            key: tuido_core::model::ListKey {
                project: "p".into(),
                branch: Some("main".into()),
            },
            pid: 1,
            host_pid: 2,
            hc_terminal: None,
            hc_space: None,
            hc_tab: None,
            hc_where: Some("work/api".into()),
            hc_state: Some("nudged".into()),
            registered_at: now,
            last_seen: now,
            gone_at: None,
            idea_batch: None,
        };
        let s = render_agents(&[a], now);
        assert!(
            s.starts_with("work/api  claude  working  main  seen"),
            "{s}"
        );
    }

    #[test]
    fn command_names() {
        let add = Command::Add {
            title: "t".into(),
            parent: None,
            blocks: None,
            url: None,
            description: None,
        };
        assert_eq!(command_name(&add), "add");
        assert_eq!(command_name(&Command::Ls), "ls");
        let mv = Command::MoveList {
            from: "a".into(),
            to: "b".into(),
        };
        assert_eq!(command_name(&mv), "move-list");
        let search = Command::Search {
            words: vec![],
            all: false,
            done: false,
        };
        assert_eq!(command_name(&search), "search");
    }

    use chrono::Utc;
    use tuido_core::model::{Status, Todo};
    use tuido_core::protocol::SearchHit;

    fn todo(id: &str) -> Todo {
        Todo {
            id: id.into(),
            list_id: "l".into(),
            parent_id: None,
            title: id.into(),
            note: None,
            status: Status::Pending,
            position: 0,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            created_by: "u".into(),
            updated_by: "u".into(),
            url: None,
            description: None,
            blocked_by: Vec::new(),
            waiting_on: Vec::new(),
            claimed_by: None,
        }
    }

    #[test]
    fn short_id_is_last_eight() {
        assert_eq!(short_id("01a25c6f-f369-751b-88d5-3c0b344127f4"), "344127f4");
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn resolve_id_matches_exact_suffix_and_prefix() {
        let todos = vec![todo("0001-aaaa1111"), todo("0001-bbbb2222")];
        assert_eq!(
            resolve_id(&todos, "0001-aaaa1111").unwrap(),
            "0001-aaaa1111"
        );
        assert_eq!(resolve_id(&todos, "2222").unwrap(), "0001-bbbb2222");
        assert_eq!(resolve_id(&todos, "0001-b").unwrap(), "0001-bbbb2222");
        assert!(
            resolve_id(&todos, "0001")
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert!(
            resolve_id(&todos, "zzz")
                .unwrap_err()
                .to_string()
                .contains("no todo")
        );
    }

    #[test]
    fn blank_id_matches_nothing() {
        let todos = vec![todo("0001-aaaa1111")];
        assert!(resolve_id(&todos, "").is_err());
        assert!(resolve_id(&todos, "  ").is_err());
    }

    #[test]
    fn ls_renders_tree() {
        let mut a = todo("id-aaaaaaaa");
        a.title = "parent".into();
        a.status = Status::InProgress;
        let mut b = todo("id-bbbbbbbb");
        b.title = "child".into();
        b.parent_id = Some(a.id.clone());
        b.status = Status::Done;
        let out = render_ls(vec![a, b]);
        assert_eq!(out, "[~] parent  aaaaaaaa\n  [x] child  bbbbbbbb\n");
    }

    fn blocked_pair() -> Vec<Todo> {
        let mut a = todo("id-aaaaaaaa");
        a.title = "OAuth callback".into();
        a.blocked_by = vec!["id-bbbbbbbb".into()];
        a.waiting_on = vec!["id-bbbbbbbb".into()];
        a.url = Some("https://x.test/42".into());
        a.note = Some("stuck".into());
        let mut b = todo("id-bbbbbbbb");
        b.title = "Get secret".into();
        b.description = Some("Ask ops for the client secret.".into());
        vec![a, b]
    }

    #[test]
    fn ls_shows_blocked_with_waiting_on_and_url() {
        let out = render_ls(blocked_pair());
        let line = out.lines().next().unwrap();
        assert!(line.starts_with("[!] OAuth callback"), "{line}");
        assert!(line.contains("waiting on: Get secret"), "{line}");
        assert!(line.ends_with("https://x.test/42"), "{line}");
    }

    #[test]
    fn show_lists_relations_and_description() {
        let todos = blocked_pair();
        let a = render_show(&todos, "id-aaaaaaaa");
        assert!(a.starts_with("OAuth callback\n"), "{a}");
        assert!(a.contains("status: blocked"), "{a}");
        assert!(a.contains("id: id-aaaaaaaa"), "{a}");
        assert!(a.contains("url: https://x.test/42"), "{a}");
        assert!(a.contains("waits on:"), "{a}");
        assert!(a.contains("[ ] Get secret"), "{a}");
        assert!(a.contains("note: stuck"), "{a}");
        let b = render_show(&todos, "id-bbbbbbbb");
        assert!(b.contains("blocks:"), "{b}");
        assert!(b.contains("OAuth callback"), "{b}");
        assert!(b.ends_with("Ask ops for the client secret.\n"), "{b}");
    }

    #[test]
    fn hits_mark_other_lists() {
        let here = ListKey {
            project: "/home/u/src/tuido/.git".into(),
            branch: Some("main".into()),
        };
        let there = ListKey {
            branch: Some("feat".into()),
            ..here.clone()
        };
        let hit = |key: ListKey, id: &str| SearchHit {
            key,
            id: id.into(),
            title: format!("t {id}"),
            status: Status::Pending,
            snippet: "[t] x".into(),
        };
        let out = render_hits(
            &[hit(here.clone(), "id-11111111"), hit(there, "id-22222222")],
            &here,
        );
        let lines: Vec<_> = out.lines().collect();
        assert_eq!(lines[0], "[ ] t id-11111111  11111111  [t] x");
        assert!(lines[1].ends_with("(src/tuido @ feat)"), "{}", lines[1]);
        assert_eq!(render_hits(&[], &here), "no matches\n");
    }
}
