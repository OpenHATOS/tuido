//! Idea batches: the notes draft sent to a brainstorming helper agent (plan F).

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use tuido_core::model::{BatchStatus, BatchTodo, IdeaBatch, ListKey, new_id};

use crate::ServiceError;
use crate::store::Store;

/// Where the service writes batch files, and how it starts the helper.
#[derive(Debug, Clone)]
pub struct IdeasSetup {
    /// `<home>/ideas`: one `<batch id>.md` per batch.
    pub dir: std::path::PathBuf,
    pub config: tuido_core::config::IdeasConfig,
}

type Result<T> = std::result::Result<T, ServiceError>;

const COLS: &str = "b.id, l.project, l.branch, b.body, b.status, b.helper_where, b.summary, \
                    b.started_at, b.finished_at";

fn status_from(s: &str) -> rusqlite::Result<BatchStatus> {
    match s {
        "brainstorming" => Ok(BatchStatus::Brainstorming),
        "archived" => Ok(BatchStatus::Archived),
        "abandoned" => Ok(BatchStatus::Abandoned),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            format!("unknown batch status {other:?}").into(),
        )),
    }
}

fn batch_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<IdeaBatch> {
    let status: String = r.get(4)?;
    Ok(IdeaBatch {
        id: r.get(0)?,
        key: ListKey {
            project: r.get(1)?,
            branch: r.get(2)?,
        },
        body: r.get(3)?,
        status: status_from(&status)?,
        helper_where: r.get(5)?,
        summary: r.get(6)?,
        started_at: r.get(7)?,
        finished_at: r.get(8)?,
        todos: Vec::new(),
    })
}

fn hydrate(conn: &Connection, b: &mut IdeaBatch) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT bt.todo_id, t.title, bt.change FROM idea_batch_todos bt \
         LEFT JOIN todos t ON t.id = bt.todo_id WHERE bt.batch_id = ? ORDER BY bt.rowid",
    )?;
    b.todos = stmt
        .query_map([&b.id], |r| {
            Ok(BatchTodo {
                todo_id: r.get(0)?,
                title: r.get(1)?,
                change: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(())
}

pub(crate) fn get_batch(conn: &Connection, id: &str) -> Result<IdeaBatch> {
    let mut b = conn
        .query_row(
            &format!(
                "SELECT {COLS} FROM idea_batches b JOIN lists l ON l.id = b.list_id WHERE b.id = ?"
            ),
            [id],
            batch_from_row,
        )
        .optional()?
        .ok_or_else(|| ServiceError::NotFound(format!("idea batch {id}")))?;
    hydrate(conn, &mut b)?;
    Ok(b)
}

/// The "where" a brainstorming batch on `list_id` runs, if one is active.
pub(crate) fn lock_where(conn: &Connection, list_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT coalesce(nullif(helper_where, ''), helper_terminal, 'a helper agent') FROM idea_batches \
             WHERE list_id = ? AND status = 'brainstorming'",
            [list_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// The batch must exist and still be brainstorming.
fn require_brainstorming(conn: &Connection, batch_id: &str) -> Result<()> {
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM idea_batches WHERE id = ?",
            [batch_id],
            |r| r.get(0),
        )
        .optional()?;
    match status.as_deref() {
        None => Err(ServiceError::NotFound("batch".into())),
        Some("brainstorming") => Ok(()),
        Some(s) => Err(ServiceError::Invalid(format!("batch is already {s}"))),
    }
}

/// Abandon the brainstorming batch whose helper agent is `agent_id`, if any
/// (inside the caller's transaction). Returns the list it was on and the
/// batch id.
pub(crate) fn abandon_for_agent(
    conn: &Connection,
    agent_id: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<Option<(ListKey, String)>> {
    let found: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT b.id, l.project, l.branch FROM idea_batches b JOIN lists l ON l.id = b.list_id \
             WHERE b.helper_agent_id = ? AND b.status = 'brainstorming'",
            [agent_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((id, project, branch)) = found else {
        return Ok(None);
    };
    conn.execute(
        "UPDATE idea_batches SET status = 'abandoned', summary = ?, finished_at = ? WHERE id = ?",
        params![reason, now, id],
    )?;
    Ok(Some((ListKey { project, branch }, id)))
}

/// Delete the batch's `<id>.md` file. A missing file is fine; any other
/// failure is logged with the batch id only.
pub(crate) fn remove_batch_file(setup: Option<&IdeasSetup>, batch_id: &str) {
    let Some(setup) = setup else { return };
    match std::fs::remove_file(setup.dir.join(format!("{batch_id}.md"))) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => tracing::warn!(batch = %batch_id, "could not remove the ideas file"),
    }
}

impl Store {
    /// Snapshot the notes draft into a new brainstorming batch.
    pub fn begin_batch(
        &mut self,
        key: &ListKey,
        actor: &str,
        now: DateTime<Utc>,
    ) -> Result<IdeaBatch> {
        let tx = self.conn.transaction()?;
        let list = crate::store::ensure_list(&tx, key)?;
        let body: Option<String> = tx
            .query_row(
                "SELECT body FROM notes WHERE list_id = ?",
                [&list.id],
                |r| r.get(0),
            )
            .optional()?;
        let body = body.unwrap_or_default();
        if body.trim().is_empty() {
            return Err(ServiceError::Invalid("nothing to send".into()));
        }
        if let Some(w) = lock_where(&tx, &list.id)? {
            return Err(ServiceError::Conflict(format!(
                "ideas are already being brainstormed in {w}"
            )));
        }
        let id = new_id();
        tx.execute(
            "INSERT INTO idea_batches (id, list_id, body, status, started_by, started_at) \
             VALUES (?, ?, ?, 'brainstorming', ?, ?)",
            params![id, list.id, body, actor, now],
        )?;
        let b = get_batch(&tx, &id)?;
        tx.commit()?;
        Ok(b)
    }

    /// Record the helper's terminal and, optionally, where it runs.
    pub fn attach_helper(
        &mut self,
        batch_id: &str,
        terminal: &str,
        r#where: Option<&str>,
    ) -> Result<()> {
        require_brainstorming(&self.conn, batch_id)?;
        let n = self.conn.execute(
            "UPDATE idea_batches SET helper_terminal = ?, helper_where = ? WHERE id = ?",
            params![terminal, r#where, batch_id],
        )?;
        if n == 0 {
            return Err(ServiceError::NotFound("batch".into()));
        }
        Ok(())
    }

    /// Bind the registered helper agent to its batch. (The agents row's
    /// `idea_batch` column is set by `RegisterAgent` itself.)
    pub fn bind_helper_agent(&mut self, batch_id: &str, agent_id: &str) -> Result<()> {
        require_brainstorming(&self.conn, batch_id)?;
        // The helper's own sub-agents inherit TUIDO_IDEA_BATCH and register
        // too: only the first live agent is the helper, and re-binding the
        // same agent is fine.
        let bound: Option<String> = self
            .conn
            .query_row(
                "SELECT a.id FROM idea_batches b JOIN agents a ON a.id = b.helper_agent_id \
                 WHERE b.id = ? AND a.gone_at IS NULL",
                [batch_id],
                |r| r.get(0),
            )
            .optional()?;
        if bound.is_some_and(|b| b != agent_id) {
            return Err(ServiceError::Invalid(
                "batch already has a helper agent".into(),
            ));
        }
        let n = self.conn.execute(
            "UPDATE idea_batches SET helper_agent_id = ? WHERE id = ?",
            params![agent_id, batch_id],
        )?;
        if n == 0 {
            return Err(ServiceError::NotFound("batch".into()));
        }
        Ok(())
    }

    /// Note that the batch added or updated a todo. An `added` row is never
    /// downgraded to `updated`.
    pub fn record_batch_change(
        &mut self,
        batch_id: &str,
        todo_id: &str,
        change: &str,
    ) -> Result<()> {
        if !matches!(change, "added" | "updated") {
            return Err(ServiceError::Invalid(format!("unknown change {change:?}")));
        }
        require_brainstorming(&self.conn, batch_id)?;
        self.conn.execute(
            "INSERT INTO idea_batch_todos (batch_id, todo_id, change) VALUES (?, ?, ?) \
             ON CONFLICT(batch_id, todo_id) DO UPDATE SET change = 'added' \
             WHERE excluded.change = 'added'",
            params![batch_id, todo_id, change],
        )?;
        Ok(())
    }

    /// Archive the batch and clear the notes draft. Returns the batch and the
    /// number of distinct todos it added or updated.
    pub fn finish_batch(
        &mut self,
        batch_id: &str,
        summary: &str,
        now: DateTime<Utc>,
    ) -> Result<(IdeaBatch, u32)> {
        let tx = self.conn.transaction()?;
        let b = get_batch(&tx, batch_id)?;
        if b.status != BatchStatus::Brainstorming {
            return Err(ServiceError::Invalid(format!(
                "batch is already {}",
                b.status.as_str()
            )));
        }
        let list_id: String = tx.query_row(
            "SELECT list_id FROM idea_batches WHERE id = ?",
            [batch_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE idea_batches SET status = 'archived', summary = ?, finished_at = ? WHERE id = ?",
            params![summary, now, batch_id],
        )?;
        tx.execute(
            "INSERT INTO notes (list_id, body, updated_at, updated_by) VALUES (?, '', ?, 'tuido') \
             ON CONFLICT(list_id) DO UPDATE SET body = '', updated_at = excluded.updated_at, \
             updated_by = excluded.updated_by",
            params![list_id, now],
        )?;
        let n: u32 = tx.query_row(
            "SELECT count(*) FROM idea_batch_todos WHERE batch_id = ?",
            [batch_id],
            |r| r.get(0),
        )?;
        let b = get_batch(&tx, batch_id)?;
        tx.commit()?;
        Ok((b, n))
    }

    /// End a batch without archiving; the draft text is left as it was.
    pub fn abandon_batch(
        &mut self,
        batch_id: &str,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<IdeaBatch> {
        let tx = self.conn.transaction()?;
        let b = get_batch(&tx, batch_id)?;
        if b.status != BatchStatus::Brainstorming {
            return Err(ServiceError::Invalid(format!(
                "batch is already {}",
                b.status.as_str()
            )));
        }
        tx.execute(
            "UPDATE idea_batches SET status = 'abandoned', summary = ?, finished_at = ? WHERE id = ?",
            params![reason, now, batch_id],
        )?;
        let b = get_batch(&tx, batch_id)?;
        tx.commit()?;
        Ok(b)
    }

    /// Abandon ("spawn failed") every brainstorming batch with no helper
    /// terminal and no helper agent that started more than `older_than` ago.
    pub fn abandon_unspawned(
        &mut self,
        now: DateTime<Utc>,
        older_than: std::time::Duration,
    ) -> Result<Vec<IdeaBatch>> {
        let cutoff = now - chrono::Duration::from_std(older_than).unwrap_or_default();
        let ids: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT id FROM idea_batches WHERE status = 'brainstorming' \
                 AND helper_terminal IS NULL AND helper_agent_id IS NULL AND started_at < ?",
            )?;
            stmt.query_map([cutoff], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        ids.iter()
            .map(|id| self.abandon_batch(id, "spawn failed", now))
            .collect()
    }

    /// The batch currently brainstorming on this list, if any.
    pub fn active_batch(&self, key: &ListKey) -> Result<Option<IdeaBatch>> {
        let id: Option<String> = self
            .conn
            .query_row(
                "SELECT b.id FROM idea_batches b JOIN lists l ON l.id = b.list_id \
                 WHERE l.project = ? AND l.branch IS ? AND b.status = 'brainstorming'",
                params![key.project, key.branch],
                |r| r.get(0),
            )
            .optional()?;
        id.map(|id| get_batch(&self.conn, &id)).transpose()
    }

    /// (batch id, terminal) of every brainstorming batch that has a helper
    /// terminal.
    pub fn helper_terminals(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, helper_terminal FROM idea_batches \
             WHERE status = 'brainstorming' AND helper_terminal IS NOT NULL ORDER BY started_at",
        )?;
        Ok(stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The brainstorming batch whose helper is this agent.
    pub fn batch_for_agent(&self, agent_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM idea_batches WHERE helper_agent_id = ? AND status = 'brainstorming'",
                [agent_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The idea batch this agent registered with (its `TUIDO_IDEA_BATCH`),
    /// whatever has become of the batch: the planner role outlives it.
    pub fn agent_idea_batch(&self, agent_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT idea_batch FROM agents WHERE id = ?",
                [agent_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// `None` while the batch is brainstorming (or unknown); once it ended,
    /// `Some(reason)` where the reason is the abandon reason, if any.
    pub fn batch_end(&self, batch_id: &str) -> Result<Option<Option<String>>> {
        let row: Option<(String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT status, summary FROM idea_batches WHERE id = ?",
                [batch_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(match row {
            Some((s, summary)) if s == "abandoned" => Some(summary),
            Some((s, _)) if s == "archived" => Some(None),
            _ => None,
        })
    }

    /// Finished batches (archived or abandoned), newest first.
    pub fn list_batches(&self, key: &ListKey, limit: u32) -> Result<Vec<IdeaBatch>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLS} FROM idea_batches b JOIN lists l ON l.id = b.list_id \
             WHERE l.project = ? AND l.branch IS ? AND b.status != 'brainstorming' \
             ORDER BY b.started_at DESC, b.rowid DESC LIMIT ?"
        ))?;
        let mut out = stmt
            .query_map(params![key.project, key.branch, limit], batch_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for b in &mut out {
            hydrate(&self.conn, b)?;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Caller, NewTodo};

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

    fn t0() -> DateTime<Utc> {
        "2026-12-10T12:00:00Z".parse().unwrap()
    }

    fn t1() -> DateTime<Utc> {
        "2026-12-10T13:00:00Z".parse().unwrap()
    }

    fn with_draft(s: &mut Store, b: &str, body: &str) {
        s.set_notes(&key(b), body, "user", t0()).unwrap();
    }

    fn add(s: &mut Store, b: &str, title: &str) -> String {
        s.add_todo(
            &key(b),
            NewTodo {
                title,
                ..NewTodo::default()
            },
            "helper",
        )
        .unwrap()
        .id
    }

    #[test]
    fn begin_snapshots_body() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "ship it");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        assert_eq!(b.body, "ship it");
        assert_eq!(b.status, BatchStatus::Brainstorming);
        assert_eq!(b.key, key("main"));
        assert!(b.finished_at.is_none());
        assert_eq!(s.active_batch(&key("main")).unwrap().unwrap().id, b.id);
        // The draft is untouched by begin.
        assert_eq!(s.get_notes(&key("main")).unwrap().body, "ship it");
    }

    #[test]
    fn begin_blank_is_invalid() {
        let (_t, mut s) = store();
        assert!(matches!(
            s.begin_batch(&key("main"), "user", t0()),
            Err(ServiceError::Invalid(m)) if m == "nothing to send"
        ));
        with_draft(&mut s, "main", "  \n\t ");
        assert!(matches!(
            s.begin_batch(&key("main"), "user", t0()),
            Err(ServiceError::Invalid(_))
        ));
    }

    #[test]
    fn second_begin_conflicts() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        s.begin_batch(&key("main"), "user", t0()).unwrap();
        assert!(matches!(
            s.begin_batch(&key("main"), "user", t1()),
            Err(ServiceError::Conflict(_))
        ));
        // Another list is independent.
        with_draft(&mut s, "other", "b");
        s.begin_batch(&key("other"), "user", t1()).unwrap();
    }

    #[test]
    fn set_notes_locked_while_brainstorming() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        s.attach_helper(&b.id, "term-1", Some("space 2 / tab 1"))
            .unwrap();
        match s.set_notes(&key("main"), "b", "user", t1()) {
            Err(ServiceError::Conflict(m)) => {
                assert_eq!(m, "ideas are being brainstormed in space 2 / tab 1")
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(s.get_notes(&key("main")).unwrap().body, "a");
        s.abandon_batch(&b.id, "closed", t1()).unwrap();
        s.set_notes(&key("main"), "b", "user", t1()).unwrap();
    }

    #[test]
    fn lock_message_falls_back_to_terminal() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        s.attach_helper(&b.id, "term-1", None).unwrap();
        assert!(matches!(
            s.set_notes(&key("main"), "b", "user", t1()),
            Err(ServiceError::Conflict(m)) if m == "ideas are being brainstormed in term-1"
        ));
    }

    #[test]
    fn finish_archives_clears_and_counts() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        let (a1, u1, au) = (
            add(&mut s, "main", "one"),
            add(&mut s, "main", "three"),
            add(&mut s, "main", "four"),
        );
        // Two added (one of them also updated), one updated: N = 3.
        s.record_batch_change(&b.id, &a1, "added").unwrap();
        s.record_batch_change(&b.id, &u1, "updated").unwrap();
        s.record_batch_change(&b.id, &au, "added").unwrap();
        s.record_batch_change(&b.id, &au, "updated").unwrap();
        let (fin, n) = s.finish_batch(&b.id, "did stuff", t1()).unwrap();
        assert_eq!(n, 3);
        assert_eq!(fin.status, BatchStatus::Archived);
        assert_eq!(fin.summary.as_deref(), Some("did stuff"));
        assert_eq!(fin.finished_at, Some(t1()));
        assert_eq!(fin.body, "a");
        let change = |id: &str| {
            fin.todos
                .iter()
                .find(|t| t.todo_id == id)
                .map(|t| t.change.clone())
        };
        assert_eq!(change(&au).as_deref(), Some("added"));
        assert_eq!(change(&u1).as_deref(), Some("updated"));
        let notes = s.get_notes(&key("main")).unwrap();
        assert_eq!(notes.body, "");
        assert_eq!(notes.updated_by.as_deref(), Some("tuido"));
        assert!(s.active_batch(&key("main")).unwrap().is_none());
        // Unlocked again, and finishing twice is invalid.
        s.set_notes(&key("main"), "next", "user", t1()).unwrap();
        assert!(matches!(
            s.finish_batch(&b.id, "again", t1()),
            Err(ServiceError::Invalid(_))
        ));
    }

    #[test]
    fn added_is_never_downgraded() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        let (x, y) = (add(&mut s, "main", "x"), add(&mut s, "main", "y"));
        s.record_batch_change(&b.id, &x, "added").unwrap();
        s.record_batch_change(&b.id, &x, "updated").unwrap();
        s.record_batch_change(&b.id, &y, "updated").unwrap();
        s.record_batch_change(&b.id, &y, "added").unwrap();
        let got = s.active_batch(&key("main")).unwrap().unwrap().todos;
        assert!(got.iter().all(|t| t.change == "added"), "{got:?}");
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn abandon_keeps_draft_text() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "keep me");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        let ab = s.abandon_batch(&b.id, "terminal closed", t1()).unwrap();
        assert_eq!(ab.status, BatchStatus::Abandoned);
        assert_eq!(ab.finished_at, Some(t1()));
        assert_eq!(s.get_notes(&key("main")).unwrap().body, "keep me");
        assert!(s.active_batch(&key("main")).unwrap().is_none());
        // A new batch can start.
        s.begin_batch(&key("main"), "user", t1()).unwrap();
    }

    #[test]
    fn list_batches_newest_first_excludes_active() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        let b1 = s.begin_batch(&key("main"), "user", t0()).unwrap();
        s.abandon_batch(&b1.id, "x", t0()).unwrap();
        let b2 = s.begin_batch(&key("main"), "user", t1()).unwrap();
        s.finish_batch(&b2.id, "s", t1()).unwrap();
        with_draft(&mut s, "main", "c");
        let active = s.begin_batch(&key("main"), "user", t1()).unwrap();
        let ids: Vec<_> = s
            .list_batches(&key("main"), 10)
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(ids, vec![b2.id.clone(), b1.id.clone()]);
        assert!(!ids.contains(&active.id));
        assert_eq!(s.list_batches(&key("main"), 1).unwrap().len(), 1);
    }

    #[test]
    fn deleted_todo_shows_title_none() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        let kept = add(&mut s, "main", "kept");
        let gone = add(&mut s, "main", "gone");
        s.record_batch_change(&b.id, &kept, "added").unwrap();
        s.record_batch_change(&b.id, &gone, "added").unwrap();
        s.delete_todo(
            &key("main"),
            &gone,
            Caller {
                actor: "helper",
                agent: None,
            },
        )
        .unwrap();
        let (fin, _) = s.finish_batch(&b.id, "s", t1()).unwrap();
        let title = |id: &str| {
            fin.todos
                .iter()
                .find(|t| t.todo_id == id)
                .map(|t| t.title.clone())
        };
        assert_eq!(title(&kept), Some(Some("kept".to_string())));
        assert_eq!(title(&gone), Some(None));
    }

    #[test]
    fn abandon_unspawned_takes_only_old_batches_without_a_helper() {
        let (_t, mut s) = store();
        with_draft(&mut s, "old", "a");
        with_draft(&mut s, "fresh", "b");
        with_draft(&mut s, "attached", "c");
        let old = s.begin_batch(&key("old"), "user", t0()).unwrap();
        let attached = s.begin_batch(&key("attached"), "user", t0()).unwrap();
        s.attach_helper(&attached.id, "t1", None).unwrap();
        let fresh = s
            .begin_batch(&key("fresh"), "user", t1() - chrono::Duration::seconds(10))
            .unwrap();
        let ended = s
            .abandon_unspawned(t1(), std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].id, old.id);
        assert_eq!(ended[0].summary.as_deref(), Some("spawn failed"));
        assert!(s.active_batch(&key("old")).unwrap().is_none());
        assert!(s.active_batch(&key("fresh")).unwrap().is_some());
        assert!(s.active_batch(&key("attached")).unwrap().is_some());
        let _ = fresh;
    }

    #[test]
    fn helper_binding_and_lookup() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        assert_eq!(s.batch_for_agent("agent-1").unwrap(), None);
        s.bind_helper_agent(&b.id, "agent-1").unwrap();
        assert_eq!(s.batch_for_agent("agent-1").unwrap(), Some(b.id.clone()));
        s.abandon_batch(&b.id, "x", t1()).unwrap();
        assert_eq!(s.batch_for_agent("agent-1").unwrap(), None);
    }

    #[test]
    fn bind_refuses_takeover_by_a_second_live_agent() {
        use crate::agents::AgentReg;
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        let k = key("main");
        for id in ["h1", "sub"] {
            let reg = AgentReg {
                id,
                key: &k,
                pid: 1,
                host_pid: 1,
                host_start: None,
                hc_terminal: None,
                idea_batch: Some(&b.id),
            };
            s.register_agent(reg, "claude", t0()).unwrap();
        }
        s.bind_helper_agent(&b.id, "h1").unwrap();
        // The helper's own sub-agent inherits TUIDO_IDEA_BATCH: refused.
        assert!(matches!(
            s.bind_helper_agent(&b.id, "sub"),
            Err(ServiceError::Invalid(_))
        ));
        assert_eq!(s.batch_for_agent("h1").unwrap(), Some(b.id.clone()));
        assert_eq!(s.batch_for_agent("sub").unwrap(), None);
        // The bound agent registering again is fine.
        s.bind_helper_agent(&b.id, "h1").unwrap();
    }

    #[test]
    fn helper_calls_refuse_a_finished_or_unknown_batch() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        s.abandon_batch(&b.id, "cancelled", t1()).unwrap();
        assert!(matches!(
            s.attach_helper(&b.id, "t1", None),
            Err(ServiceError::Invalid(_))
        ));
        assert!(matches!(
            s.bind_helper_agent(&b.id, "a1"),
            Err(ServiceError::Invalid(_))
        ));
        assert!(matches!(
            s.record_batch_change(&b.id, "x", "added"),
            Err(ServiceError::Invalid(_))
        ));
        assert!(matches!(
            s.attach_helper("nope", "t1", None),
            Err(ServiceError::NotFound(m)) if m == "batch"
        ));
        assert!(matches!(
            s.bind_helper_agent("nope", "a1"),
            Err(ServiceError::NotFound(_))
        ));
        assert!(matches!(
            s.record_batch_change("nope", "x", "added"),
            Err(ServiceError::NotFound(_))
        ));
    }

    #[test]
    fn unknown_status_is_an_error() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        // The CHECK constraint stops this normally; bypass it.
        s.conn
            .execute_batch("PRAGMA ignore_check_constraints = ON")
            .unwrap();
        s.conn
            .execute("UPDATE idea_batches SET status = 'weird'", [])
            .unwrap();
        assert!(s.list_batches(&key("main"), 5).is_err());
        assert!(get_batch(&s.conn, &b.id).is_err());
    }

    #[test]
    fn empty_where_falls_back_to_the_terminal() {
        let (_t, mut s) = store();
        with_draft(&mut s, "main", "a");
        let b = s.begin_batch(&key("main"), "user", t0()).unwrap();
        s.attach_helper(&b.id, "term-1", Some("")).unwrap();
        assert!(matches!(
            s.set_notes(&key("main"), "b", "user", t1()),
            Err(ServiceError::Conflict(m)) if m == "ideas are being brainstormed in term-1"
        ));
    }
}
