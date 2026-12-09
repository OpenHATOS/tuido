//! Non-interactive subcommands.

use anyhow::{Result, bail};
use tuido_core::client::{ServiceClient, ensure_running};
use tuido_core::config::Config;
use tuido_core::model::{ListKey, Status, Todo};
use tuido_core::paths::{self, Paths};
use tuido_core::protocol::{Request, Response};
use tuido_core::tree::{build_tree, flatten};

use crate::cli::Command;

/// Actor recorded for changes made from the CLI and TUI.
pub const USER: &str = "user";

/// Run a subcommand against `key`'s list.
pub async fn run(command: Command, paths: &Paths, config: &Config, key: ListKey) -> Result<()> {
    if let Command::Init = command {
        return init(paths);
    }
    let mut c = ensure_running(paths, config).await?;
    match command {
        Command::Init => unreachable!("handled above"),
        Command::Ls => print!("{}", render_ls(todos(&mut c, &key).await?)),
        Command::Add { title, parent } => {
            let parent_id = match parent {
                Some(p) => Some(resolve_id(&todos(&mut c, &key).await?, &p)?),
                None => None,
            };
            let req = Request::AddTodo {
                key,
                parent_id,
                title,
                note: None,
                url: None,
                description: None,
                blocks: None,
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

/// `tuido ls` output: one line per todo, two spaces of indent per level.
pub fn render_ls(todos: Vec<Todo>) -> String {
    let roots = build_tree(todos);
    let mut out = String::new();
    for (depth, n) in flatten(&roots, &|_| false) {
        let t = &n.todo;
        out.push_str(&format!(
            "{}{} {}  {}\n",
            "  ".repeat(depth),
            status_glyph(t.status),
            t.title,
            short_id(&t.id)
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use tuido_core::model::{Status, Todo};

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
}
