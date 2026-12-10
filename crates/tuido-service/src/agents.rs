//! Agents, claims and nudges: storage for the agent registry (plan D).

use chrono::{DateTime, Local, Utc};
use rusqlite::{OptionalExtension, Row, params};
use tuido_core::model::{Agent, ListKey, Todo, new_id};

use crate::ServiceError;
use crate::herdr::TerminalInfo;
use crate::resources::{Grant, grant_free_in, grant_text, log_resource};
use crate::store::{Caller, Store, find_list, get_todo, hydrate, log, log_at, require_list};

type Result<T> = std::result::Result<T, ServiceError>;

pub(crate) const AGENT_COLS: &str = "id, actor, project, branch, pid, host_pid, hc_terminal, hc_space, \
                          hc_tab, hc_where, hc_state, registered_at, last_seen, gone_at, idea_batch";

/// What an agent tells the service when it registers.
#[derive(Debug, Clone, Copy)]
pub struct AgentReg<'a> {
    pub id: &'a str,
    pub key: &'a ListKey,
    pub pid: u32,
    pub host_pid: u32,
    pub host_start: Option<&'a str>,
    pub hc_terminal: Option<&'a str>,
    pub idea_batch: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeartbeatOutcome {
    Alive,
    Unknown,
    /// The agent had been marked gone; it is live again. `released` holds the
    /// notices recorded when its claims were released.
    Returned {
        released: Vec<String>,
    },
}

/// What `mark_gone` released.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Released {
    /// Lists whose data changed (the agent's own list and any claimed todo's).
    pub keys: Vec<ListKey>,
    /// (list, todo id, title) for each released claim.
    pub claims: Vec<(ListKey, String, String)>,
    /// Resources whose hold was released, in acquire order.
    pub holds: Vec<String>,
    /// Resources whose queue the agent left.
    pub queues: Vec<String>,
    /// Queued holders given the freed slots; nudge them with `notify_grants`
    /// once the store lock is released.
    pub grants: Vec<Grant>,
    /// Lists whose brainstorming batch was abandoned because its helper
    /// agent went away.
    pub abandoned: Vec<(ListKey, String)>,
}

/// What the liveness GC needs about a live agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHost {
    pub id: String,
    pub host_pid: u32,
    pub host_start: Option<String>,
    pub last_seen: DateTime<Utc>,
}

/// What `begin_nudge` took for one send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NudgeBatch {
    pub terminal: String,
    pub key: ListKey,
    /// `hc_state` and `idle_since` before the sentinel, for `end_nudge_unsent`.
    pub prev_state: Option<String>,
    pub prev_idle_since: Option<DateTime<Utc>>,
    /// (nudge id, text), oldest first, already marked delivered.
    pub nudges: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy)]
pub enum NudgeTarget<'a> {
    Agent(&'a str),
    List(&'a ListKey),
}

pub(crate) fn agent_from_row(r: &Row<'_>) -> rusqlite::Result<Agent> {
    Ok(Agent {
        id: r.get(0)?,
        actor: r.get(1)?,
        key: ListKey {
            project: r.get(2)?,
            branch: r.get(3)?,
        },
        pid: r.get(4)?,
        host_pid: r.get(5)?,
        hc_terminal: r.get(6)?,
        hc_space: r.get(7)?,
        hc_tab: r.get(8)?,
        hc_where: r.get(9)?,
        hc_state: r.get(10)?,
        registered_at: r.get(11)?,
        last_seen: r.get(12)?,
        gone_at: r.get(13)?,
        idea_batch: r.get(14)?,
    })
}

pub(crate) fn get_agent(conn: &rusqlite::Connection, id: &str) -> Result<Option<Agent>> {
    Ok(conn
        .query_row(
            &format!("SELECT {AGENT_COLS} FROM agents WHERE id = ?"),
            [id],
            agent_from_row,
        )
        .optional()?)
}

/// The agent holding the claim on `todo_id`, and when it claimed.
pub(crate) fn claim_of(
    conn: &rusqlite::Connection,
    todo_id: &str,
) -> Result<Option<(Agent, DateTime<Utc>)>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {AGENT_COLS}, c.claimed_at FROM claims c \
                 JOIN agents a ON a.id = c.agent_id WHERE c.todo_id = ?"
            ),
            [todo_id],
            |r| Ok((agent_from_row(r)?, r.get(15)?)),
        )
        .optional()?)
}

/// Refuse when `todo_id` is claimed by an agent other than the caller's.
/// A caller with no agent (CLI/TUI) is the user and is never refused.
pub(crate) fn check_claim(
    conn: &rusqlite::Connection,
    todo_id: &str,
    caller: Caller<'_>,
) -> Result<()> {
    let Some(me) = caller.agent else {
        return Ok(());
    };
    match claim_of(conn, todo_id)? {
        Some((owner, since)) if owner.id != me => Err(ServiceError::Conflict(format!(
            "claimed by {} since {}",
            owner.label(),
            since.with_timezone(&Local).format("%H:%M")
        ))),
        _ => Ok(()),
    }
}

/// Like `check_claim`, but for `todo_id` and every descendant: deleting an
/// ancestor would destroy another agent's claimed work.
pub(crate) fn check_claim_subtree(
    conn: &rusqlite::Connection,
    todo_id: &str,
    caller: Caller<'_>,
) -> Result<()> {
    let Some(me) = caller.agent else {
        return Ok(());
    };
    let ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "WITH RECURSIVE sub(id) AS (SELECT ?1 UNION ALL \
               SELECT t.id FROM todos t JOIN sub ON t.parent_id = sub.id) \
             SELECT c.todo_id FROM claims c JOIN sub ON sub.id = c.todo_id \
             WHERE c.agent_id <> ?2 ORDER BY c.claimed_at, c.todo_id",
        )?;
        stmt.query_map(params![todo_id, me], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    };
    match ids.first() {
        Some(id) => check_claim(conn, id, caller),
        None => Ok(()),
    }
}

impl Store {
    /// Drop the claim on `id`, leaving its status alone. No claim: no change.
    pub fn unclaim(&mut self, key: &ListKey, id: &str, actor: &str) -> Result<Todo> {
        let list = require_list(&self.conn, key)?;
        let mut todo = get_todo(&self.conn, &list.id, id)?;
        let tx = self.conn.transaction()?;
        if let Some((owner, _)) = claim_of(&tx, id)? {
            tx.execute("DELETE FROM claims WHERE todo_id = ?", [id])?;
            log(
                &tx,
                &list.id,
                Some(id),
                actor,
                "unclaimed",
                format!("unclaimed \"{}\" (was {})", todo.title, owner.label()),
            )?;
        }
        tx.commit()?;
        hydrate(&self.conn, std::slice::from_mut(&mut todo))?;
        Ok(todo)
    }

    /// Register (or re-register) an agent. Upsert; clears `gone_at`.
    pub fn register_agent(
        &mut self,
        reg: AgentReg<'_>,
        actor: &str,
        now: DateTime<Utc>,
    ) -> Result<Agent> {
        // `user` is the CLI/TUI holder of resources; an agent can't be it.
        if reg.id == crate::resources::USER {
            return Err(ServiceError::Invalid(
                "agent id \"user\" is reserved".into(),
            ));
        }
        let tx = self.conn.transaction()?;
        let list_id = find_list(&tx, reg.key)?.map(|l| l.id);
        tx.execute(
            "INSERT INTO agents (id, actor, list_id, project, branch, pid, host_pid, host_start, \
                                 hc_terminal, idea_batch, registered_at, last_seen, gone_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, NULL) \
             ON CONFLICT(id) DO UPDATE SET actor = ?2, list_id = ?3, project = ?4, branch = ?5, \
               pid = ?6, host_pid = ?7, host_start = ?8, hc_terminal = ?9, idea_batch = ?10, \
               last_seen = ?11, gone_at = NULL",
            params![
                reg.id,
                actor,
                list_id,
                reg.key.project,
                reg.key.branch,
                reg.pid,
                reg.host_pid,
                reg.host_start,
                reg.hc_terminal,
                reg.idea_batch,
                now
            ],
        )?;
        let agent = get_agent(&tx, reg.id)?
            .ok_or_else(|| ServiceError::NotFound(format!("agent {}", reg.id)))?;
        tx.commit()?;
        Ok(agent)
    }

    pub fn set_agent_hc(&mut self, id: &str, info: &TerminalInfo) -> Result<()> {
        self.conn.execute(
            "UPDATE agents SET hc_space = ?, hc_tab = ?, hc_where = ?, hc_state = ? WHERE id = ?",
            params![info.space, info.tab, info.r#where, info.stored_state(), id],
        )?;
        Ok(())
    }

    /// A heartbeat: a gone agent comes back and its release notices are
    /// handed over (marked delivered) in `Returned`. Leaves the agent's
    /// actor alone: only `register_agent` sets it.
    pub fn heartbeat(&mut self, id: &str, now: DateTime<Utc>) -> Result<HeartbeatOutcome> {
        self.heartbeat_inner(id, now, true)
    }

    /// Like `heartbeat`, but a returning agent's release notices stay pending
    /// (`Returned { released }` is empty), for a successful reply's notices.
    pub fn revive(&mut self, id: &str, now: DateTime<Utc>) -> Result<HeartbeatOutcome> {
        self.heartbeat_inner(id, now, false)
    }

    fn heartbeat_inner(
        &mut self,
        id: &str,
        now: DateTime<Utc>,
        consume: bool,
    ) -> Result<HeartbeatOutcome> {
        let tx = self.conn.transaction()?;
        let live = tx.execute(
            "UPDATE agents SET last_seen = ? WHERE id = ? AND gone_at IS NULL",
            params![now, id],
        )?;
        if live > 0 {
            tx.commit()?;
            return Ok(HeartbeatOutcome::Alive);
        }
        let Some(agent) = get_agent(&tx, id)? else {
            return Ok(HeartbeatOutcome::Unknown);
        };
        // Gone: the release notices were stored at `gone_at`; hand them over
        // now (marking them delivered) and bring the agent back.
        let mut released = Vec::new();
        if let (Some(gone_at), true) = (agent.gone_at, consume) {
            let mut stmt = tx.prepare(
                "SELECT id, text FROM nudges WHERE agent_id = ? AND delivered_at IS NULL \
                 AND created_at = ? ORDER BY created_at, id",
            )?;
            let rows: Vec<(String, String)> = stmt
                .query_map(params![id, gone_at], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            drop(stmt);
            for (nid, text) in rows {
                tx.execute(
                    "UPDATE nudges SET delivered_at = ?, delivered_to = ? WHERE id = ?",
                    params![now, id, nid],
                )?;
                released.push(text);
            }
        }
        tx.execute(
            "UPDATE agents SET gone_at = NULL, last_seen = ? WHERE id = ?",
            params![now, id],
        )?;
        tx.commit()?;
        Ok(HeartbeatOutcome::Returned { released })
    }

    pub fn deregister_agent(&mut self, id: &str, now: DateTime<Utc>) -> Result<Released> {
        self.mark_gone(id, "deregistered", now)
    }

    /// Mark an agent gone and release its claims and resource holds (and take
    /// it out of resource queues), handing freed slots to the next in line,
    /// all in one transaction. Unknown or already-gone agents release nothing.
    pub fn mark_gone(&mut self, id: &str, reason: &str, now: DateTime<Utc>) -> Result<Released> {
        let tx = self.conn.transaction()?;
        let mut out = Released::default();
        let Some(agent) = get_agent(&tx, id)?.filter(|a| a.gone_at.is_none()) else {
            return Ok(out);
        };
        let label = agent.label();
        out.keys.push(agent.key.clone());

        let claimed: Vec<(String, String, String, String, Option<String>)> = {
            let mut stmt = tx.prepare(
                "SELECT t.id, t.title, t.list_id, l.project, l.branch FROM claims c \
                 JOIN todos t ON t.id = c.todo_id JOIN lists l ON l.id = t.list_id \
                 WHERE c.agent_id = ? ORDER BY c.claimed_at, t.id",
            )?;
            stmt.query_map([id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        for (todo_id, title, list_id, project, branch) in claimed {
            let key = ListKey { project, branch };
            tx.execute("DELETE FROM claims WHERE todo_id = ?", [&todo_id])?;
            tx.execute(
                "UPDATE todos SET status = 'pending', updated_at = ?, updated_by = 'tuido' \
                 WHERE id = ? AND status = 'in_progress'",
                params![now, todo_id],
            )?;
            log_at(
                &tx,
                &list_id,
                Some(&todo_id),
                "tuido",
                "claim_released",
                format!("claim released: {label} {reason}"),
                now,
            )?;
            if !out.keys.contains(&key) {
                out.keys.push(key.clone());
            }
            out.claims.push((key, todo_id, title));
        }
        release_resources(&tx, id, &label, reason, now, &mut out)?;
        if let Some((key, batch)) = crate::ideas::abandon_for_agent(&tx, id, "helper gone", now)? {
            tracing::info!(agent = %id, "idea batch abandoned: helper gone");
            out.abandoned.push((key, batch));
        }
        if let Some(text) = release_notice(reason, &out) {
            tx.execute(
                "INSERT INTO nudges (id, agent_id, text, created_at) VALUES (?, ?, ?, ?)",
                params![new_id(), id, text, now],
            )?;
        }
        tx.execute(
            "UPDATE agents SET gone_at = ? WHERE id = ?",
            params![now, id],
        )?;
        tx.commit()?;
        Ok(out)
    }

    /// Live agents, optionally only those on `key`, oldest registration first.
    pub fn list_agents(&self, key: Option<&ListKey>) -> Result<Vec<Agent>> {
        let all = self.live_agents()?;
        Ok(match key {
            Some(k) => all.into_iter().filter(|a| &a.key == k).collect(),
            None => all,
        })
    }

    pub fn live_agents(&self) -> Result<Vec<Agent>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {AGENT_COLS} FROM agents WHERE gone_at IS NULL ORDER BY registered_at, id"
        ))?;
        Ok(stmt
            .query_map([], agent_from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Host process facts of every live agent.
    pub fn agent_hosts(&self) -> Result<Vec<AgentHost>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, host_pid, host_start, last_seen FROM agents WHERE gone_at IS NULL \
             ORDER BY registered_at, id",
        )?;
        Ok(stmt
            .query_map([], |r| {
                Ok(AgentHost {
                    id: r.get(0)?,
                    host_pid: r.get(1)?,
                    host_start: r.get(2)?,
                    last_seen: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// One todo of `key`'s list, with its blockers.
    pub fn get_todo_by_id(&self, key: &ListKey, id: &str) -> Result<Todo> {
        let list = require_list(&self.conn, key)?;
        let mut todos = vec![get_todo(&self.conn, &list.id, id)?];
        hydrate(&self.conn, &mut todos)?;
        Ok(todos.remove(0))
    }

    /// Ids of live agents last seen before `cutoff`.
    pub fn stale_agents(&self, cutoff: DateTime<Utc>) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM agents WHERE gone_at IS NULL AND last_seen < ? ORDER BY last_seen, id",
        )?;
        Ok(stmt
            .query_map([cutoff], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Refresh every live agent (the suspend rule: nobody is stale after a sleep).
    pub fn touch_all(&mut self, now: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "UPDATE agents SET last_seen = ? WHERE gone_at IS NULL",
            [now],
        )?;
        Ok(())
    }

    /// Refresh the live agents in `ids` (the first GC tick after a start).
    pub fn touch_agents(&mut self, ids: &[String], now: DateTime<Utc>) -> Result<()> {
        let tx = self.conn.transaction()?;
        for id in ids {
            tx.execute(
                "UPDATE agents SET last_seen = ? WHERE id = ? AND gone_at IS NULL",
                params![now, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Delete agents gone before `before`, with their nudges and any claims
    /// they still hold (`mark_gone` released them, and a gone agent can't
    /// claim, so normally none), plus list-level nudges delivered before
    /// `before`. Returns how many agents.
    pub fn prune_gone(&mut self, before: DateTime<Utc>) -> Result<usize> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM claims WHERE agent_id IN \
             (SELECT id FROM agents WHERE gone_at IS NOT NULL AND gone_at < ?)",
            [before],
        )?;
        tx.execute(
            "DELETE FROM nudges WHERE agent_id IS NULL AND delivered_at IS NOT NULL \
             AND delivered_at < ?",
            [before],
        )?;
        tx.execute(
            "DELETE FROM nudges WHERE agent_id IN \
             (SELECT id FROM agents WHERE gone_at IS NOT NULL AND gone_at < ?)",
            [before],
        )?;
        let n = tx.execute(
            "DELETE FROM agents WHERE gone_at IS NOT NULL AND gone_at < ?",
            [before],
        )?;
        tx.commit()?;
        Ok(n)
    }

    pub fn add_nudge(
        &mut self,
        target: NudgeTarget<'_>,
        text: &str,
        now: DateTime<Utc>,
    ) -> Result<String> {
        let id = new_id();
        match target {
            NudgeTarget::Agent(agent_id) => self.conn.execute(
                "INSERT INTO nudges (id, agent_id, text, created_at) VALUES (?, ?, ?, ?)",
                params![id, agent_id, text, now],
            )?,
            NudgeTarget::List(key) => self.conn.execute(
                "INSERT INTO nudges (id, project, branch, text, created_at) VALUES (?, ?, ?, ?, ?)",
                params![id, key.project, key.branch, text, now],
            )?,
        };
        Ok(id)
    }

    /// Undelivered nudges for `agent_id`: its own, plus its list's unless it is a
    /// helper (list-level nudges go to non-helper agents only). Oldest first.
    pub fn pending_nudges_for(&self, agent_id: &str) -> Result<Vec<(String, String)>> {
        pending_nudges(&self.conn, agent_id)
    }

    /// Mark a nudge delivered. True only for the call that delivered it.
    pub fn deliver_nudge(
        &mut self,
        nudge_id: &str,
        agent_id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE nudges SET delivered_at = ?, delivered_to = ? \
             WHERE id = ? AND delivered_at IS NULL",
            params![now, agent_id, nudge_id],
        )?;
        Ok(n > 0)
    }
}

/// Undelivered nudges for `agent_id` (see `Store::pending_nudges_for`).
fn pending_nudges(conn: &rusqlite::Connection, agent_id: &str) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT n.id, n.text FROM nudges n, agents a \
         WHERE a.id = ?1 AND n.delivered_at IS NULL \
           AND (n.agent_id = a.id OR (n.agent_id IS NULL AND a.idea_batch IS NULL \
                                      AND n.project = a.project AND n.branch IS a.branch)) \
         ORDER BY n.created_at, n.id",
    )?;
    Ok(stmt
        .query_map([agent_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Drop `id`'s resource holds and queue entries (into `out`), and its
/// undelivered grant nudges for the holds, then give each affected
/// resource's free slots to its queue head (`out.grants`).
fn release_resources(
    conn: &rusqlite::Connection,
    id: &str,
    label: &str,
    reason: &str,
    now: DateTime<Utc>,
    out: &mut Released,
) -> Result<()> {
    let names = |sql: &str| -> Result<Vec<String>> {
        Ok(conn
            .prepare(sql)?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    };
    out.holds =
        names("SELECT name FROM resource_holds WHERE holder = ? ORDER BY acquired_at, name")?;
    out.queues = names("SELECT name FROM resource_queue WHERE holder = ? ORDER BY seq, name")?;
    for name in &out.holds {
        conn.execute(
            "DELETE FROM resource_holds WHERE name = ? AND holder = ?",
            params![name, id],
        )?;
        let summary = format!("released {label}'s hold on \"{name}\" ({reason})");
        log_resource(conn, name, "tuido", "released", summary, now)?;
        // A "yours now" it hasn't seen would be stale if it returns.
        conn.execute(
            "DELETE FROM nudges WHERE agent_id = ? AND delivered_at IS NULL AND text = ?",
            params![id, grant_text(name)],
        )?;
    }
    for name in &out.queues {
        conn.execute(
            "DELETE FROM resource_queue WHERE name = ? AND holder = ?",
            params![name, id],
        )?;
        let summary = format!("took {label} out of the queue for \"{name}\" ({reason})");
        log_resource(conn, name, "tuido", "released", summary, now)?;
    }
    for name in out.holds.iter().chain(&out.queues) {
        out.grants.extend(grant_free_in(conn, name, now)?);
    }
    Ok(())
}

/// The notice for an agent whose claims or holds were just released:
/// `tuido: released (<reason>): claim on "a", hold on "pi"; …`, naming at
/// most three, then "and N more". `None` when nothing was released.
fn release_notice(reason: &str, rel: &Released) -> Option<String> {
    const SHOWN: usize = 3;
    let items: Vec<String> = rel
        .claims
        .iter()
        .map(|c| format!("claim on \"{}\"", c.2))
        .chain(rel.holds.iter().map(|n| format!("hold on \"{n}\"")))
        .collect();
    if items.is_empty() {
        return None;
    }
    let mut list = items[..items.len().min(SHOWN)].join(", ");
    if items.len() > SHOWN {
        list.push_str(&format!(" and {} more", items.len() - SHOWN));
    }
    let again = match (rel.claims.is_empty(), rel.holds.is_empty()) {
        (false, false) => "claim and acquire again",
        (false, true) => "claim again",
        _ => "acquire again",
    };
    Some(format!(
        "tuido: released ({reason}): {list}; {again} before resuming"
    ))
}

/// The `hc_state` sentinel for "a nudge was typed; hc hasn't reported the
/// turn yet". Not idle, so nothing else types; clients show it as working.
pub const NUDGED: &str = "nudged";

/// `hc_state` values that mean the agent is idle (apps differ).
pub fn is_idle_state(s: &str) -> bool {
    matches!(s, "idle" | "done")
}

/// Whether a live (not gone) agent `id` exists.
pub(crate) fn agent_live(conn: &rusqlite::Connection, id: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM agents WHERE id = ? AND gone_at IS NULL",
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

impl Store {
    /// One agent, live or gone.
    pub fn agent(&self, id: &str) -> Result<Option<Agent>> {
        get_agent(&self.conn, id)
    }

    /// Agents on `key`, oldest registration first; `all` includes gone ones.
    pub fn agents_on(&self, key: &ListKey, all: bool) -> Result<Vec<Agent>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {AGENT_COLS} FROM agents WHERE project = ?1 AND branch IS ?2 \
             AND (?3 OR gone_at IS NULL) ORDER BY registered_at, id"
        ))?;
        Ok(stmt
            .query_map(params![key.project, key.branch, all], agent_from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Live agents running in terminal `t`.
    pub fn agents_on_terminal(&self, t: &str) -> Result<Vec<Agent>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {AGENT_COLS} FROM agents WHERE hc_terminal = ? AND gone_at IS NULL \
             ORDER BY registered_at, id"
        ))?;
        Ok(stmt
            .query_map([t], agent_from_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Take `id`'s pending nudges for one send, atomically with the idle
    /// check: only for a live agent on a terminal whose `hc_state` is idle.
    /// The nudges are marked delivered and the agent gets the `nudged`
    /// sentinel (send time in `idle_since`), so nothing else types to it
    /// until hc reports the turn. `None`: not idle, or nothing to send.
    pub fn begin_nudge(&mut self, id: &str, now: DateTime<Utc>) -> Result<Option<NudgeBatch>> {
        let tx = self.conn.transaction()?;
        let Some(a) = get_agent(&tx, id)?
            .filter(|a| a.gone_at.is_none() && a.hc_state.as_deref().is_some_and(is_idle_state))
        else {
            return Ok(None);
        };
        let Some(terminal) = a.hc_terminal else {
            return Ok(None);
        };
        let prev_idle_since: Option<DateTime<Utc>> =
            tx.query_row("SELECT idle_since FROM agents WHERE id = ?", [id], |r| {
                r.get(0)
            })?;
        let nudges = pending_nudges(&tx, id)?;
        if nudges.is_empty() {
            return Ok(None);
        }
        for (nid, _) in &nudges {
            tx.execute(
                "UPDATE nudges SET delivered_at = ?, delivered_to = ? WHERE id = ?",
                params![now, id, nid],
            )?;
        }
        tx.execute(
            "UPDATE agents SET hc_state = ?, idle_since = ? WHERE id = ?",
            params![NUDGED, now, id],
        )?;
        tx.commit()?;
        Ok(Some(NudgeBatch {
            terminal,
            key: a.key,
            prev_state: a.hc_state,
            prev_idle_since,
            nudges,
        }))
    }

    /// Undo `begin_nudge`'s sentinel after a send that didn't happen. Only
    /// while the sentinel is still there: a newer hc reading wins.
    pub fn end_nudge_unsent(
        &mut self,
        id: &str,
        prev_state: Option<&str>,
        prev_idle_since: Option<DateTime<Utc>>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE agents SET hc_state = ?, idle_since = ? WHERE id = ? AND hc_state = ?",
            params![prev_state, prev_idle_since, id, NUDGED],
        )?;
        Ok(())
    }

    /// When the agent last turned idle (or, while `nudged`, when it was typed to).
    pub fn idle_since(&self, id: &str) -> Result<Option<DateTime<Utc>>> {
        Ok(self
            .conn
            .query_row("SELECT idle_since FROM agents WHERE id = ?", [id], |r| {
                r.get(0)
            })
            .optional()?
            .flatten())
    }

    /// Record when the agent last turned idle.
    pub fn set_idle_since(&mut self, id: &str, at: DateTime<Utc>) -> Result<()> {
        self.conn.execute(
            "UPDATE agents SET idle_since = ? WHERE id = ?",
            params![at, id],
        )?;
        Ok(())
    }

    /// Ids of live, non-helper agents on `key` with a terminal whose
    /// `hc_state` is idle, longest idle first.
    pub fn idle_agents_on(&self, key: &ListKey) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM agents WHERE project = ?1 AND branch IS ?2 AND gone_at IS NULL \
             AND idea_batch IS NULL AND hc_terminal IS NOT NULL \
             AND hc_state IN ('idle', 'done') \
             ORDER BY idle_since IS NULL, idle_since, registered_at, id",
        )?;
        Ok(stmt
            .query_map(params![key.project, key.branch], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Undo `deliver_nudge`: the nudge is pending again.
    pub fn undeliver_nudge(&mut self, id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE nudges SET delivered_at = NULL, delivered_to = NULL WHERE id = ?",
            [id],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use rusqlite::Connection;
    use tuido_core::model::Status;

    use crate::store::NewTodo;

    fn key(b: &str) -> ListKey {
        ListKey {
            project: "/r/.git".into(),
            branch: Some(b.into()),
        }
    }

    fn t0() -> DateTime<Utc> {
        "2026-12-09T12:00:00Z".parse().unwrap()
    }

    fn store() -> (tempfile::TempDir, Store) {
        let t = tempfile::tempdir().unwrap();
        let s = Store::open(&t.path().join("tuido.db")).unwrap();
        (t, s)
    }

    fn reg<'a>(id: &'a str, k: &'a ListKey) -> AgentReg<'a> {
        AgentReg {
            id,
            key: k,
            pid: 10,
            host_pid: 9,
            host_start: None,
            hc_terminal: None,
            idea_batch: None,
        }
    }

    /// A todo in `in_progress`, claimed by `agent` (claims API is a later task).
    fn claimed(s: &mut Store, k: &ListKey, title: &str, agent: &str, now: DateTime<Utc>) -> String {
        let todo = s
            .add_todo(
                k,
                NewTodo {
                    title,
                    ..Default::default()
                },
                "u",
            )
            .unwrap();
        s.conn
            .execute(
                "UPDATE todos SET status = 'in_progress' WHERE id = ?",
                [&todo.id],
            )
            .unwrap();
        s.conn
            .execute(
                "INSERT INTO claims (todo_id, agent_id, claimed_at) VALUES (?, ?, ?)",
                params![todo.id, agent, now],
            )
            .unwrap();
        todo.id
    }

    #[test]
    fn register_then_list_shows_agent_on_key() {
        let (_t, mut s) = store();
        let (k1, k2) = (key("a"), key("b"));
        let a = s.register_agent(reg("a1", &k1), "claude", t0()).unwrap();
        assert_eq!(a.key, k1);
        assert_eq!(a.actor, "claude");
        s.register_agent(reg("a2", &k2), "claude", t0()).unwrap();
        let on_k1 = s.list_agents(Some(&k1)).unwrap();
        assert_eq!(on_k1.len(), 1);
        assert_eq!(on_k1[0].id, "a1");
        assert_eq!(s.list_agents(None).unwrap().len(), 2);
    }

    #[test]
    fn register_is_upsert_and_revives() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "claude", t0()).unwrap();
        s.mark_gone("a1", "timed out", t0()).unwrap();
        assert!(s.list_agents(None).unwrap().is_empty());
        let later = t0() + Duration::minutes(1);
        let a = s.register_agent(reg("a1", &k), "claude", later).unwrap();
        assert_eq!(a.gone_at, None);
        assert_eq!(a.last_seen, later);
        assert_eq!(s.list_agents(None).unwrap().len(), 1);
    }

    #[test]
    fn heartbeat_unknown_agent() {
        let (_t, mut s) = store();
        assert_eq!(
            s.heartbeat("nope", t0()).unwrap(),
            HeartbeatOutcome::Unknown
        );
    }

    #[test]
    fn heartbeat_alive_refreshes_last_seen() {
        let (_t, mut s) = store();
        s.register_agent(reg("a1", &key("a")), "c", t0()).unwrap();
        let later = t0() + Duration::seconds(60);
        assert_eq!(s.heartbeat("a1", later).unwrap(), HeartbeatOutcome::Alive);
        assert_eq!(s.live_agents().unwrap()[0].last_seen, later);
    }

    #[test]
    fn heartbeat_after_gone_returns_released_notice() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "claude", t0()).unwrap();
        claimed(&mut s, &k, "Fix the parser", "a1", t0());
        s.mark_gone("a1", "timed out", t0() + Duration::minutes(6))
            .unwrap();
        let back = t0() + Duration::minutes(7);
        match s.heartbeat("a1", back).unwrap() {
            HeartbeatOutcome::Returned { released } => {
                assert_eq!(released.len(), 1);
                assert!(released[0].starts_with("tuido: "));
                assert!(released[0].contains("Fix the parser"));
            }
            other => panic!("expected Returned, got {other:?}"),
        }
        assert_eq!(s.list_agents(Some(&k)).unwrap().len(), 1);
        // delivered through the heartbeat, so not offered again
        assert!(s.pending_nudges_for("a1").unwrap().is_empty());
        assert_eq!(s.heartbeat("a1", back).unwrap(), HeartbeatOutcome::Alive);
    }

    #[test]
    fn mark_gone_releases_claims_to_pending() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "claude", t0()).unwrap();
        let id = claimed(&mut s, &k, "Fix the parser", "a1", t0());
        let rel = s.mark_gone("a1", "timed out", t0()).unwrap();
        assert_eq!(
            rel.claims,
            vec![(k.clone(), id.clone(), "Fix the parser".into())]
        );
        assert_eq!(rel.keys, vec![k.clone()]);
        let (_, todos) = s.get_list(&k).unwrap();
        assert_eq!(todos[0].status, Status::Pending);
        let n: i64 = s
            .conn
            .query_row("SELECT count(*) FROM claims", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        let acts = s.activity(&k, 10).unwrap();
        assert!(
            acts.iter()
                .any(|a| a.actor == "tuido" && a.summary == "claim released: claude timed out"),
            "{acts:?}"
        );
        // already gone: nothing more to release
        assert_eq!(
            s.mark_gone("a1", "timed out", t0()).unwrap(),
            Released::default()
        );
    }

    fn nudge_text(s: &Store, agent: &str) -> String {
        s.conn
            .query_row("SELECT text FROM nudges WHERE agent_id = ?", [agent], |r| {
                r.get(0)
            })
            .unwrap()
    }

    #[test]
    fn mark_gone_notice_names_the_reason() {
        for reason in ["deregistered", "timed out", "exited", "terminal ended"] {
            let (_t, mut s) = store();
            let k = key("a");
            s.register_agent(reg("a1", &k), "claude", t0()).unwrap();
            claimed(&mut s, &k, "Fix the parser", "a1", t0());
            claimed(&mut s, &k, "Other", "a1", t0());
            s.mark_gone("a1", reason, t0()).unwrap();
            assert_eq!(
                nudge_text(&s, "a1"),
                format!(
                    "tuido: released ({reason}): claim on \"Fix the parser\", claim on \"Other\"; claim again before resuming"
                )
            );
        }
    }

    #[test]
    fn mark_gone_notice_lists_at_most_three_titles() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "claude", t0()).unwrap();
        for (i, title) in ["One", "Two", "Three", "Four", "Five"].iter().enumerate() {
            claimed(&mut s, &k, title, "a1", t0() + Duration::seconds(i as i64));
        }
        s.mark_gone("a1", "timed out", t0() + Duration::minutes(1))
            .unwrap();
        assert_eq!(
            nudge_text(&s, "a1"),
            "tuido: released (timed out): claim on \"One\", claim on \"Two\", claim on \"Three\" and 2 more; claim again before resuming"
        );
    }

    fn holds(s: &Store, name: &str) -> Vec<String> {
        s.list_resources()
            .unwrap()
            .into_iter()
            .find(|r| r.name == name)
            .unwrap()
            .holders
            .into_iter()
            .map(|h| h.holder)
            .collect()
    }

    fn queue(s: &Store, name: &str) -> Vec<String> {
        s.list_resources()
            .unwrap()
            .into_iter()
            .find(|r| r.name == name)
            .unwrap()
            .queue
            .into_iter()
            .map(|h| h.holder)
            .collect()
    }

    #[test]
    fn timed_out_notice_lists_holds() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "claude", t0()).unwrap();
        claimed(&mut s, &k, "Fix the parser", "a1", t0());
        s.define_resource("pi", None, None, "u", t0()).unwrap();
        s.define_resource("gpu", None, None, "u", t0()).unwrap();
        s.acquire("pi", "a1", Some("flash it"), t0()).unwrap();
        s.acquire("gpu", "user", None, t0()).unwrap();
        // Waiting for gpu: leaves the queue, but that's no hold.
        s.acquire("gpu", "a1", None, t0()).unwrap();
        let rel = s.mark_gone("a1", "timed out", t0()).unwrap();
        assert_eq!(rel.holds, ["pi"]);
        assert_eq!(rel.queues, ["gpu"]);
        assert!(rel.grants.is_empty());
        assert_eq!(
            nudge_text(&s, "a1"),
            "tuido: released (timed out): claim on \"Fix the parser\", hold on \"pi\"; \
             claim and acquire again before resuming"
        );
        assert!(holds(&s, "pi").is_empty());
        assert_eq!(holds(&s, "gpu"), ["user"]);
        assert!(queue(&s, "gpu").is_empty());
        let acts = s.resource_activity(10).unwrap();
        assert!(
            acts.iter().any(|a| a.name == "pi"
                && a.actor == "tuido"
                && a.action == "released"
                && a.summary == "released claude's hold on \"pi\" (timed out)"),
            "{acts:?}"
        );
    }

    #[test]
    fn notice_for_holds_alone() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "claude", t0()).unwrap();
        s.define_resource("pi", None, None, "u", t0()).unwrap();
        s.acquire("pi", "a1", None, t0()).unwrap();
        s.mark_gone("a1", "exited", t0()).unwrap();
        assert_eq!(
            nudge_text(&s, "a1"),
            "tuido: released (exited): hold on \"pi\"; acquire again before resuming"
        );
    }

    #[test]
    fn mark_gone_drops_undelivered_grant_nudges_for_released_holds() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "claude", t0()).unwrap();
        s.define_resource("pi", None, None, "u", t0()).unwrap();
        s.acquire("pi", "a1", None, t0()).unwrap();
        for text in ["tuido: resource \"pi\" is yours now", "tuido: other"] {
            s.add_nudge(NudgeTarget::Agent("a1"), text, t0()).unwrap();
        }
        s.mark_gone("a1", "exited", t0() + Duration::seconds(1))
            .unwrap();
        let texts: Vec<String> = s
            .pending_nudges_for("a1")
            .unwrap()
            .into_iter()
            .map(|n| n.1)
            .collect();
        assert_eq!(
            texts,
            [
                "tuido: other",
                "tuido: released (exited): hold on \"pi\"; acquire again before resuming"
            ]
        );
    }

    #[test]
    fn gone_holder_grants_next_skipping_gone() {
        let (_t, mut s) = store();
        let k = key("a");
        for id in ["a", "b", "c"] {
            s.register_agent(reg(id, &k), "claude", t0()).unwrap();
        }
        s.define_resource("pi", None, None, "u", t0()).unwrap();
        s.acquire("pi", "a", None, t0()).unwrap();
        s.acquire("pi", "b", None, t0()).unwrap();
        s.acquire("pi", "c", None, t0()).unwrap();
        // b goes first: it leaves the queue, and a still holds.
        let rel = s.mark_gone("b", "timed out", t0()).unwrap();
        assert!(rel.holds.is_empty() && rel.grants.is_empty());
        assert_eq!(rel.queues, ["pi"]);
        assert_eq!(queue(&s, "pi"), ["c"]);
        // b had no claims or holds: no notice for it.
        let n: i64 = s
            .conn
            .query_row(
                "SELECT count(*) FROM nudges WHERE agent_id = 'b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0);
        let rel = s.mark_gone("a", "timed out", t0()).unwrap();
        assert_eq!(rel.holds, ["pi"]);
        assert_eq!(
            rel.grants,
            [crate::resources::Grant {
                name: "pi".into(),
                holder: "c".into()
            }]
        );
        assert_eq!(holds(&s, "pi"), ["c"]);
        assert!(queue(&s, "pi").is_empty());
    }

    #[test]
    fn prune_gone_ignores_resource_tables() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "claude", t0()).unwrap();
        s.define_resource("pi", None, None, "u", t0()).unwrap();
        s.acquire("pi", "user", None, t0()).unwrap();
        s.acquire("pi", "a1", None, t0()).unwrap();
        s.mark_gone("a1", "timed out", t0()).unwrap();
        assert_eq!(s.prune_gone(t0() + Duration::days(8)).unwrap(), 1);
        assert_eq!(holds(&s, "pi"), ["user"]);
    }

    #[test]
    fn prune_gone_drops_old_delivered_list_nudges() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "c", t0()).unwrap();
        let old = s
            .add_nudge(NudgeTarget::List(&k), "tuido: old", t0())
            .unwrap();
        s.deliver_nudge(&old, "a1", t0()).unwrap();
        s.add_nudge(NudgeTarget::List(&k), "tuido: waiting", t0())
            .unwrap();
        let recent = s
            .add_nudge(
                NudgeTarget::List(&k),
                "tuido: recent",
                t0() + Duration::days(8),
            )
            .unwrap();
        s.deliver_nudge(&recent, "a1", t0() + Duration::days(8))
            .unwrap();
        s.prune_gone(t0() + Duration::days(7)).unwrap();
        let mut texts: Vec<String> = s
            .conn
            .prepare("SELECT text FROM nudges")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        texts.sort();
        assert_eq!(texts, ["tuido: recent", "tuido: waiting"]);
    }

    #[test]
    fn prune_gone_survives_a_claim_left_by_a_gone_agent() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("old", &k), "c", t0()).unwrap();
        s.mark_gone("old", "timed out", t0()).unwrap();
        // A claim row a gone agent should never hold; prune must not trip the FK.
        claimed(&mut s, &k, "T", "old", t0());
        assert_eq!(s.prune_gone(t0() + Duration::days(7)).unwrap(), 1);
        let claims: i64 = s
            .conn
            .query_row("SELECT count(*) FROM claims", [], |r| r.get(0))
            .unwrap();
        assert_eq!(claims, 0);
    }

    #[test]
    fn agent_hosts_lists_live_agents_with_start() {
        let (_t, mut s) = store();
        let k = key("a");
        let mut r = reg("a1", &k);
        r.host_start = Some("12345");
        s.register_agent(r, "claude", t0()).unwrap();
        s.register_agent(reg("a2", &k), "claude", t0()).unwrap();
        s.mark_gone("a2", "exited", t0()).unwrap();
        let hosts = s.agent_hosts().unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].id, "a1");
        assert_eq!(hosts[0].host_pid, 9);
        assert_eq!(hosts[0].host_start.as_deref(), Some("12345"));
        assert_eq!(hosts[0].last_seen, t0());
    }

    #[test]
    fn stale_agents_uses_cutoff() {
        let (_t, mut s) = store();
        s.register_agent(reg("old", &key("a")), "c", t0()).unwrap();
        s.register_agent(reg("new", &key("a")), "c", t0() + Duration::minutes(10))
            .unwrap();
        let stale = s.stale_agents(t0() + Duration::minutes(5)).unwrap();
        assert_eq!(stale, vec!["old".to_string()]);
        s.touch_all(t0() + Duration::minutes(10)).unwrap();
        assert!(
            s.stale_agents(t0() + Duration::minutes(5))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn prune_gone_removes_old_only() {
        let (_t, mut s) = store();
        let k = key("a");
        for id in ["old", "recent", "live"] {
            s.register_agent(reg(id, &k), "c", t0()).unwrap();
        }
        claimed(&mut s, &k, "T", "old", t0());
        s.mark_gone("old", "timed out", t0()).unwrap();
        s.mark_gone("recent", "timed out", t0() + Duration::days(8))
            .unwrap();
        let n = s.prune_gone(t0() + Duration::days(7)).unwrap();
        assert_eq!(n, 1);
        let rows: i64 = s
            .conn
            .query_row("SELECT count(*) FROM agents", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2);
    }

    #[test]
    fn list_nudge_delivers_once() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "c", t0()).unwrap();
        s.register_agent(reg("a2", &k), "c", t0()).unwrap();
        s.register_agent(reg("other", &key("b")), "c", t0())
            .unwrap();
        let id = s
            .add_nudge(NudgeTarget::List(&k), "tuido: hi", t0())
            .unwrap();
        assert_eq!(
            s.pending_nudges_for("a1").unwrap(),
            vec![(id.clone(), "tuido: hi".into())]
        );
        assert_eq!(s.pending_nudges_for("a2").unwrap().len(), 1);
        assert!(s.pending_nudges_for("other").unwrap().is_empty());
        assert!(s.deliver_nudge(&id, "a1", t0()).unwrap());
        assert!(!s.deliver_nudge(&id, "a2", t0()).unwrap());
        assert!(s.pending_nudges_for("a2").unwrap().is_empty());
    }

    #[test]
    fn list_nudge_is_not_offered_to_helpers() {
        let (_t, mut s) = store();
        let k = key("a");
        let mut r = reg("helper", &k);
        r.idea_batch = Some("b1");
        s.register_agent(r, "c", t0()).unwrap();
        s.add_nudge(NudgeTarget::List(&k), "tuido: list", t0())
            .unwrap();
        s.add_nudge(NudgeTarget::Agent("helper"), "tuido: own", t0())
            .unwrap();
        let texts: Vec<String> = s
            .pending_nudges_for("helper")
            .unwrap()
            .into_iter()
            .map(|n| n.1)
            .collect();
        assert_eq!(texts, ["tuido: own"]);
    }

    #[test]
    fn revive_keeps_release_notice_pending() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "claude", t0()).unwrap();
        claimed(&mut s, &k, "Fix the parser", "a1", t0());
        s.mark_gone("a1", "timed out", t0()).unwrap();
        assert_eq!(
            s.revive("a1", t0()).unwrap(),
            HeartbeatOutcome::Returned { released: vec![] }
        );
        assert_eq!(s.list_agents(Some(&k)).unwrap().len(), 1);
        let p = s.pending_nudges_for("a1").unwrap();
        assert_eq!(p.len(), 1);
        assert!(p[0].1.contains("Fix the parser"));
        assert_eq!(s.revive("a1", t0()).unwrap(), HeartbeatOutcome::Alive);
        assert_eq!(s.revive("nope", t0()).unwrap(), HeartbeatOutcome::Unknown);
    }

    #[test]
    fn agent_nudge_is_private_and_ordered() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "c", t0()).unwrap();
        s.register_agent(reg("a2", &k), "c", t0()).unwrap();
        s.add_nudge(
            NudgeTarget::Agent("a1"),
            "tuido: second",
            t0() + Duration::seconds(1),
        )
        .unwrap();
        s.add_nudge(NudgeTarget::Agent("a1"), "tuido: first", t0())
            .unwrap();
        let texts: Vec<String> = s
            .pending_nudges_for("a1")
            .unwrap()
            .into_iter()
            .map(|n| n.1)
            .collect();
        assert_eq!(texts, ["tuido: first", "tuido: second"]);
        assert!(s.pending_nudges_for("a2").unwrap().is_empty());
    }

    #[test]
    fn set_agent_hc_updates_label() {
        let (_t, mut s) = store();
        s.register_agent(reg("a1", &key("a")), "claude", t0())
            .unwrap();
        s.set_agent_hc(
            "a1",
            &TerminalInfo {
                address: "t1".into(),
                state: "live".into(),
                status: Some("idle".into()),
                space: Some("sp".into()),
                tab: Some("tb".into()),
                r#where: Some("sp/tb".into()),
            },
        )
        .unwrap();
        let a = &s.live_agents().unwrap()[0];
        assert_eq!(a.hc_state.as_deref(), Some("idle"));
        assert_eq!(a.label(), "sp/tb");
    }

    fn term(addr: &str, status: &str) -> TerminalInfo {
        TerminalInfo {
            address: addr.into(),
            state: "live".into(),
            status: Some(status.into()),
            ..Default::default()
        }
    }

    #[test]
    fn undeliver_nudge_makes_it_pending_again() {
        let (_t, mut s) = store();
        s.register_agent(reg("a1", &key("a")), "c", t0()).unwrap();
        let id = s
            .add_nudge(NudgeTarget::Agent("a1"), "tuido: x", t0())
            .unwrap();
        assert!(s.deliver_nudge(&id, "a1", t0()).unwrap());
        assert!(s.pending_nudges_for("a1").unwrap().is_empty());
        s.undeliver_nudge(&id).unwrap();
        assert_eq!(s.pending_nudges_for("a1").unwrap().len(), 1);
        assert!(s.deliver_nudge(&id, "a1", t0()).unwrap());
    }

    #[test]
    fn agents_on_includes_gone_only_with_all() {
        let (_t, mut s) = store();
        let k = key("a");
        s.register_agent(reg("a1", &k), "c", t0()).unwrap();
        s.register_agent(reg("a2", &k), "c", t0()).unwrap();
        s.register_agent(reg("b", &key("b")), "c", t0()).unwrap();
        s.mark_gone("a2", "exited", t0()).unwrap();
        let ids = |v: Vec<Agent>| v.into_iter().map(|a| a.id).collect::<Vec<_>>();
        assert_eq!(ids(s.agents_on(&k, false).unwrap()), ["a1"]);
        assert_eq!(ids(s.agents_on(&k, true).unwrap()), ["a1", "a2"]);
        assert_eq!(s.agent("a2").unwrap().unwrap().id, "a2");
        assert!(s.agent("nope").unwrap().is_none());
    }

    #[test]
    fn agents_on_terminal_is_live_only() {
        let (_t, mut s) = store();
        let k = key("a");
        let mut r = reg("a1", &k);
        r.hc_terminal = Some("t1");
        s.register_agent(r, "c", t0()).unwrap();
        let mut r = reg("a2", &k);
        r.hc_terminal = Some("t1");
        s.register_agent(r, "c", t0()).unwrap();
        s.mark_gone("a2", "exited", t0()).unwrap();
        let on: Vec<String> = s
            .agents_on_terminal("t1")
            .unwrap()
            .into_iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(on, ["a1"]);
        assert!(s.agents_on_terminal("t2").unwrap().is_empty());
    }

    #[test]
    fn idle_agents_on_orders_by_idle_since_and_skips_helpers() {
        let (_t, mut s) = store();
        let k = key("a");
        for (id, t) in [
            ("late", "t1"),
            ("early", "t2"),
            ("busy", "t3"),
            ("helper", "t4"),
        ] {
            let mut r = reg(id, &k);
            r.hc_terminal = Some(t);
            if id == "helper" {
                r.idea_batch = Some("b1");
            }
            s.register_agent(r, "c", t0()).unwrap();
        }
        s.register_agent(reg("noterm", &k), "c", t0()).unwrap();
        s.set_agent_hc("late", &term("t1", "idle")).unwrap();
        s.set_idle_since("late", t0() + Duration::seconds(10))
            .unwrap();
        s.set_agent_hc("early", &term("t2", "done")).unwrap();
        s.set_idle_since("early", t0()).unwrap();
        s.set_agent_hc("busy", &term("t3", "working")).unwrap();
        s.set_agent_hc("helper", &term("t4", "idle")).unwrap();
        assert_eq!(s.idle_agents_on(&k).unwrap(), ["early", "late"]);
    }

    #[test]
    fn migration_keeps_existing_todos() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("tuido.db");
        {
            let c = Connection::open(&p).unwrap();
            for m in &crate::store::MIGRATIONS[..3] {
                c.execute_batch(m).unwrap();
            }
            c.pragma_update(None, "user_version", 3).unwrap();
            c.execute(
                "INSERT INTO lists (id, project, branch, created_at) VALUES ('l', '/r/.git', 'main', '2026-12-09T00:00:00Z')",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO todos (id, list_id, parent_id, title, note, status, position, created_at, updated_at, created_by, updated_by) \
                 VALUES ('a', 'l', NULL, 'Keep me', NULL, 'pending', 0, '2026-12-09T00:00:00Z', '2026-12-09T00:00:00Z', 'u', 'u')",
                [],
            )
            .unwrap();
        }
        let s = Store::open(&p).unwrap();
        assert_eq!(s.schema_version().unwrap(), 6);
        let (_, todos) = s.get_list(&key("main")).unwrap();
        assert_eq!(todos.len(), 1);
        assert_eq!(todos[0].title, "Keep me");
        assert!(s.live_agents().unwrap().is_empty());
    }
}
