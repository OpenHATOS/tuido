//! SQLite storage. Only `tuido-service` opens the database.

use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use tuido_core::model::{Activity, ListKey, Status, Todo, TodoList, new_id};
use tuido_core::protocol::SearchHit;

use crate::ServiceError;
use crate::agents::{check_claim, check_claim_subtree};

type Result<T> = std::result::Result<T, ServiceError>;

/// Migrations in order; index + 1 is the resulting `PRAGMA user_version`.
pub(crate) const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_links_url_description_search.sql"),
    include_str!("../migrations/0003_notes.sql"),
    include_str!("../migrations/0004_agents_claims.sql"),
    include_str!("../migrations/0005_resources.sql"),
    include_str!("../migrations/0006_idea_batches.sql"),
    include_str!("../migrations/0007_fts_update_only_when_indexed_changes.sql"),
];

const URL_MAX: usize = 2048;
const DESCRIPTION_MAX: usize = 64 * 1024;
/// Largest notes document, in bytes.
pub const NOTES_MAX: usize = 256 * 1024;
/// Who is making a change. `agent` is set for an MCP agent and `None` for the
/// user (CLI/TUI); the claim lock keys off it, never off the actor string.
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    pub actor: &'a str,
    pub agent: Option<&'a str>,
}

/// An actor's repeated notes edits within this window log one activity entry.
const NOTES_LOG_WINDOW: chrono::Duration = chrono::Duration::minutes(5);

const TODO_COLS: &str = "id, list_id, parent_id, title, note, status, position, \
                         created_at, updated_at, created_by, updated_by, url, description";

/// Fields for a new todo. `blocks`: an existing todo that will wait on it.
#[derive(Debug, Default, Clone, Copy)]
pub struct NewTodo<'a> {
    pub parent_id: Option<&'a str>,
    pub title: &'a str,
    pub note: Option<&'a str>,
    pub url: Option<&'a str>,
    pub description: Option<&'a str>,
    pub blocks: Option<&'a str>,
}

/// Fields to change; `None` leaves a field alone, an empty string clears
/// `note`, `url` and `description`.
#[derive(Debug, Default, Clone, Copy)]
pub struct TodoChanges<'a> {
    pub title: Option<&'a str>,
    pub note: Option<&'a str>,
    pub status: Option<Status>,
    pub url: Option<&'a str>,
    pub description: Option<&'a str>,
}

/// A list's notes document. `updated_*` are `None` before the first write.
#[derive(Debug, Clone, PartialEq)]
pub struct Notes {
    pub body: String,
    pub updated_at: Option<DateTime<Utc>>,
    pub updated_by: Option<String>,
}

pub struct Store {
    pub(crate) conn: Connection,
}

impl Store {
    /// Open (creating if needed) and migrate the database at `path`.
    pub fn open(path: &Path) -> Result<Store> {
        let mut conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(version as usize) {
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", (i + 1) as i64)?;
            tx.commit()?;
        }
        Ok(Store { conn })
    }

    pub fn schema_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?)
    }

    /// See [`resolve_todo_id`](fn@resolve_todo_id).
    pub fn resolve_todo_id(&self, key: &ListKey, given: &str) -> Result<String> {
        resolve_todo_id(&self.conn, key, given)
    }

    /// The list for `key` (None before its first write) and all its todos,
    /// ordered by parent then position. Clients build the tree.
    pub fn get_list(&self, key: &ListKey) -> Result<(Option<TodoList>, Vec<Todo>)> {
        let Some(list) = find_list(&self.conn, key)? else {
            return Ok((None, Vec::new()));
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TODO_COLS} FROM todos WHERE list_id = ? ORDER BY parent_id IS NOT NULL, parent_id, position"
        ))?;
        let mut todos = stmt
            .query_map([&list.id], todo_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        hydrate(&self.conn, &mut todos)?;
        Ok((Some(list), todos))
    }

    /// The list's notes. Never creates the list.
    pub fn get_notes(&self, key: &ListKey) -> Result<Notes> {
        let row = self
            .conn
            .query_row(
                "SELECT n.body, n.updated_at, n.updated_by FROM notes n \
                 JOIN lists l ON l.id = n.list_id WHERE l.project = ? AND l.branch IS ?",
                params![key.project, key.branch],
                |r| {
                    Ok(Notes {
                        body: r.get(0)?,
                        updated_at: Some(r.get(1)?),
                        updated_by: Some(r.get(2)?),
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or(Notes {
            body: String::new(),
            updated_at: None,
            updated_by: None,
        }))
    }

    /// Replace the notes, creating the list if needed. Logs `notes updated`
    /// unless `actor` already logged one on this list within five minutes.
    pub fn set_notes(
        &mut self,
        key: &ListKey,
        body: &str,
        actor: &str,
        now: DateTime<Utc>,
    ) -> Result<Notes> {
        if body.len() > NOTES_MAX {
            return Err(ServiceError::Invalid(format!(
                "notes are over {} KiB",
                NOTES_MAX / 1024
            )));
        }
        let tx = self.conn.transaction()?;
        let list = ensure_list(&tx, key)?;
        if let Some(w) = crate::ideas::lock_where(&tx, &list.id)? {
            return Err(ServiceError::Conflict(format!(
                "ideas are being brainstormed in {w}"
            )));
        }
        tx.execute(
            "INSERT INTO notes (list_id, body, updated_at, updated_by) VALUES (?, ?, ?, ?) \
             ON CONFLICT(list_id) DO UPDATE SET body = excluded.body, \
             updated_at = excluded.updated_at, updated_by = excluded.updated_by",
            params![list.id, body, now, actor],
        )?;
        let last: Option<DateTime<Utc>> = tx.query_row(
            "SELECT max(at) FROM activity WHERE list_id = ? AND actor = ? AND action = 'notes'",
            params![list.id, actor],
            |r| r.get(0),
        )?;
        if last.is_none_or(|l| now.signed_duration_since(l) >= NOTES_LOG_WINDOW) {
            log_at(
                &tx,
                &list.id,
                None,
                actor,
                "notes",
                "notes updated".into(),
                now,
            )?;
        }
        tx.commit()?;
        Ok(Notes {
            body: body.to_string(),
            updated_at: Some(now),
            updated_by: Some(actor.to_string()),
        })
    }

    pub fn add_todo(&mut self, key: &ListKey, new: NewTodo<'_>, actor: &str) -> Result<Todo> {
        let NewTodo {
            parent_id,
            title,
            note,
            url,
            description,
            blocks,
        } = new;
        let title = clean_title(title)?;
        let url = url.map(clean_url).transpose()?.flatten();
        let description = description.map(clean_description).transpose()?.flatten();
        let tx = self.conn.transaction()?;
        let list = ensure_list(&tx, key)?;
        if let Some(p) = parent_id {
            get_todo(&tx, &list.id, p)?;
        }
        let position: i64 = tx.query_row(
            "SELECT coalesce(max(position) + 1, 0) FROM todos WHERE list_id = ? AND parent_id IS ?",
            params![list.id, parent_id],
            |r| r.get(0),
        )?;
        let now = Utc::now();
        let todo = Todo {
            id: new_id(),
            list_id: list.id.clone(),
            parent_id: parent_id.map(str::to_string),
            title,
            note: note.filter(|n| !n.is_empty()).map(str::to_string),
            status: Status::Pending,
            position,
            created_at: now,
            updated_at: now,
            created_by: actor.to_string(),
            updated_by: actor.to_string(),
            url,
            description,
            blocked_by: Vec::new(),
            waiting_on: Vec::new(),
            claimed_by: None,
        };
        tx.execute(
            &format!(
                "INSERT INTO todos ({TODO_COLS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
            ),
            params![
                todo.id,
                todo.list_id,
                todo.parent_id,
                todo.title,
                todo.note,
                status_str(todo.status),
                todo.position,
                todo.created_at,
                todo.updated_at,
                todo.created_by,
                todo.updated_by,
                todo.url,
                todo.description
            ],
        )?;
        log(
            &tx,
            &list.id,
            Some(&todo.id),
            actor,
            "add",
            format!("added \"{}\"", todo.title),
        )?;
        if let Some(target) = blocks {
            link(&tx, &list.id, target, &todo.id, actor)?;
        }
        tx.commit()?;
        Ok(todo)
    }

    /// Change any of title, note, status, url and description.
    pub fn update_todo(
        &mut self,
        key: &ListKey,
        id: &str,
        ch: TodoChanges<'_>,
        caller: Caller<'_>,
    ) -> Result<Todo> {
        let actor = caller.actor;
        let TodoChanges {
            title,
            note,
            status,
            url,
            description,
        } = ch;
        if status == Some(Status::Blocked) {
            return Err(ServiceError::Invalid(
                "blocked comes from links: add a blocker todo instead".into(),
            ));
        }
        let list = require_list(&self.conn, key)?;
        let mut todo = get_todo(&self.conn, &list.id, id)?;
        hydrate(&self.conn, std::slice::from_mut(&mut todo))?;
        if matches!(status, Some(Status::InProgress | Status::Done)) && !todo.waiting_on.is_empty()
        {
            let titles = todo
                .waiting_on
                .iter()
                .map(|b| get_todo(&self.conn, &list.id, b).map(|t| format!("\"{}\"", t.title)))
                .collect::<Result<Vec<_>>>()?;
            return Err(ServiceError::Invalid(format!(
                "blocked by: {}; finish or remove those first",
                titles.join(", ")
            )));
        }
        let mut changes = Vec::new();
        if let Some(t) = title {
            todo.title = clean_title(t)?;
            changes.push("title".to_string());
        }
        if let Some(n) = note {
            todo.note = (!n.is_empty()).then(|| n.to_string());
            changes.push("note".to_string());
        }
        if let Some(u) = url {
            todo.url = clean_url(u)?;
            changes.push("url".to_string());
        }
        if let Some(d) = description {
            todo.description = clean_description(d)?;
            changes.push("description".to_string());
        }
        if let Some(s) = status {
            todo.status = s;
            changes.push(format!("status → {}", status_str(s)));
        }
        todo.updated_at = Utc::now();
        todo.updated_by = actor.to_string();
        let tx = self.conn.transaction()?;
        check_claim(&tx, id, caller)?;
        tx.execute(
            "UPDATE todos SET title = ?, note = ?, status = ?, url = ?, description = ?, updated_at = ?, updated_by = ? WHERE id = ?",
            params![todo.title, todo.note, status_str(todo.status), todo.url, todo.description, todo.updated_at, todo.updated_by, todo.id],
        )?;
        match (status, caller.agent) {
            (Some(Status::InProgress), Some(agent)) => {
                // An agent the service doesn't know (never registered, or
                // the db was wiped) or one marked gone: tuido-mcp
                // re-registers on not_found. A gone agent never holds a claim.
                if !crate::agents::agent_live(&tx, agent)? {
                    return Err(ServiceError::NotFound("agent".into()));
                }
                tx.execute(
                    "INSERT INTO claims (todo_id, agent_id, claimed_at) VALUES (?, ?, ?) \
                     ON CONFLICT(todo_id) DO NOTHING",
                    params![id, agent, todo.updated_at],
                )?;
            }
            (Some(Status::Done | Status::Pending), _) | (Some(Status::InProgress), None) => {
                tx.execute("DELETE FROM claims WHERE todo_id = ?", [id])?;
            }
            _ => {}
        }
        let what = if changes.is_empty() {
            "touched".to_string()
        } else {
            changes.join(", ")
        };
        log(
            &tx,
            &list.id,
            Some(id),
            actor,
            "update",
            format!("{what}: \"{}\"", todo.title),
        )?;
        tx.commit()?;
        hydrate(&self.conn, std::slice::from_mut(&mut todo))?;
        Ok(todo)
    }

    /// Move `id` under `parent_id` (None = top level) at `position` (None =
    /// last). Siblings at the source and destination are renumbered 0..n.
    pub fn move_todo(
        &mut self,
        key: &ListKey,
        id: &str,
        parent_id: Option<&str>,
        position: Option<i64>,
        caller: Caller<'_>,
    ) -> Result<Todo> {
        let actor = caller.actor;
        let list = require_list(&self.conn, key)?;
        let mut todo = get_todo(&self.conn, &list.id, id)?;
        if let Some(p) = parent_id {
            get_todo(&self.conn, &list.id, p)?;
            let mut cur = Some(p.to_string());
            while let Some(c) = cur {
                if c == id {
                    return Err(ServiceError::Invalid(
                        "cannot move a todo under itself or its descendant".into(),
                    ));
                }
                cur = get_todo(&self.conn, &list.id, &c)?.parent_id;
            }
        }
        let tx = self.conn.transaction()?;
        check_claim(&tx, id, caller)?;
        let old_parent = todo.parent_id.clone();
        let mut siblings: Vec<String> = sibling_ids(&tx, &list.id, parent_id)?
            .into_iter()
            .filter(|s| s != id)
            .collect();
        let at = position.map_or(siblings.len(), |p| {
            p.clamp(0, siblings.len() as i64) as usize
        });
        siblings.insert(at, id.to_string());
        let now = Utc::now();
        tx.execute(
            "UPDATE todos SET parent_id = ?, updated_at = ?, updated_by = ? WHERE id = ?",
            params![parent_id, now, actor, id],
        )?;
        renumber(&tx, &siblings)?;
        if old_parent.as_deref() != parent_id {
            renumber(&tx, &sibling_ids(&tx, &list.id, old_parent.as_deref())?)?;
        }
        log(
            &tx,
            &list.id,
            Some(id),
            actor,
            "move",
            format!("moved \"{}\"", todo.title),
        )?;
        tx.commit()?;
        todo.parent_id = parent_id.map(str::to_string);
        todo.position = at as i64;
        todo.updated_at = now;
        todo.updated_by = actor.to_string();
        hydrate(&self.conn, std::slice::from_mut(&mut todo))?;
        Ok(todo)
    }

    /// Delete `id` and (by cascade) its descendants.
    pub fn delete_todo(&mut self, key: &ListKey, id: &str, caller: Caller<'_>) -> Result<()> {
        let actor = caller.actor;
        let list = require_list(&self.conn, key)?;
        let todo = get_todo(&self.conn, &list.id, id)?;
        let tx = self.conn.transaction()?;
        check_claim_subtree(&tx, id, caller)?;
        tx.execute("DELETE FROM todos WHERE id = ?", [id])?;
        renumber(&tx, &sibling_ids(&tx, &list.id, todo.parent_id.as_deref())?)?;
        log(
            &tx,
            &list.id,
            Some(id),
            actor,
            "delete",
            format!("deleted \"{}\"", todo.title),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Newest-first activity for `key`, at most `limit` entries.
    pub fn activity(&self, key: &ListKey, limit: u32) -> Result<Vec<Activity>> {
        let Some(list) = find_list(&self.conn, key)? else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare(
            "SELECT id, list_id, todo_id, actor, action, summary, at FROM activity \
             WHERE list_id = ? ORDER BY at DESC, id DESC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![list.id, limit], |r| {
            Ok(Activity {
                id: r.get(0)?,
                list_id: r.get(1)?,
                todo_id: r.get(2)?,
                actor: r.get(3)?,
                action: r.get(4)?,
                summary: r.get(5)?,
                at: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Make `id` wait on `blocker_id`. Returns the blocked todo.
    pub fn add_link(
        &mut self,
        key: &ListKey,
        id: &str,
        blocker_id: &str,
        actor: &str,
    ) -> Result<Todo> {
        let list = require_list(&self.conn, key)?;
        let tx = self.conn.transaction()?;
        link(&tx, &list.id, id, blocker_id, actor)?;
        tx.commit()?;
        let mut todo = get_todo(&self.conn, &list.id, id)?;
        hydrate(&self.conn, std::slice::from_mut(&mut todo))?;
        Ok(todo)
    }

    /// Stop `id` waiting on `blocker_id`. Returns the blocked todo.
    pub fn remove_link(
        &mut self,
        key: &ListKey,
        id: &str,
        blocker_id: &str,
        actor: &str,
    ) -> Result<Todo> {
        let list = require_list(&self.conn, key)?;
        let blocked = get_todo(&self.conn, &list.id, id)?;
        let blocker = get_todo(&self.conn, &list.id, blocker_id)?;
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            "DELETE FROM todo_links WHERE blocked_id = ? AND blocker_id = ?",
            params![id, blocker_id],
        )?;
        if n == 0 {
            return Err(ServiceError::NotFound(format!(
                "\"{}\" does not wait on \"{}\"",
                blocked.title, blocker.title
            )));
        }
        log(
            &tx,
            &list.id,
            Some(id),
            actor,
            "unlinked",
            format!(
                "\"{}\" no longer waits on \"{}\"",
                blocked.title, blocker.title
            ),
        )?;
        tx.commit()?;
        let mut todo = get_todo(&self.conn, &list.id, id)?;
        hydrate(&self.conn, std::slice::from_mut(&mut todo))?;
        Ok(todo)
    }

    /// Full-text search over title, note, description and url, best first.
    /// Scope is `key`'s list unless `all_lists`; done todos only with
    /// `include_done`. Input words are literal prefixes, all required.
    pub fn search(
        &self,
        key: &ListKey,
        query: &str,
        all_lists: bool,
        include_done: bool,
        limit: u32,
    ) -> Result<Vec<SearchHit>> {
        let Some(fts) = fts_query(query) else {
            return Err(ServiceError::Invalid(
                "search needs a word (letters or digits)".into(),
            ));
        };
        let cols = TODO_COLS
            .split(", ")
            .map(|c| format!("t.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let mut sql = format!(
            "SELECT {cols}, l.project, l.branch, snippet(todos_fts, -1, '[', ']', '…', 12) \
             FROM todos_fts JOIN todos t ON t.id = todos_fts.id JOIN lists l ON l.id = t.list_id \
             WHERE todos_fts MATCH ?"
        );
        let mut args: Vec<rusqlite::types::Value> = vec![fts.into()];
        if !all_lists {
            sql.push_str(" AND l.project = ? AND l.branch IS ?");
            args.push(key.project.clone().into());
            args.push(key.branch.clone().into());
        }
        if !include_done {
            sql.push_str(" AND t.status != 'done'");
        }
        sql.push_str(" ORDER BY bm25(todos_fts, 0.0, 10.0, 2.0, 1.0, 1.0) LIMIT ?");
        args.push(i64::from(limit).into());
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |r| {
                let todo = todo_from_row(r)?;
                let key = ListKey {
                    project: r.get(13)?,
                    branch: r.get(14)?,
                };
                Ok((todo, key, r.get::<_, String>(15)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut hits = Vec::with_capacity(rows.len());
        for (mut todo, key, snippet) in rows {
            hydrate(&self.conn, std::slice::from_mut(&mut todo))?;
            hits.push(SearchHit {
                key,
                status: todo.effective_status(),
                id: todo.id,
                title: todo.title,
                snippet,
            });
        }
        Ok(hits)
    }

    /// Re-key a list, e.g. after a branch rename. The target must not exist.
    pub fn move_list(&mut self, from: &ListKey, to: &ListKey, actor: &str) -> Result<()> {
        let list = require_list(&self.conn, from)?;
        if find_list(&self.conn, to)?.is_some() {
            return Err(ServiceError::Invalid(format!(
                "a list already exists for {}",
                describe(to)
            )));
        }
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE lists SET project = ?, branch = ? WHERE id = ?",
            params![to.project, to.branch, list.id],
        )?;
        log(
            &tx,
            &list.id,
            None,
            actor,
            "move_list",
            format!("moved list from {} to {}", describe(from), describe(to)),
        )?;
        tx.commit()?;
        Ok(())
    }
}

pub(crate) fn find_list(conn: &Connection, key: &ListKey) -> Result<Option<TodoList>> {
    Ok(conn
        .query_row(
            "SELECT id, project, branch, created_at FROM lists WHERE project = ? AND branch IS ?",
            params![key.project, key.branch],
            |r| {
                Ok(TodoList {
                    id: r.get(0)?,
                    key: ListKey {
                        project: r.get(1)?,
                        branch: r.get(2)?,
                    },
                    created_at: r.get(3)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn ensure_list(conn: &Connection, key: &ListKey) -> Result<TodoList> {
    if let Some(l) = find_list(conn, key)? {
        return Ok(l);
    }
    let list = TodoList {
        id: new_id(),
        key: key.clone(),
        created_at: Utc::now(),
    };
    conn.execute(
        "INSERT INTO lists (id, project, branch, created_at) VALUES (?, ?, ?, ?)",
        params![list.id, key.project, key.branch, list.created_at],
    )?;
    Ok(list)
}

/// Match `given` against the ids in the list for `key`: exact, else a unique
/// suffix (what `tuido ls` shows) or prefix of at least four characters (see
/// `tuido_core::model::match_id`). No match returns `given` unchanged so the
/// caller's own lookup reports NotFound; several are `Invalid("ambiguous id")`.
pub(crate) fn resolve_todo_id(conn: &Connection, key: &ListKey, given: &str) -> Result<String> {
    let trimmed = given.trim();
    let Some(list) = find_list(conn, key)? else {
        return Ok(given.to_string());
    };
    if trimmed.is_empty() {
        return Ok(given.to_string());
    }
    let exact = conn
        .query_row(
            "SELECT 1 FROM todos WHERE list_id = ? AND id = ?",
            params![list.id, trimmed],
            |_| Ok(()),
        )
        .optional()?;
    if exact.is_some() {
        return Ok(trimmed.to_string());
    }
    let mut stmt = conn.prepare("SELECT id FROM todos WHERE list_id = ?")?;
    let ids = stmt
        .query_map([&list.id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    match tuido_core::model::match_id(ids.iter().map(String::as_str), trimmed) {
        tuido_core::model::IdMatch::Found(id) => Ok(id),
        tuido_core::model::IdMatch::NoMatch => Ok(given.to_string()),
        tuido_core::model::IdMatch::Ambiguous(n) => Err(ServiceError::Invalid(format!(
            "ambiguous id {trimmed:?}: {n} todos match"
        ))),
    }
}

pub(crate) fn require_list(conn: &Connection, key: &ListKey) -> Result<TodoList> {
    find_list(conn, key)?
        .ok_or_else(|| ServiceError::NotFound(format!("no list for {}", describe(key))))
}

pub(crate) fn get_todo(conn: &Connection, list_id: &str, id: &str) -> Result<Todo> {
    conn.query_row(
        &format!("SELECT {TODO_COLS} FROM todos WHERE list_id = ? AND id = ?"),
        params![list_id, id],
        todo_from_row,
    )
    .optional()?
    .ok_or_else(|| ServiceError::NotFound(format!("todo {id}")))
}

pub(crate) fn log(
    conn: &Connection,
    list_id: &str,
    todo_id: Option<&str>,
    actor: &str,
    action: &str,
    summary: String,
) -> Result<()> {
    log_at(conn, list_id, todo_id, actor, action, summary, Utc::now())
}

pub(crate) fn log_at(
    conn: &Connection,
    list_id: &str,
    todo_id: Option<&str>,
    actor: &str,
    action: &str,
    summary: String,
    at: DateTime<Utc>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO activity (id, list_id, todo_id, actor, action, summary, at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![new_id(), list_id, todo_id, actor, action, summary, at],
    )?;
    Ok(())
}

/// Turn user input into an FTS5 query that can't be a syntax error: each
/// word becomes a quoted prefix term, all required. Words without letters
/// or digits are dropped (they'd be empty phrases). `None` if nothing is left.
pub fn fts_query(input: &str) -> Option<String> {
    let terms: Vec<String> = input
        .split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .map(|w| format!("\"{}\"*", w.replace('"', "\"\"")))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" AND "))
}

/// Fill `blocked_by` (link order) and `waiting_on` (blockers not done).
pub(crate) fn hydrate(conn: &Connection, todos: &mut [Todo]) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT l.blocker_id, t.status FROM todo_links l JOIN todos t ON t.id = l.blocker_id \
         WHERE l.blocked_id = ? ORDER BY l.created_at, l.blocker_id",
    )?;
    for todo in todos.iter_mut() {
        let rows = stmt
            .query_map([&todo.id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        todo.waiting_on = rows
            .iter()
            .filter(|(_, st)| st != "done")
            .map(|(id, _)| id.clone())
            .collect();
        todo.blocked_by = rows.into_iter().map(|(id, _)| id).collect();
    }
    // One join for every claim; claims are few, so no per-todo query.
    let mut stmt = conn.prepare(&format!(
        "SELECT {}, c.todo_id FROM claims c JOIN agents a ON a.id = c.agent_id",
        crate::agents::AGENT_COLS
    ))?;
    let claims: std::collections::HashMap<String, String> = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(15)?,
                crate::agents::agent_from_row(r)?.label(),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for todo in todos.iter_mut() {
        todo.claimed_by = claims.get(&todo.id).cloned();
    }
    Ok(())
}

/// Make `id` wait on `blocker_id` inside the caller's transaction.
/// `Ok(false)` when the link already existed.
fn link(conn: &Connection, list_id: &str, id: &str, blocker_id: &str, actor: &str) -> Result<bool> {
    let blocked = get_todo(conn, list_id, id)?;
    let blocker = get_todo(conn, list_id, blocker_id)?;
    if id == blocker_id {
        return Err(ServiceError::Invalid("a todo cannot wait on itself".into()));
    }
    if blocked.status == Status::Done {
        return Err(ServiceError::Invalid(format!(
            "\"{}\" is done and can't wait on anything; set it back to pending first",
            blocked.title
        )));
    }
    // A loop exists if the blocker already (transitively) waits on `id`.
    let mut next = conn.prepare("SELECT blocker_id FROM todo_links WHERE blocked_id = ?")?;
    let mut stack = vec![blocker_id.to_string()];
    let mut seen = std::collections::HashSet::new();
    while let Some(cur) = stack.pop() {
        if cur == id {
            return Err(ServiceError::Invalid(format!(
                "\"{}\" waiting on \"{}\" would create a loop",
                blocked.title, blocker.title
            )));
        }
        if seen.insert(cur.clone()) {
            let ups = next
                .query_map([&cur], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            stack.extend(ups);
        }
    }
    let n = conn.execute(
        "INSERT OR IGNORE INTO todo_links (blocked_id, blocker_id, created_at, created_by) VALUES (?, ?, ?, ?)",
        params![id, blocker_id, Utc::now(), actor],
    )?;
    if n == 0 {
        return Ok(false);
    }
    log(
        conn,
        list_id,
        Some(id),
        actor,
        "linked",
        format!("\"{}\" now waits on \"{}\"", blocked.title, blocker.title),
    )?;
    Ok(true)
}

fn sibling_ids(conn: &Connection, list_id: &str, parent_id: Option<&str>) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM todos WHERE list_id = ? AND parent_id IS ? ORDER BY position, created_at",
    )?;
    let ids = stmt
        .query_map(params![list_id, parent_id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(ids)
}

fn renumber(conn: &Connection, ids: &[String]) -> Result<()> {
    let mut stmt = conn.prepare("UPDATE todos SET position = ? WHERE id = ?")?;
    for (i, id) in ids.iter().enumerate() {
        stmt.execute(params![i as i64, id])?;
    }
    Ok(())
}

fn todo_from_row(r: &Row<'_>) -> rusqlite::Result<Todo> {
    let status: String = r.get(5)?;
    Ok(Todo {
        id: r.get(0)?,
        list_id: r.get(1)?,
        parent_id: r.get(2)?,
        title: r.get(3)?,
        note: r.get(4)?,
        status: parse_status(&status).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                5,
                rusqlite::types::Type::Text,
                format!("bad status {status}").into(),
            )
        })?,
        position: r.get(6)?,
        created_at: r.get::<_, DateTime<Utc>>(7)?,
        updated_at: r.get(8)?,
        created_by: r.get(9)?,
        updated_by: r.get(10)?,
        url: r.get(11)?,
        description: r.get(12)?,
        blocked_by: Vec::new(),
        waiting_on: Vec::new(),
        claimed_by: None,
    })
}

fn status_str(s: Status) -> &'static str {
    match s {
        Status::Pending => "pending",
        Status::InProgress => "in_progress",
        Status::Done => "done",
        Status::Blocked => "blocked",
    }
}

fn parse_status(s: &str) -> Option<Status> {
    Some(match s {
        "pending" => Status::Pending,
        "in_progress" => Status::InProgress,
        "done" => Status::Done,
        "blocked" => Status::Blocked,
        _ => return None,
    })
}

fn clean_title(t: &str) -> Result<String> {
    let t = t.trim();
    if t.is_empty() {
        return Err(ServiceError::Invalid("title must not be empty".into()));
    }
    Ok(t.to_string())
}

/// `Ok(None)` for an empty string (clears); http(s), no whitespace, bounded.
fn clean_url(u: &str) -> Result<Option<String>> {
    let u = u.trim();
    if u.is_empty() {
        return Ok(None);
    }
    if !(u.starts_with("http://") || u.starts_with("https://"))
        || u.chars().any(char::is_whitespace)
        || u.len() > URL_MAX
    {
        return Err(ServiceError::Invalid(format!(
            "url must start with http:// or https://, contain no spaces, and be at most {URL_MAX} characters"
        )));
    }
    Ok(Some(u.to_string()))
}

/// `Ok(None)` for an empty string (clears); at most 64 KiB.
fn clean_description(d: &str) -> Result<Option<String>> {
    if d.trim().is_empty() {
        return Ok(None);
    }
    if d.len() > DESCRIPTION_MAX {
        return Err(ServiceError::Invalid(format!(
            "description is {} bytes; the limit is {DESCRIPTION_MAX}",
            d.len()
        )));
    }
    Ok(Some(d.to_string()))
}

fn describe(key: &ListKey) -> String {
    match &key.branch {
        Some(b) => format!("{} @ {b}", key.project),
        None => key.project.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuido_core::model::Status;

    fn key(b: &str) -> ListKey {
        ListKey {
            project: "/r/.git".into(),
            branch: Some(b.into()),
        }
    }

    fn store() -> (tempfile::TempDir, Store) {
        let t = tempfile::tempdir().unwrap();
        let s = Store::open(&t.path().join("tuido.db")).unwrap();
        (t, s)
    }

    #[test]
    fn open_creates_schema() {
        let (_t, s) = store();
        assert_eq!(s.schema_version().unwrap(), 7);
        for table in ["lists", "todos", "activity"] {
            let n: i64 = s
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "{table}");
        }
        let fk: i64 = s
            .conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
    }

    #[test]
    fn open_is_idempotent() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("tuido.db");
        drop(Store::open(&p).unwrap());
        assert_eq!(Store::open(&p).unwrap().schema_version().unwrap(), 7);
    }

    #[test]
    fn empty_list_before_first_write() {
        let (_t, s) = store();
        let (list, todos) = s.get_list(&key("main")).unwrap();
        assert!(list.is_none());
        assert!(todos.is_empty());
    }

    #[test]
    fn add_creates_list_and_orders_siblings() {
        let (_t, mut s) = store();
        let a = s
            .add_todo(
                &key("main"),
                NewTodo {
                    parent_id: None,
                    title: "a",
                    note: None,
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        let b = s
            .add_todo(
                &key("main"),
                NewTodo {
                    parent_id: None,
                    title: "b",
                    note: Some("n"),
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        assert_eq!((a.position, b.position), (0, 1));
        assert_eq!(b.note.as_deref(), Some("n"));
        assert_eq!(a.status, Status::Pending);
        assert_eq!(a.created_by, "u");
        let (list, todos) = s.get_list(&key("main")).unwrap();
        assert_eq!(list.unwrap().key, key("main"));
        assert_eq!(
            todos.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn lists_are_separate_per_branch_and_pathkey() {
        let (_t, mut s) = store();
        s.add_todo(
            &key("main"),
            NewTodo {
                parent_id: None,
                title: "a",
                note: None,
                ..NewTodo::default()
            },
            "u",
        )
        .unwrap();
        let pk = ListKey {
            project: "path:/tmp/x".into(),
            branch: None,
        };
        s.add_todo(
            &pk,
            NewTodo {
                parent_id: None,
                title: "p1",
                note: None,
                ..NewTodo::default()
            },
            "u",
        )
        .unwrap();
        s.add_todo(
            &pk,
            NewTodo {
                parent_id: None,
                title: "p2",
                note: None,
                ..NewTodo::default()
            },
            "u",
        )
        .unwrap();
        assert_eq!(s.get_list(&key("other")).unwrap().1.len(), 0);
        assert_eq!(
            s.get_list(&pk).unwrap().1.len(),
            2,
            "NULL-branch list must be found again"
        );
    }

    #[test]
    fn nested_add_requires_parent_in_same_list() {
        let (_t, mut s) = store();
        let p = s
            .add_todo(
                &key("main"),
                NewTodo {
                    parent_id: None,
                    title: "p",
                    note: None,
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        let c = s
            .add_todo(
                &key("main"),
                NewTodo {
                    parent_id: Some(&p.id),
                    title: "c",
                    note: None,
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        assert_eq!(c.parent_id.as_deref(), Some(p.id.as_str()));
        assert_eq!(c.position, 0);
        assert!(matches!(
            s.add_todo(
                &key("other"),
                NewTodo {
                    parent_id: Some(&p.id),
                    title: "x",
                    note: None,
                    ..NewTodo::default()
                },
                "u"
            ),
            Err(ServiceError::NotFound(_))
        ));
    }

    #[test]
    fn blank_title_is_invalid() {
        let (_t, mut s) = store();
        assert!(matches!(
            s.add_todo(
                &key("main"),
                NewTodo {
                    parent_id: None,
                    title: "  ",
                    note: None,
                    ..NewTodo::default()
                },
                "u"
            ),
            Err(ServiceError::Invalid(_))
        ));
    }

    #[test]
    fn update_changes_fields_and_attribution() {
        let (_t, mut s) = store();
        let a = s
            .add_todo(
                &key("main"),
                NewTodo {
                    parent_id: None,
                    title: "a",
                    note: Some("n"),
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        let u = s
            .update_todo(
                &key("main"),
                &a.id,
                TodoChanges {
                    title: Some("a2"),
                    note: Some(""),
                    status: Some(Status::Done),
                    ..Default::default()
                },
                Caller {
                    actor: "agent:1",
                    agent: None,
                },
            )
            .unwrap();
        assert_eq!(u.title, "a2");
        assert_eq!(u.note, None, "empty note clears it");
        assert_eq!(u.status, Status::Done);
        assert_eq!(u.updated_by, "agent:1");
        assert_eq!(u.created_by, "u");
        assert!(matches!(
            s.update_todo(
                &key("main"),
                "nope",
                TodoChanges {
                    ..Default::default()
                },
                Caller {
                    actor: "u",
                    agent: None
                }
            ),
            Err(ServiceError::NotFound(_))
        ));
    }

    #[test]
    fn move_reparents_and_renumbers() {
        let (_t, mut s) = store();
        let k = key("main");
        let a = s
            .add_todo(
                &k,
                NewTodo {
                    parent_id: None,
                    title: "a",
                    note: None,
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        let b = s
            .add_todo(
                &k,
                NewTodo {
                    parent_id: None,
                    title: "b",
                    note: None,
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        let c = s
            .add_todo(
                &k,
                NewTodo {
                    parent_id: None,
                    title: "c",
                    note: None,
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        // c to the front of the top level
        let m = s
            .move_todo(
                &k,
                &c.id,
                None,
                Some(0),
                Caller {
                    actor: "u",
                    agent: None,
                },
            )
            .unwrap();
        assert_eq!(m.position, 0);
        let titles = |s: &Store| {
            let mut v: Vec<_> = s
                .get_list(&k)
                .unwrap()
                .1
                .into_iter()
                .filter(|t| t.parent_id.is_none())
                .collect();
            v.sort_by_key(|t| t.position);
            v.into_iter()
                .map(|t| (t.title, t.position))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            titles(&s),
            [("c".into(), 0), ("a".into(), 1), ("b".into(), 2)]
        );
        // b under a, at the end
        let m = s
            .move_todo(
                &k,
                &b.id,
                Some(&a.id),
                None,
                Caller {
                    actor: "u",
                    agent: None,
                },
            )
            .unwrap();
        assert_eq!(m.parent_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(titles(&s), [("c".into(), 0), ("a".into(), 1)]);
    }

    #[test]
    fn move_rejects_cycles() {
        let (_t, mut s) = store();
        let k = key("main");
        let a = s
            .add_todo(
                &k,
                NewTodo {
                    parent_id: None,
                    title: "a",
                    note: None,
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        let b = s
            .add_todo(
                &k,
                NewTodo {
                    parent_id: Some(&a.id),
                    title: "b",
                    note: None,
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        assert!(matches!(
            s.move_todo(
                &k,
                &a.id,
                Some(&a.id),
                None,
                Caller {
                    actor: "u",
                    agent: None
                }
            ),
            Err(ServiceError::Invalid(_))
        ));
        assert!(matches!(
            s.move_todo(
                &k,
                &a.id,
                Some(&b.id),
                None,
                Caller {
                    actor: "u",
                    agent: None
                }
            ),
            Err(ServiceError::Invalid(_))
        ));
    }

    #[test]
    fn delete_cascades_to_children() {
        let (_t, mut s) = store();
        let k = key("main");
        let a = s
            .add_todo(
                &k,
                NewTodo {
                    parent_id: None,
                    title: "a",
                    note: None,
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        s.add_todo(
            &k,
            NewTodo {
                parent_id: Some(&a.id),
                title: "b",
                note: None,
                ..NewTodo::default()
            },
            "u",
        )
        .unwrap();
        s.add_todo(
            &k,
            NewTodo {
                parent_id: None,
                title: "c",
                note: None,
                ..NewTodo::default()
            },
            "u",
        )
        .unwrap();
        s.delete_todo(
            &k,
            &a.id,
            Caller {
                actor: "u",
                agent: None,
            },
        )
        .unwrap();
        let left: Vec<_> = s
            .get_list(&k)
            .unwrap()
            .1
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert_eq!(left, ["c"]);
        assert!(matches!(
            s.delete_todo(
                &k,
                &a.id,
                Caller {
                    actor: "u",
                    agent: None
                }
            ),
            Err(ServiceError::NotFound(_))
        ));
    }

    #[test]
    fn activity_is_recorded_newest_first() {
        let (_t, mut s) = store();
        let k = key("main");
        let a = s
            .add_todo(
                &k,
                NewTodo {
                    parent_id: None,
                    title: "write docs",
                    note: None,
                    ..NewTodo::default()
                },
                "agent:1",
            )
            .unwrap();
        s.update_todo(
            &k,
            &a.id,
            TodoChanges {
                status: Some(Status::Done),
                ..Default::default()
            },
            Caller {
                actor: "agent:2",
                agent: None,
            },
        )
        .unwrap();
        let log = s.activity(&k, 10).unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].actor, "agent:2");
        assert_eq!(log[0].action, "update");
        assert!(log[0].summary.contains("write docs"), "{}", log[0].summary);
        assert_eq!(log[1].action, "add");
        assert_eq!(s.activity(&k, 1).unwrap().len(), 1);
        assert!(s.activity(&key("none"), 10).unwrap().is_empty());
    }

    #[test]
    fn move_list_rekeys() {
        let (_t, mut s) = store();
        s.add_todo(
            &key("old"),
            NewTodo {
                parent_id: None,
                title: "a",
                note: None,
                ..NewTodo::default()
            },
            "u",
        )
        .unwrap();
        s.add_todo(
            &key("taken"),
            NewTodo {
                parent_id: None,
                title: "t",
                note: None,
                ..NewTodo::default()
            },
            "u",
        )
        .unwrap();
        s.move_list(&key("old"), &key("new"), "u").unwrap();
        assert_eq!(s.get_list(&key("new")).unwrap().1.len(), 1);
        assert!(s.get_list(&key("old")).unwrap().0.is_none());
        assert!(matches!(
            s.move_list(&key("new"), &key("taken"), "u"),
            Err(ServiceError::Invalid(_))
        ));
        assert!(matches!(
            s.move_list(&key("ghost"), &key("x"), "u"),
            Err(ServiceError::NotFound(_))
        ));
    }

    fn add_with(s: &mut Store, new: NewTodo<'_>) -> Result<Todo> {
        s.add_todo(&key("main"), new, "u")
    }

    #[test]
    fn migrates_v1_blocked_and_indexes_existing() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("tuido.db");
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch(MIGRATIONS[0]).unwrap();
            c.pragma_update(None, "user_version", 1).unwrap();
            c.execute(
                "INSERT INTO lists (id, project, branch, created_at) VALUES ('l', '/r/.git', 'main', '2026-12-09T00:00:00Z')",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO todos (id, list_id, parent_id, title, note, status, position, created_at, updated_at, created_by, updated_by) \
                 VALUES ('a', 'l', NULL, 'OAuth callback', 'need secret', 'blocked', 0, '2026-12-09T00:00:00Z', '2026-12-09T00:00:00Z', 'u', 'u')",
                [],
            )
            .unwrap();
        }
        let s = Store::open(&p).unwrap();
        assert_eq!(s.schema_version().unwrap(), 7);
        let (_, todos) = s.get_list(&key("main")).unwrap();
        assert_eq!(todos[0].status, Status::Pending);
        assert_eq!(todos[0].note.as_deref(), Some("need secret"));
        let n: i64 = s
            .conn
            .query_row(
                "SELECT count(*) FROM todos_fts WHERE todos_fts MATCH 'oauth'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    /// The FTS row's rowid, which changes if the trigger delete+reinserts it.
    fn fts_rowid(s: &Store, id: &str) -> i64 {
        s.conn
            .query_row("SELECT rowid FROM todos_fts WHERE id = ?", [id], |r| {
                r.get(0)
            })
            .unwrap()
    }

    #[test]
    fn fts_is_untouched_unless_an_indexed_column_changes() {
        let (_t, mut s) = store();
        let a = add_with(
            &mut s,
            NewTodo {
                title: "OAuth callback",
                ..NewTodo::default()
            },
        )
        .unwrap();
        let other = add_with(
            &mut s,
            NewTodo {
                title: "other",
                ..NewTodo::default()
            },
        )
        .unwrap();
        let (a_row, other_row) = (fts_rowid(&s, &a.id), fts_rowid(&s, &other.id));
        let caller = Caller {
            actor: "u",
            agent: None,
        };
        // A status change rewrites every column in the UPDATE but changes
        // none of the indexed ones.
        s.update_todo(
            &key("main"),
            &a.id,
            TodoChanges {
                status: Some(Status::Done),
                ..Default::default()
            },
            caller,
        )
        .unwrap();
        assert_eq!(fts_rowid(&s, &a.id), a_row, "status change left the index");
        assert_eq!(fts_rowid(&s, &other.id), other_row);
        // A real change to an indexed column still reindexes that row only.
        s.update_todo(
            &key("main"),
            &a.id,
            TodoChanges {
                title: Some("Token refresh"),
                ..Default::default()
            },
            caller,
        )
        .unwrap();
        assert_eq!(fts_rowid(&s, &other.id), other_row);
        let hits = |q: &str, s: &Store| s.search(&key("main"), q, false, true, 10).unwrap();
        assert_eq!(hits("refresh", &s).len(), 1);
        assert!(hits("oauth", &s).is_empty());
        assert_eq!(hits("other", &s).len(), 1);
    }

    #[test]
    fn note_and_description_edits_reindex_and_list_moves_keep_search_working() {
        let (_t, mut s) = store();
        let a = add_with(
            &mut s,
            NewTodo {
                title: "plain",
                ..NewTodo::default()
            },
        )
        .unwrap();
        let caller = Caller {
            actor: "u",
            agent: None,
        };
        let hits = |q: &str, s: &Store, k: &str| s.search(&key(k), q, false, true, 10).unwrap();
        s.update_todo(
            &key("main"),
            &a.id,
            TodoChanges {
                note: Some("zebra stripes"),
                description: Some("giraffe necks"),
                ..Default::default()
            },
            caller,
        )
        .unwrap();
        assert_eq!(hits("zebra", &s, "main").len(), 1);
        assert_eq!(hits("giraffe", &s, "main").len(), 1);
        s.update_todo(
            &key("main"),
            &a.id,
            TodoChanges {
                note: Some("lion"),
                description: Some("tiger"),
                ..Default::default()
            },
            caller,
        )
        .unwrap();
        assert!(hits("zebra", &s, "main").is_empty());
        assert!(hits("giraffe", &s, "main").is_empty());
        assert_eq!(hits("lion", &s, "main").len(), 1);
        assert_eq!(hits("tiger", &s, "main").len(), 1);
        s.move_list(&key("main"), &key("renamed"), "u").unwrap();
        assert!(hits("lion", &s, "main").is_empty());
        assert_eq!(hits("lion", &s, "renamed").len(), 1);
        assert_eq!(hits("plain", &s, "renamed").len(), 1);
    }

    #[test]
    fn url_and_description_round_trip_and_clear() {
        let (_t, mut s) = store();
        let url = "https://github.com/o/r/issues/1";
        let t = add_with(
            &mut s,
            NewTodo {
                title: "x",
                url: Some(url),
                description: Some("long text"),
                ..NewTodo::default()
            },
        )
        .unwrap();
        assert_eq!(t.url.as_deref(), Some(url));
        assert_eq!(t.description.as_deref(), Some("long text"));
        let listed = s.get_list(&key("main")).unwrap().1;
        assert_eq!(listed[0].url.as_deref(), Some(url));
        assert_eq!(listed[0].description.as_deref(), Some("long text"));
        let t = s
            .update_todo(
                &key("main"),
                &t.id,
                TodoChanges {
                    url: Some(""),
                    description: Some(""),
                    ..Default::default()
                },
                Caller {
                    actor: "a",
                    agent: None,
                },
            )
            .unwrap();
        assert!(t.url.is_none() && t.description.is_none());
        let listed = s.get_list(&key("main")).unwrap().1;
        assert!(listed[0].url.is_none() && listed[0].description.is_none());
    }

    #[test]
    fn bad_url_and_oversized_description_are_invalid() {
        let (_t, mut s) = store();
        let long = format!("https://{}", "a".repeat(2048));
        for bad in ["ftp://x", "github.com/x", "https://a b", long.as_str()] {
            let r = add_with(
                &mut s,
                NewTodo {
                    title: "x",
                    url: Some(bad),
                    ..NewTodo::default()
                },
            );
            assert!(matches!(r, Err(ServiceError::Invalid(_))), "{bad}");
        }
        let desc = |d: &str, s: &mut Store| {
            add_with(
                s,
                NewTodo {
                    title: "x",
                    description: Some(d),
                    ..NewTodo::default()
                },
            )
        };
        assert!(matches!(
            desc(&"a".repeat(65537), &mut s),
            Err(ServiceError::Invalid(_))
        ));
        assert!(desc(&"a".repeat(65536), &mut s).is_ok());
    }

    #[test]
    fn setting_blocked_is_refused() {
        let (_t, mut s) = store();
        let t = add_with(
            &mut s,
            NewTodo {
                title: "x",
                ..NewTodo::default()
            },
        )
        .unwrap();
        let e = s.update_todo(
            &key("main"),
            &t.id,
            TodoChanges {
                status: Some(Status::Blocked),
                ..Default::default()
            },
            Caller {
                actor: "a",
                agent: None,
            },
        );
        assert!(matches!(e, Err(ServiceError::Invalid(m)) if m.contains("blocker")));
    }

    #[test]
    fn description_change_logs_without_text() {
        let (_t, mut s) = store();
        let t = add_with(
            &mut s,
            NewTodo {
                title: "x",
                ..NewTodo::default()
            },
        )
        .unwrap();
        s.update_todo(
            &key("main"),
            &t.id,
            TodoChanges {
                description: Some("secret plan"),
                ..Default::default()
            },
            Caller {
                actor: "a",
                agent: None,
            },
        )
        .unwrap();
        let latest = &s.activity(&key("main"), 1).unwrap()[0];
        assert!(latest.summary.contains("description"), "{}", latest.summary);
        assert!(
            !latest.summary.contains("secret plan"),
            "{}",
            latest.summary
        );
    }

    fn mk(s: &mut Store, title: &str) -> Todo {
        add_with(
            s,
            NewTodo {
                title,
                ..NewTodo::default()
            },
        )
        .unwrap()
    }

    fn set_status(s: &mut Store, id: &str, st: Status) -> Result<Todo> {
        s.update_todo(
            &key("main"),
            id,
            TodoChanges {
                status: Some(st),
                ..Default::default()
            },
            Caller {
                actor: "u",
                agent: None,
            },
        )
    }

    fn find(s: &Store, id: &str) -> Todo {
        s.get_list(&key("main"))
            .unwrap()
            .1
            .into_iter()
            .find(|t| t.id == id)
            .unwrap()
    }

    fn count_todos(s: &Store) -> usize {
        s.get_list(&key("main")).unwrap().1.len()
    }

    #[test]
    fn link_blocks_until_blocker_done() {
        let (_t, mut s) = store();
        let (a, b) = (mk(&mut s, "A"), mk(&mut s, "B"));
        let a2 = s.add_link(&key("main"), &a.id, &b.id, "x").unwrap();
        assert_eq!(a2.blocked_by, std::slice::from_ref(&b.id));
        assert_eq!(a2.waiting_on, std::slice::from_ref(&b.id));
        assert_eq!(a2.effective_status(), Status::Blocked);
        set_status(&mut s, &b.id, Status::Done).unwrap();
        let a3 = find(&s, &a.id);
        assert_eq!(a3.blocked_by, std::slice::from_ref(&b.id));
        assert!(a3.waiting_on.is_empty());
        assert_eq!(a3.effective_status(), Status::Pending);
    }

    #[test]
    fn starting_or_finishing_blocked_todo_is_refused() {
        let (_t, mut s) = store();
        let (a, b) = (mk(&mut s, "A"), mk(&mut s, "Get secret"));
        s.add_link(&key("main"), &a.id, &b.id, "x").unwrap();
        for st in [Status::InProgress, Status::Done] {
            let r = set_status(&mut s, &a.id, st);
            assert!(
                matches!(&r, Err(ServiceError::Invalid(m))
                    if m == "blocked by: \"Get secret\"; finish or remove those first"),
                "{r:?}"
            );
        }
        assert!(set_status(&mut s, &a.id, Status::Pending).is_ok());
    }

    #[test]
    fn in_progress_todo_gaining_blocker_resumes_after() {
        let (_t, mut s) = store();
        let (a, b) = (mk(&mut s, "A"), mk(&mut s, "B"));
        set_status(&mut s, &a.id, Status::InProgress).unwrap();
        let a2 = s.add_link(&key("main"), &a.id, &b.id, "x").unwrap();
        assert_eq!(a2.status, Status::InProgress);
        assert_eq!(a2.effective_status(), Status::Blocked);
        set_status(&mut s, &b.id, Status::Done).unwrap();
        assert_eq!(find(&s, &a.id).effective_status(), Status::InProgress);
    }

    #[test]
    fn reopening_blocker_blocks_again() {
        let (_t, mut s) = store();
        let (a, b) = (mk(&mut s, "A"), mk(&mut s, "B"));
        s.add_link(&key("main"), &a.id, &b.id, "x").unwrap();
        set_status(&mut s, &b.id, Status::Done).unwrap();
        set_status(&mut s, &b.id, Status::Pending).unwrap();
        assert_eq!(find(&s, &a.id).effective_status(), Status::Blocked);
        assert!(set_status(&mut s, &a.id, Status::InProgress).is_err());
    }

    #[test]
    fn link_rules() {
        let (_t, mut s) = store();
        let k = key("main");
        let (a, b, c) = (mk(&mut s, "A"), mk(&mut s, "B"), mk(&mut s, "C"));
        assert!(matches!(
            s.add_link(&k, &a.id, &a.id, "x"),
            Err(ServiceError::Invalid(_))
        ));
        s.add_link(&k, &a.id, &b.id, "x").unwrap();
        assert!(matches!(
            s.add_link(&k, &b.id, &a.id, "x"),
            Err(ServiceError::Invalid(m)) if m.contains("loop")
        ));
        s.add_link(&k, &b.id, &c.id, "x").unwrap();
        assert!(matches!(
            s.add_link(&k, &c.id, &a.id, "x"),
            Err(ServiceError::Invalid(m)) if m.contains("loop")
        ));
        // duplicate is a no-op
        let before = s.activity(&k, 100).unwrap().len();
        let a2 = s.add_link(&k, &a.id, &b.id, "x").unwrap();
        assert_eq!(a2.blocked_by.len(), 1);
        assert_eq!(s.activity(&k, 100).unwrap().len(), before);
        // done todo can't gain a blocker
        let d = mk(&mut s, "D");
        set_status(&mut s, &d.id, Status::Done).unwrap();
        assert!(matches!(
            s.add_link(&k, &d.id, &c.id, "x"),
            Err(ServiceError::Invalid(m))
                if m == "\"D\" is done and can't wait on anything; set it back to pending first"
        ));
        // blocker in another list
        let other = s
            .add_todo(
                &key("feat"),
                NewTodo {
                    title: "O",
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        assert!(matches!(
            s.add_link(&k, &a.id, &other.id, "x"),
            Err(ServiceError::NotFound(_))
        ));
        // links ignore the tree
        let p = mk(&mut s, "P");
        let child = add_with(
            &mut s,
            NewTodo {
                title: "child",
                parent_id: Some(&p.id),
                ..NewTodo::default()
            },
        )
        .unwrap();
        assert!(s.add_link(&k, &p.id, &child.id, "x").is_ok());
    }

    #[test]
    fn remove_link_unblocks_and_missing_is_not_found() {
        let (_t, mut s) = store();
        let k = key("main");
        let (a, b) = (mk(&mut s, "A"), mk(&mut s, "B"));
        s.add_link(&k, &a.id, &b.id, "x").unwrap();
        let a2 = s.remove_link(&k, &a.id, &b.id, "x").unwrap();
        assert!(a2.blocked_by.is_empty());
        assert_eq!(a2.effective_status(), Status::Pending);
        assert!(matches!(
            s.remove_link(&k, &a.id, &b.id, "x"),
            Err(ServiceError::NotFound(_))
        ));
        let latest = &s.activity(&k, 1).unwrap()[0];
        assert_eq!(latest.action, "unlinked");
        assert!(
            latest.summary.contains("no longer waits on"),
            "{}",
            latest.summary
        );
    }

    #[test]
    fn deleting_blocker_unblocks_and_cascades_links() {
        let (_t, mut s) = store();
        let k = key("main");
        let p = mk(&mut s, "P");
        let c = add_with(
            &mut s,
            NewTodo {
                title: "C",
                parent_id: Some(&p.id),
                ..NewTodo::default()
            },
        )
        .unwrap();
        let a = mk(&mut s, "A");
        s.add_link(&k, &a.id, &c.id, "x").unwrap();
        s.delete_todo(
            &k,
            &p.id,
            Caller {
                actor: "x",
                agent: None,
            },
        )
        .unwrap();
        let a2 = find(&s, &a.id);
        assert!(a2.blocked_by.is_empty());
        assert_eq!(a2.effective_status(), Status::Pending);
        let n: i64 = s
            .conn
            .query_row("SELECT count(*) FROM todo_links", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn add_with_blocks_creates_and_links() {
        let (_t, mut s) = store();
        let stuck = mk(&mut s, "OAuth callback");
        let new = add_with(
            &mut s,
            NewTodo {
                title: "Get secret",
                blocks: Some(&stuck.id),
                ..NewTodo::default()
            },
        )
        .unwrap();
        assert_eq!(
            find(&s, &stuck.id).waiting_on,
            std::slice::from_ref(&new.id)
        );
    }

    #[test]
    fn add_with_refused_blocks_creates_nothing() {
        let (_t, mut s) = store();
        let done = mk(&mut s, "done");
        set_status(&mut s, &done.id, Status::Done).unwrap();
        let before = count_todos(&s);
        let r = add_with(
            &mut s,
            NewTodo {
                title: "x",
                blocks: Some("missing"),
                ..NewTodo::default()
            },
        );
        assert!(matches!(r, Err(ServiceError::NotFound(_))), "{r:?}");
        let r = add_with(
            &mut s,
            NewTodo {
                title: "x",
                blocks: Some(&done.id),
                ..NewTodo::default()
            },
        );
        assert!(matches!(r, Err(ServiceError::Invalid(_))), "{r:?}");
        assert_eq!(count_todos(&s), before);
    }

    #[test]
    fn link_activity_names_both_titles() {
        let (_t, mut s) = store();
        let (a, b) = (
            mk(&mut s, "OAuth callback"),
            mk(&mut s, "Get OAuth client secret"),
        );
        s.add_link(&key("main"), &a.id, &b.id, "x").unwrap();
        let latest = &s.activity(&key("main"), 1).unwrap()[0];
        assert_eq!(latest.action, "linked");
        assert_eq!(
            latest.summary,
            "\"OAuth callback\" now waits on \"Get OAuth client secret\""
        );
    }

    fn mk_full(
        s: &mut Store,
        b: &str,
        title: &str,
        note: Option<&str>,
        desc: Option<&str>,
        url: Option<&str>,
    ) -> Todo {
        s.add_todo(
            &key(b),
            NewTodo {
                title,
                note,
                description: desc,
                url,
                ..NewTodo::default()
            },
            "u",
        )
        .unwrap()
    }

    fn hit_ids(s: &Store, q: &str) -> Vec<String> {
        s.search(&key("main"), q, false, false, 20)
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect()
    }

    #[test]
    fn fts_query_quotes_and_prefixes() {
        assert_eq!(
            fts_query("oauth secr").as_deref(),
            Some(r#""oauth"* AND "secr"*"#)
        );
        assert_eq!(
            fts_query(r#"say "hi""#).as_deref(),
            Some(r#""say"* AND """hi"""*"#)
        );
        assert_eq!(fts_query("   "), None);
        assert_eq!(fts_query("\" * -"), None);
    }

    #[test]
    fn search_matches_every_field_by_prefix() {
        let (_t, mut s) = store();
        let a = mk_full(&mut s, "main", "OAuth callback", None, None, None);
        let b = mk_full(&mut s, "main", "b", Some("needs secret"), None, None);
        let c = mk_full(&mut s, "main", "c", None, Some("rotate tokens"), None);
        let d = mk_full(
            &mut s,
            "main",
            "d",
            None,
            None,
            Some("https://github.com/o/r/issues/42"),
        );
        assert_eq!(hit_ids(&s, "oauth"), [a.id]);
        assert_eq!(hit_ids(&s, "secr"), [b.id]);
        assert_eq!(hit_ids(&s, "rotat"), [c.id]);
        assert_eq!(hit_ids(&s, "issues 42"), [d.id]);
    }

    #[test]
    fn search_ranks_title_over_description() {
        let (_t, mut s) = store();
        let b = mk_full(&mut s, "main", "other", None, Some("deploy"), None);
        let a = mk_full(&mut s, "main", "deploy pipeline", None, None, None);
        assert_eq!(hit_ids(&s, "deploy"), [a.id, b.id]);
    }

    #[test]
    fn search_scope_and_done_filter() {
        let (_t, mut s) = store();
        let one = mk_full(&mut s, "main", "alpha one", None, None, None);
        let two = mk_full(&mut s, "main", "alpha two", None, None, None);
        set_status(&mut s, &two.id, Status::Done).unwrap();
        let three = mk_full(&mut s, "feat", "alpha three", None, None, None);
        assert_eq!(hit_ids(&s, "alpha"), std::slice::from_ref(&one.id));
        let mut with_done: Vec<_> = s
            .search(&key("main"), "alpha", false, true, 20)
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect();
        with_done.sort();
        let mut want = vec![one.id.clone(), two.id.clone()];
        want.sort();
        assert_eq!(with_done, want);
        let all = s.search(&key("main"), "alpha", true, false, 20).unwrap();
        assert_eq!(all.len(), 2);
        for h in &all {
            let b = if h.id == one.id { "main" } else { "feat" };
            assert_eq!(h.key, key(b));
        }
        assert!(all.iter().any(|h| h.id == three.id));
        assert!(
            s.search(&key("nolist"), "alpha", false, false, 20)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn search_treats_syntax_as_words() {
        let (_t, mut s) = store();
        mk_full(&mut s, "main", "x title", None, None, None);
        for q in [
            r#"""#,
            "*",
            "-x",
            "a:b",
            "(x",
            "AND",
            "OR NOT",
            "NEAR(a b)",
            r#"title:"x"#,
        ] {
            let r = s.search(&key("main"), q, false, false, 20);
            assert!(!matches!(r, Err(ServiceError::Sqlite(_))), "{q}: {r:?}");
        }
        assert!(s.search(&key("main"), "-x", false, false, 20).is_ok());
        assert!(matches!(
            s.search(&key("main"), "  ", false, false, 20),
            Err(ServiceError::Invalid(_))
        ));
    }

    #[test]
    fn search_without_a_word_says_so() {
        let (_t, s) = store();
        for q in ["", "  ", "?!", "\" * -", "()"] {
            let e = s.search(&key("main"), q, false, false, 20).unwrap_err();
            assert_eq!(
                e.to_string(),
                "invalid request: search needs a word (letters or digits)",
                "{q:?}"
            );
        }
    }

    #[test]
    fn search_folds_diacritics() {
        let (_t, mut s) = store();
        let a = mk_full(&mut s, "main", "Café menu", None, None, None);
        let b = mk_full(&mut s, "main", "naive plan", None, None, None);
        assert_eq!(hit_ids(&s, "cafe"), [a.id]);
        assert_eq!(hit_ids(&s, "naïve"), [b.id]);
    }

    #[test]
    fn search_forgets_deleted_and_updated() {
        let (_t, mut s) = store();
        let a = mk_full(&mut s, "main", "alpha", None, None, None);
        s.update_todo(
            &key("main"),
            &a.id,
            TodoChanges {
                title: Some("beta"),
                ..Default::default()
            },
            Caller {
                actor: "u",
                agent: None,
            },
        )
        .unwrap();
        assert!(hit_ids(&s, "alpha").is_empty());
        assert_eq!(hit_ids(&s, "beta"), [a.id]);
        let p = mk_full(&mut s, "main", "gamma", None, None, None);
        add_with(
            &mut s,
            NewTodo {
                title: "gamma child",
                parent_id: Some(&p.id),
                ..NewTodo::default()
            },
        )
        .unwrap();
        assert_eq!(hit_ids(&s, "gamma").len(), 2);
        s.delete_todo(
            &key("main"),
            &p.id,
            Caller {
                actor: "u",
                agent: None,
            },
        )
        .unwrap();
        assert!(hit_ids(&s, "gamma").is_empty());
    }

    #[test]
    fn search_hit_shows_snippet_and_effective_status() {
        let (_t, mut s) = store();
        let a = mk(&mut s, "OAuth callback");
        let b = mk(&mut s, "B");
        s.add_link(&key("main"), &a.id, &b.id, "x").unwrap();
        let hits = s.search(&key("main"), "oauth", false, false, 20).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].status, Status::Blocked);
        assert_eq!(hits[0].title, "OAuth callback");
        assert!(hits[0].snippet.contains("[OAuth]"), "{}", hits[0].snippet);
    }

    #[test]
    fn search_respects_limit() {
        let (_t, mut s) = store();
        for i in 0..5 {
            mk(&mut s, &format!("item {i}"));
        }
        assert_eq!(
            s.search(&key("main"), "item", false, false, 3)
                .unwrap()
                .len(),
            3
        );
    }

    fn t0() -> DateTime<Utc> {
        "2026-12-10T12:00:00Z".parse().unwrap()
    }

    fn notes_entries(s: &Store, b: &str) -> usize {
        s.activity(&key(b), 50)
            .unwrap()
            .iter()
            .filter(|a| a.action == "notes")
            .count()
    }

    #[test]
    fn notes_empty_before_first_write() {
        let (_t, s) = store();
        assert_eq!(
            s.get_notes(&key("none")).unwrap(),
            Notes {
                body: String::new(),
                updated_at: None,
                updated_by: None
            }
        );
        assert!(s.get_list(&key("none")).unwrap().0.is_none());
    }

    #[test]
    fn set_notes_creates_list_and_round_trips() {
        let (_t, mut s) = store();
        s.set_notes(&key("main"), "idea", "user", t0()).unwrap();
        let n = s.get_notes(&key("main")).unwrap();
        assert_eq!(n.body, "idea");
        assert_eq!(n.updated_by.as_deref(), Some("user"));
        assert_eq!(n.updated_at, Some(t0()));
        assert!(s.get_list(&key("main")).unwrap().0.is_some());
    }

    #[test]
    fn notes_too_large_is_invalid() {
        let (_t, mut s) = store();
        let big = "a".repeat(NOTES_MAX + 1);
        assert!(matches!(
            s.set_notes(&key("main"), &big, "user", t0()),
            Err(ServiceError::Invalid(_))
        ));
        s.set_notes(&key("main"), &"a".repeat(NOTES_MAX), "user", t0())
            .unwrap();
    }

    #[test]
    fn notes_activity_throttled_per_actor() {
        let (_t, mut s) = store();
        let k = key("main");
        let m = chrono::Duration::minutes;
        s.set_notes(&k, "1", "user", t0()).unwrap();
        s.set_notes(&k, "2", "user", t0() + m(1)).unwrap();
        assert_eq!(notes_entries(&s, "main"), 1);
        s.set_notes(&k, "3", "agent", t0() + m(1)).unwrap();
        assert_eq!(notes_entries(&s, "main"), 2);
        s.set_notes(&k, "4", "user", t0() + m(6)).unwrap();
        assert_eq!(notes_entries(&s, "main"), 3);
        assert!(
            s.activity(&k, 50)
                .unwrap()
                .iter()
                .filter(|a| a.action == "notes")
                .all(|a| a.summary == "notes updated")
        );
    }

    #[test]
    fn notes_are_per_branch() {
        let (_t, mut s) = store();
        s.set_notes(&key("a"), "A", "user", t0()).unwrap();
        s.set_notes(&key("b"), "B", "user", t0()).unwrap();
        assert_eq!(s.get_notes(&key("a")).unwrap().body, "A");
        assert_eq!(s.get_notes(&key("b")).unwrap().body, "B");
    }

    #[test]
    fn notes_follow_move_list() {
        let (_t, mut s) = store();
        s.set_notes(&key("old"), "keep me", "user", t0()).unwrap();
        s.move_list(&key("old"), &key("new"), "user").unwrap();
        assert_eq!(s.get_notes(&key("new")).unwrap().body, "keep me");
        assert_eq!(s.get_notes(&key("old")).unwrap().body, "");
    }
    // ---- claims (plan D) ----

    fn agent_reg<'a>(id: &'a str, k: &'a ListKey) -> crate::agents::AgentReg<'a> {
        crate::agents::AgentReg {
            id,
            key: k,
            pid: 1,
            host_pid: 1,
            host_start: None,
            hc_terminal: None,
            idea_batch: None,
        }
    }

    fn two_agents(s: &mut Store) {
        let k = key("main");
        s.register_agent(agent_reg("A", &k), "alice", t0()).unwrap();
        s.register_agent(agent_reg("B", &k), "bob", t0()).unwrap();
    }

    fn as_agent<'a>(agent: &'a str) -> Caller<'a> {
        Caller {
            actor: "claude",
            agent: Some(agent),
        }
    }

    fn user() -> Caller<'static> {
        Caller {
            actor: "user",
            agent: None,
        }
    }

    fn set(s: &mut Store, id: &str, st: Status, c: Caller<'_>) -> Result<Todo> {
        s.update_todo(
            &key("main"),
            id,
            TodoChanges {
                status: Some(st),
                ..Default::default()
            },
            c,
        )
    }

    fn claim_rows(s: &Store) -> i64 {
        s.conn
            .query_row("SELECT count(*) FROM claims", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn starting_with_unknown_agent_is_not_found() {
        let (_t, mut s) = store();
        let a = mk(&mut s, "A");
        match set(&mut s, &a.id, Status::InProgress, as_agent("ghost")) {
            Err(ServiceError::NotFound(m)) => assert_eq!(m, "agent"),
            other => panic!("expected NotFound(agent), got {other:?}"),
        }
        assert_eq!(find(&s, &a.id).status, Status::Pending);
        assert_eq!(claim_rows(&s), 0);
        // other changes from an unknown agent still work
        s.update_todo(
            &key("main"),
            &a.id,
            TodoChanges {
                note: Some("n"),
                ..Default::default()
            },
            as_agent("ghost"),
        )
        .unwrap();
    }

    #[test]
    fn starting_with_gone_agent_is_not_found() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        s.mark_gone("A", "timed out", t0()).unwrap();
        let a = mk(&mut s, "A");
        match set(&mut s, &a.id, Status::InProgress, as_agent("A")) {
            Err(ServiceError::NotFound(m)) => assert_eq!(m, "agent"),
            other => panic!("expected NotFound(agent), got {other:?}"),
        }
        assert_eq!(find(&s, &a.id).status, Status::Pending);
        assert_eq!(claim_rows(&s), 0);
    }

    #[test]
    fn starting_claims_for_agent() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        let a = mk(&mut s, "A");
        let t = set(&mut s, &a.id, Status::InProgress, as_agent("A")).unwrap();
        assert_eq!(t.claimed_by.as_deref(), Some("alice"));
        assert_eq!(find(&s, &a.id).claimed_by.as_deref(), Some("alice"));
    }

    #[test]
    fn other_agent_refused_update_move_delete() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        let a = mk(&mut s, "Secret title");
        let p = mk(&mut s, "P");
        set(&mut s, &a.id, Status::InProgress, as_agent("A")).unwrap();
        let k = key("main");
        let errs = [
            set(&mut s, &a.id, Status::Done, as_agent("B")).map(|_| ()),
            s.move_todo(&k, &a.id, Some(&p.id), None, as_agent("B"))
                .map(|_| ()),
            s.delete_todo(&k, &a.id, as_agent("B")),
        ];
        for e in errs {
            match e {
                Err(ServiceError::Conflict(m)) => {
                    assert!(m.starts_with("claimed by alice since "), "{m}");
                    assert!(!m.contains("Secret title"), "{m}");
                }
                other => panic!("expected Conflict, got {other:?}"),
            }
        }
        assert_eq!(find(&s, &a.id).status, Status::InProgress);
        assert_eq!(claim_rows(&s), 1);
    }

    #[test]
    fn other_agent_may_add_child_and_link() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        let a = mk(&mut s, "A");
        set(&mut s, &a.id, Status::InProgress, as_agent("A")).unwrap();
        let k = key("main");
        let child = s
            .add_todo(
                &k,
                NewTodo {
                    parent_id: Some(&a.id),
                    title: "child",
                    ..NewTodo::default()
                },
                "bob",
            )
            .unwrap();
        let blocker = mk(&mut s, "blocker");
        s.add_link(&k, &child.id, &blocker.id, "bob").unwrap();
        s.add_link(&k, &a.id, &blocker.id, "bob").unwrap();
    }

    #[test]
    fn done_or_pending_releases_claim() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        let a = mk(&mut s, "A");
        set(&mut s, &a.id, Status::InProgress, as_agent("A")).unwrap();
        let t = set(&mut s, &a.id, Status::Done, as_agent("A")).unwrap();
        assert_eq!(t.claimed_by, None);
        assert_eq!(claim_rows(&s), 0);
        set(&mut s, &a.id, Status::InProgress, as_agent("B")).unwrap();
        assert_eq!(find(&s, &a.id).claimed_by.as_deref(), Some("bob"));
        set(&mut s, &a.id, Status::Pending, as_agent("B")).unwrap();
        assert_eq!(claim_rows(&s), 0);
        assert_eq!(find(&s, &a.id).claimed_by, None);
    }

    #[test]
    fn user_overrides_and_releases() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        let a = mk(&mut s, "A");
        set(&mut s, &a.id, Status::InProgress, as_agent("A")).unwrap();
        let t = set(&mut s, &a.id, Status::Done, user()).unwrap();
        assert_eq!(t.status, Status::Done);
        assert_eq!(claim_rows(&s), 0);
        // user may also move and delete a claimed todo
        let b = mk(&mut s, "B");
        set(&mut s, &b.id, Status::InProgress, as_agent("A")).unwrap();
        s.move_todo(&key("main"), &b.id, Some(&a.id), None, user())
            .unwrap();
        s.delete_todo(&key("main"), &b.id, user()).unwrap();
        assert_eq!(claim_rows(&s), 0);
    }

    #[test]
    fn actor_user_string_does_not_override() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        let a = mk(&mut s, "A");
        set(&mut s, &a.id, Status::InProgress, as_agent("A")).unwrap();
        let c = Caller {
            actor: "user",
            agent: Some("B"),
        };
        assert!(matches!(
            set(&mut s, &a.id, Status::Done, c),
            Err(ServiceError::Conflict(_))
        ));
    }

    #[test]
    fn unclaim_keeps_status() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        let a = mk(&mut s, "A");
        set(&mut s, &a.id, Status::InProgress, as_agent("A")).unwrap();
        let t = s.unclaim(&key("main"), &a.id, "user").unwrap();
        assert_eq!(t.status, Status::InProgress);
        assert_eq!(t.claimed_by, None);
        assert_eq!(claim_rows(&s), 0);
        let acts = s.activity(&key("main"), 5).unwrap();
        assert_eq!(acts[0].action, "unclaimed");
        // another agent can now take it
        set(&mut s, &a.id, Status::InProgress, as_agent("B")).unwrap();
    }

    #[test]
    fn starting_claimed_by_self_is_noop() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        let a = mk(&mut s, "A");
        set(&mut s, &a.id, Status::InProgress, as_agent("A")).unwrap();
        let at: DateTime<Utc> = s
            .conn
            .query_row("SELECT claimed_at FROM claims", [], |r| r.get(0))
            .unwrap();
        set(&mut s, &a.id, Status::InProgress, as_agent("A")).unwrap();
        let at2: DateTime<Utc> = s
            .conn
            .query_row("SELECT claimed_at FROM claims", [], |r| r.get(0))
            .unwrap();
        assert_eq!(at, at2);
        assert_eq!(claim_rows(&s), 1);
    }
    #[test]
    fn other_agent_cannot_delete_ancestor_of_claim() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        let k = key("main");
        let parent = mk(&mut s, "P");
        let mid = s
            .add_todo(
                &k,
                NewTodo {
                    parent_id: Some(&parent.id),
                    title: "mid",
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        let leaf = s
            .add_todo(
                &k,
                NewTodo {
                    parent_id: Some(&mid.id),
                    title: "leaf",
                    ..NewTodo::default()
                },
                "u",
            )
            .unwrap();
        set(&mut s, &leaf.id, Status::InProgress, as_agent("A")).unwrap();
        assert!(matches!(
            s.delete_todo(&k, &parent.id, as_agent("B")),
            Err(ServiceError::Conflict(_))
        ));
        assert_eq!(count_todos(&s), 3);
        assert_eq!(claim_rows(&s), 1);
        // the claimer, and the user, may delete it
        s.delete_todo(&k, &parent.id, as_agent("A")).unwrap();
        assert_eq!(count_todos(&s), 0);
    }

    #[test]
    fn other_agent_refused_non_status_edit() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        let a = mk(&mut s, "A");
        set(&mut s, &a.id, Status::InProgress, as_agent("A")).unwrap();
        for ch in [
            TodoChanges {
                title: Some("renamed"),
                ..Default::default()
            },
            TodoChanges {
                note: Some("n"),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                s.update_todo(&key("main"), &a.id, ch, as_agent("B")),
                Err(ServiceError::Conflict(_))
            ));
        }
        assert_eq!(find(&s, &a.id).title, "A");
    }

    #[test]
    fn user_in_progress_releases_claim() {
        let (_t, mut s) = store();
        two_agents(&mut s);
        let a = mk(&mut s, "A");
        set(&mut s, &a.id, Status::InProgress, as_agent("A")).unwrap();
        let t = set(&mut s, &a.id, Status::InProgress, user()).unwrap();
        assert_eq!(t.status, Status::InProgress);
        assert_eq!(t.claimed_by, None);
        assert_eq!(claim_rows(&s), 0);
    }
}
