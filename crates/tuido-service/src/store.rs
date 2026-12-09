//! SQLite storage. Only `tuido-service` opens the database.

use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, params};
use tuido_core::model::{Activity, ListKey, Status, Todo, TodoList, new_id};

use crate::ServiceError;

type Result<T> = std::result::Result<T, ServiceError>;

/// Migrations in order; index + 1 is the resulting `PRAGMA user_version`.
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_links_url_description_search.sql"),
];

const URL_MAX: usize = 2048;
const DESCRIPTION_MAX: usize = 64 * 1024;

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

    /// The list for `key` (None before its first write) and all its todos,
    /// ordered by parent then position. Clients build the tree.
    pub fn get_list(&self, key: &ListKey) -> Result<(Option<TodoList>, Vec<Todo>)> {
        let Some(list) = find_list(&self.conn, key)? else {
            return Ok((None, Vec::new()));
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TODO_COLS} FROM todos WHERE list_id = ? ORDER BY parent_id IS NOT NULL, parent_id, position"
        ))?;
        let todos = stmt
            .query_map([&list.id], todo_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((Some(list), todos))
    }

    pub fn add_todo(&mut self, key: &ListKey, new: NewTodo<'_>, actor: &str) -> Result<Todo> {
        let NewTodo {
            parent_id,
            title,
            note,
            url,
            description,
            blocks: _,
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
        tx.commit()?;
        Ok(todo)
    }

    /// Change any of title, note, status, url and description.
    pub fn update_todo(
        &mut self,
        key: &ListKey,
        id: &str,
        ch: TodoChanges<'_>,
        actor: &str,
    ) -> Result<Todo> {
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
        tx.execute(
            "UPDATE todos SET title = ?, note = ?, status = ?, url = ?, description = ?, updated_at = ?, updated_by = ? WHERE id = ?",
            params![todo.title, todo.note, status_str(todo.status), todo.url, todo.description, todo.updated_at, todo.updated_by, todo.id],
        )?;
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
        actor: &str,
    ) -> Result<Todo> {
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
        Ok(todo)
    }

    /// Delete `id` and (by cascade) its descendants.
    pub fn delete_todo(&mut self, key: &ListKey, id: &str, actor: &str) -> Result<()> {
        let list = require_list(&self.conn, key)?;
        let todo = get_todo(&self.conn, &list.id, id)?;
        let tx = self.conn.transaction()?;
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

fn find_list(conn: &Connection, key: &ListKey) -> Result<Option<TodoList>> {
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

fn ensure_list(conn: &Connection, key: &ListKey) -> Result<TodoList> {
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

fn require_list(conn: &Connection, key: &ListKey) -> Result<TodoList> {
    find_list(conn, key)?
        .ok_or_else(|| ServiceError::NotFound(format!("no list for {}", describe(key))))
}

fn get_todo(conn: &Connection, list_id: &str, id: &str) -> Result<Todo> {
    conn.query_row(
        &format!("SELECT {TODO_COLS} FROM todos WHERE list_id = ? AND id = ?"),
        params![list_id, id],
        todo_from_row,
    )
    .optional()?
    .ok_or_else(|| ServiceError::NotFound(format!("todo {id}")))
}

fn log(
    conn: &Connection,
    list_id: &str,
    todo_id: Option<&str>,
    actor: &str,
    action: &str,
    summary: String,
) -> Result<()> {
    conn.execute(
        "INSERT INTO activity (id, list_id, todo_id, actor, action, summary, at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![new_id(), list_id, todo_id, actor, action, summary, Utc::now()],
    )?;
    Ok(())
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
        assert_eq!(s.schema_version().unwrap(), 2);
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
        assert_eq!(Store::open(&p).unwrap().schema_version().unwrap(), 2);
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
                "agent:1",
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
                "u"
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
        let m = s.move_todo(&k, &c.id, None, Some(0), "u").unwrap();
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
        let m = s.move_todo(&k, &b.id, Some(&a.id), None, "u").unwrap();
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
            s.move_todo(&k, &a.id, Some(&a.id), None, "u"),
            Err(ServiceError::Invalid(_))
        ));
        assert!(matches!(
            s.move_todo(&k, &a.id, Some(&b.id), None, "u"),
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
        s.delete_todo(&k, &a.id, "u").unwrap();
        let left: Vec<_> = s
            .get_list(&k)
            .unwrap()
            .1
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert_eq!(left, ["c"]);
        assert!(matches!(
            s.delete_todo(&k, &a.id, "u"),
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
            "agent:2",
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
        assert_eq!(s.schema_version().unwrap(), 2);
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
                "a",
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
            "a",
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
            "a",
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
}
