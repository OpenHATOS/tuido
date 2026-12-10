//! Shared resources: global named semaphores with slots and a FIFO queue (plan E).

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use tuido_core::model::{Resource, ResourceActivity, ResourceHolder, new_id};

use crate::ServiceError;
use crate::agents::get_agent;
use crate::store::Store;

type Result<T> = std::result::Result<T, ServiceError>;

const NAME_MAX: usize = 64;
const DESCRIPTION_MAX: usize = 1024;
const PURPOSE_MAX: usize = 1024;
const SLOTS_MAX: u32 = 64;
/// The holder id used by the CLI/TUI user.
pub(crate) const USER: &str = "user";

/// The outcome of `acquire`.
#[derive(Debug, Clone, PartialEq)]
pub enum Acquired {
    Held,
    /// Waiting; `position` is 1-based (1 = next to be granted).
    Queued {
        position: u32,
        held_by: Vec<ResourceHolder>,
    },
}

/// A queued holder that was just given a freed slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub name: String,
    pub holder: String,
}

/// What `release` removed, and who was granted the freed room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseOutcome {
    /// True when a hold was given back; false when a queue entry was dropped.
    pub was_held: bool,
    pub grants: Vec<Grant>,
}

/// The nudge an agent gets when it is granted `name`.
pub(crate) fn grant_text(name: &str) -> String {
    format!("tuido: resource \"{name}\" is yours now")
}

fn valid_name(name: &str) -> bool {
    (1..=NAME_MAX).contains(&name.len())
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

pub(crate) fn log_resource(
    conn: &Connection,
    name: &str,
    actor: &str,
    action: &str,
    summary: String,
    at: DateTime<Utc>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO resource_activity (id, name, actor, action, summary, at) VALUES (?, ?, ?, ?, ?, ?)",
        params![new_id(), name, actor, action, summary, at],
    )?;
    Ok(())
}

fn slots_of(conn: &Connection, name: &str) -> Result<u32> {
    conn.query_row("SELECT slots FROM resources WHERE name = ?", [name], |r| {
        r.get(0)
    })
    .optional()?
    .ok_or_else(|| ServiceError::NotFound(format!("resource {name}")))
}

fn label_of(conn: &Connection, holder: &str) -> Result<String> {
    if holder == USER {
        return Ok("you".into());
    }
    Ok(get_agent(conn, holder)?
        .map(|a| a.label())
        .unwrap_or_else(|| holder.to_string()))
}

/// The holders (`queue` false, by `acquired_at`) or the waiters (`queue`
/// true, in grant order) of `name`.
fn entries(conn: &Connection, name: &str, queue: bool) -> Result<Vec<ResourceHolder>> {
    let sql = if queue {
        "SELECT holder, purpose, enqueued_at FROM resource_queue WHERE name = ? ORDER BY seq"
    } else {
        "SELECT holder, purpose, acquired_at FROM resource_holds WHERE name = ? \
         ORDER BY acquired_at, holder"
    };
    let rows: Vec<(String, Option<String>, DateTime<Utc>)> = conn
        .prepare(sql)?
        .query_map([name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    rows.into_iter()
        .map(|(holder, purpose, since)| {
            Ok(ResourceHolder {
                label: label_of(conn, &holder)?,
                holder,
                purpose,
                since,
            })
        })
        .collect()
}

fn load(conn: &Connection, name: &str) -> Result<Resource> {
    let (slots, description): (u32, Option<String>) = conn
        .query_row(
            "SELECT slots, description FROM resources WHERE name = ?",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| ServiceError::NotFound(format!("resource {name}")))?;
    Ok(Resource {
        name: name.to_string(),
        slots,
        description,
        holders: entries(conn, name, false)?,
        queue: entries(conn, name, true)?,
    })
}

pub(crate) fn grant_free_in(
    conn: &Connection,
    name: &str,
    now: DateTime<Utc>,
) -> Result<Vec<Grant>> {
    let slots = slots_of(conn, name)?;
    let mut grants = Vec::new();
    loop {
        let held: u32 = conn.query_row(
            "SELECT count(*) FROM resource_holds WHERE name = ?",
            [name],
            |r| r.get(0),
        )?;
        if held >= slots {
            break;
        }
        let head: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT holder, purpose FROM resource_queue WHERE name = ? ORDER BY seq LIMIT 1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((holder, purpose)) = head else {
            break;
        };
        conn.execute(
            "DELETE FROM resource_queue WHERE name = ? AND holder = ?",
            params![name, holder],
        )?;
        conn.execute(
            "INSERT INTO resource_holds (name, holder, purpose, acquired_at) VALUES (?, ?, ?, ?)",
            params![name, holder, purpose, now],
        )?;
        let label = label_of(conn, &holder)?;
        log_resource(
            conn,
            name,
            &holder,
            "granted",
            format!("{label} was granted \"{name}\""),
            now,
        )?;
        grants.push(Grant {
            name: name.to_string(),
            holder,
        });
    }
    Ok(grants)
}

impl Store {
    /// Create or update a resource. `slots`/`description` of `None` keep the
    /// existing value (defaults: 1 slot, no description); an empty description
    /// clears it. Shrinking never evicts holders. Growing frees slots, which
    /// go to the queue head in the same transaction; returns those grants.
    pub fn define_resource(
        &mut self,
        name: &str,
        slots: Option<u32>,
        description: Option<&str>,
        actor: &str,
        now: DateTime<Utc>,
    ) -> Result<(Resource, Vec<Grant>)> {
        if !valid_name(name) {
            return Err(ServiceError::Invalid(
                "resource name must match [a-z0-9._-]{1,64}".into(),
            ));
        }
        if let Some(n) = slots
            && !(1..=SLOTS_MAX).contains(&n)
        {
            return Err(ServiceError::Invalid(format!(
                "slots must be between 1 and {SLOTS_MAX}"
            )));
        }
        if description.is_some_and(|d| d.len() > DESCRIPTION_MAX) {
            return Err(ServiceError::Invalid(format!(
                "description is limited to {DESCRIPTION_MAX} bytes"
            )));
        }
        let tx = self.conn.transaction()?;
        let existing: Option<(u32, Option<String>)> = tx
            .query_row(
                "SELECT slots, description FROM resources WHERE name = ?",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let new_desc = match description {
            Some("") => None,
            Some(d) => Some(d.to_string()),
            None => existing.as_ref().and_then(|e| e.1.clone()),
        };
        let new_slots = slots.or(existing.as_ref().map(|e| e.0)).unwrap_or(1);
        match existing {
            None => tx.execute(
                "INSERT INTO resources (name, slots, description, created_at, created_by) \
                 VALUES (?, ?, ?, ?, ?)",
                params![name, new_slots, new_desc, now, actor],
            )?,
            Some(_) => tx.execute(
                "UPDATE resources SET slots = ?, description = ? WHERE name = ?",
                params![new_slots, new_desc, name],
            )?,
        };
        log_resource(
            &tx,
            name,
            actor,
            "defined",
            format!("defined \"{name}\" with {new_slots} slot(s)"),
            now,
        )?;
        let grants = grant_free_in(&tx, name, now)?;
        let r = load(&tx, name)?;
        tx.commit()?;
        Ok((r, grants))
    }

    /// Remove a resource and its queue. Refused while anyone holds it.
    pub fn delete_resource(&mut self, name: &str, actor: &str, now: DateTime<Utc>) -> Result<()> {
        let tx = self.conn.transaction()?;
        slots_of(&tx, name)?;
        let held: u32 = tx.query_row(
            "SELECT count(*) FROM resource_holds WHERE name = ?",
            [name],
            |r| r.get(0),
        )?;
        if held > 0 {
            return Err(ServiceError::Invalid(format!(
                "resource {name} is held; release it first"
            )));
        }
        tx.execute("DELETE FROM resources WHERE name = ?", [name])?;
        log_resource(
            &tx,
            name,
            actor,
            "deleted",
            format!("deleted \"{name}\""),
            now,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Take a slot, or join the queue when none is free. Idempotent: a holder
    /// gets `Held` again, a queued holder its current position.
    pub fn acquire(
        &mut self,
        name: &str,
        holder: &str,
        purpose: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Acquired> {
        if purpose.is_some_and(|p| p.len() > PURPOSE_MAX) {
            return Err(ServiceError::Invalid(format!(
                "purpose is limited to {PURPOSE_MAX} bytes"
            )));
        }
        let tx = self.conn.transaction()?;
        let slots = slots_of(&tx, name)?;
        let in_holds: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM resource_holds WHERE name = ? AND holder = ?)",
            params![name, holder],
            |r| r.get(0),
        )?;
        if in_holds {
            return Ok(Acquired::Held);
        }
        let queued_seq: Option<i64> = tx
            .query_row(
                "SELECT seq FROM resource_queue WHERE name = ? AND holder = ?",
                params![name, holder],
                |r| r.get(0),
            )
            .optional()?;
        let position_of = |seq: i64| -> Result<u32> {
            Ok(tx.query_row(
                "SELECT count(*) FROM resource_queue WHERE name = ? AND seq <= ?",
                params![name, seq],
                |r| r.get(0),
            )?)
        };
        if let Some(seq) = queued_seq {
            let position = position_of(seq)?;
            let held_by = entries(&tx, name, false)?;
            return Ok(Acquired::Queued { position, held_by });
        }
        let held: u32 = tx.query_row(
            "SELECT count(*) FROM resource_holds WHERE name = ?",
            [name],
            |r| r.get(0),
        )?;
        let waiting: u32 = tx.query_row(
            "SELECT count(*) FROM resource_queue WHERE name = ?",
            [name],
            |r| r.get(0),
        )?;
        let label = label_of(&tx, holder)?;
        if held < slots && waiting == 0 {
            tx.execute(
                "INSERT INTO resource_holds (name, holder, purpose, acquired_at) VALUES (?, ?, ?, ?)",
                params![name, holder, purpose, now],
            )?;
            log_resource(
                &tx,
                name,
                holder,
                "acquired",
                format!("{label} acquired \"{name}\""),
                now,
            )?;
            tx.commit()?;
            return Ok(Acquired::Held);
        }
        let seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM resource_queue WHERE name = ?",
            [name],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO resource_queue (name, holder, purpose, enqueued_at, seq) VALUES (?, ?, ?, ?, ?)",
            params![name, holder, purpose, now, seq],
        )?;
        log_resource(
            &tx,
            name,
            holder,
            "queued",
            format!("{label} queued for \"{name}\""),
            now,
        )?;
        let position = position_of(seq)?;
        let held_by = entries(&tx, name, false)?;
        tx.commit()?;
        Ok(Acquired::Queued { position, held_by })
    }

    /// Give back `holder`'s hold, or take it out of the queue, then hand any
    /// free slot to the queue head. `by` is who asked (`holder` itself, or
    /// the user forcing it); the activity entry is credited to `by`.
    pub fn release(
        &mut self,
        name: &str,
        holder: &str,
        by: &str,
        now: DateTime<Utc>,
    ) -> Result<ReleaseOutcome> {
        let tx = self.conn.transaction()?;
        slots_of(&tx, name)?;
        let label = label_of(&tx, holder)?;
        let forced = by != holder;
        let by_label = label_of(&tx, by)?;
        let held = tx.execute(
            "DELETE FROM resource_holds WHERE name = ? AND holder = ?",
            params![name, holder],
        )? > 0;
        let summary = if held {
            if forced {
                format!("{by_label} released {label}'s hold on \"{name}\"")
            } else {
                format!("{label} released \"{name}\"")
            }
        } else {
            let queued = tx.execute(
                "DELETE FROM resource_queue WHERE name = ? AND holder = ?",
                params![name, holder],
            )?;
            if queued == 0 {
                return Err(ServiceError::NotFound(format!(
                    "{label} neither holds nor waits for resource {name}"
                )));
            }
            if forced {
                format!("{by_label} removed {label} from the queue for \"{name}\"")
            } else {
                format!("{label} left the queue for \"{name}\"")
            }
        };
        log_resource(&tx, name, by, "released", summary, now)?;
        let grants = grant_free_in(&tx, name, now)?;
        tx.commit()?;
        Ok(ReleaseOutcome {
            was_held: held,
            grants,
        })
    }

    /// Every resource with its holders and queue, by name.
    pub fn list_resources(&self) -> Result<Vec<Resource>> {
        let names: Vec<String> = self
            .conn
            .prepare("SELECT name FROM resources ORDER BY name")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        names.iter().map(|n| load(&self.conn, n)).collect()
    }

    /// Newest-first resource activity, at most `limit` entries.
    pub fn resource_activity(&self, limit: u32) -> Result<Vec<ResourceActivity>> {
        let rows = self
            .conn
            .prepare(
                "SELECT id, name, actor, action, summary, at FROM resource_activity \
                 ORDER BY at DESC, id DESC LIMIT ?",
            )?
            .query_map([limit], |r| {
                Ok(ResourceActivity {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    actor: r.get(2)?,
                    action: r.get(3)?,
                    summary: r.get(4)?,
                    at: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn t0() -> DateTime<Utc> {
        "2026-12-09T12:00:00Z".parse().unwrap()
    }

    fn store() -> (tempfile::TempDir, Store) {
        let t = tempfile::tempdir().unwrap();
        let s = Store::open(&t.path().join("tuido.db")).unwrap();
        (t, s)
    }

    fn defined(s: &mut Store, name: &str, slots: u32) {
        s.define_resource(name, Some(slots), None, "u", t0())
            .unwrap();
    }

    fn holders(s: &Store, name: &str) -> Vec<String> {
        let r = s
            .list_resources()
            .unwrap()
            .into_iter()
            .find(|r| r.name == name)
            .unwrap();
        r.holders.into_iter().map(|h| h.holder).collect()
    }

    fn queue(s: &Store, name: &str) -> Vec<String> {
        let r = s
            .list_resources()
            .unwrap()
            .into_iter()
            .find(|r| r.name == name)
            .unwrap();
        r.queue.into_iter().map(|h| h.holder).collect()
    }

    #[test]
    fn define_validates_name_and_slots() {
        let (_t, mut s) = store();
        for bad in ["Pi 4", "", "UP", "a/b", &"x".repeat(65)] {
            assert!(matches!(
                s.define_resource(bad, None, None, "u", t0()),
                Err(ServiceError::Invalid(_))
            ));
        }
        for n in [0, 65] {
            assert!(matches!(
                s.define_resource("pi", Some(n), None, "u", t0()),
                Err(ServiceError::Invalid(_))
            ));
        }
        let long = "d".repeat(1025);
        assert!(matches!(
            s.define_resource("pi", None, Some(&long), "u", t0()),
            Err(ServiceError::Invalid(_))
        ));
        let (r, _) = s
            .define_resource("pi-4.a_b", None, Some("a board"), "u", t0())
            .unwrap();
        assert_eq!((r.slots, r.description.as_deref()), (1, Some("a board")));
        // Update keeps what is not given.
        let (r, _) = s
            .define_resource("pi-4.a_b", Some(3), None, "u", t0())
            .unwrap();
        assert_eq!((r.slots, r.description.as_deref()), (3, Some("a board")));
    }

    #[test]
    fn purpose_is_capped_at_1_kib() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 1);
        let long = "x".repeat(1025);
        assert!(matches!(
            s.acquire("pi", "a", Some(&long), t0()),
            Err(ServiceError::Invalid(_))
        ));
        assert!(holders(&s, "pi").is_empty());
        let max = "x".repeat(1024);
        assert_eq!(
            s.acquire("pi", "a", Some(&max), t0()).unwrap(),
            Acquired::Held
        );
    }

    #[test]
    fn acquire_free_holds() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 1);
        assert_eq!(
            s.acquire("pi", "user", Some("flash"), t0()).unwrap(),
            Acquired::Held
        );
        let r = &s.list_resources().unwrap()[0];
        assert_eq!(r.holders.len(), 1);
        assert_eq!(r.holders[0].label, "you");
        assert_eq!(r.holders[0].purpose.as_deref(), Some("flash"));
    }

    #[test]
    fn acquire_busy_queues_with_position() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 1);
        s.acquire("pi", "a", None, t0()).unwrap();
        let q = s.acquire("pi", "b", None, t0()).unwrap();
        match q {
            Acquired::Queued { position, held_by } => {
                assert_eq!(position, 1);
                assert_eq!(held_by.len(), 1);
                assert_eq!(held_by[0].holder, "a");
                assert_eq!(held_by[0].label, "a", "unknown agent falls back to id");
            }
            Acquired::Held => panic!("should queue"),
        }
        assert!(matches!(
            s.acquire("pi", "c", None, t0()).unwrap(),
            Acquired::Queued { position: 2, .. }
        ));
    }

    #[test]
    fn two_slots_two_holders_third_queues() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 2);
        assert_eq!(s.acquire("pi", "a", None, t0()).unwrap(), Acquired::Held);
        assert_eq!(s.acquire("pi", "b", None, t0()).unwrap(), Acquired::Held);
        assert!(matches!(
            s.acquire("pi", "c", None, t0()).unwrap(),
            Acquired::Queued { position: 1, .. }
        ));
        assert_eq!(holders(&s, "pi"), ["a", "b"]);
    }

    #[test]
    fn release_grants_queue_head_fifo() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 1);
        s.acquire("pi", "a", None, t0()).unwrap();
        s.acquire("pi", "b", Some("later"), t0() + Duration::seconds(1))
            .unwrap();
        s.acquire("pi", "c", None, t0() + Duration::seconds(2))
            .unwrap();
        let g = s
            .release("pi", "a", "a", t0() + Duration::seconds(3))
            .unwrap()
            .grants;
        assert_eq!(
            g,
            [Grant {
                name: "pi".into(),
                holder: "b".into()
            }]
        );
        assert_eq!(holders(&s, "pi"), ["b"]);
        assert_eq!(queue(&s, "pi"), ["c"]);
        let r = &s.list_resources().unwrap()[0];
        assert_eq!(r.holders[0].purpose.as_deref(), Some("later"));
        let g = s
            .release("pi", "b", "b", t0() + Duration::seconds(4))
            .unwrap()
            .grants;
        assert_eq!(g[0].holder, "c");
        assert!(s.release("pi", "c", "c", t0()).unwrap().grants.is_empty());
    }

    #[test]
    fn release_while_queued_cancels() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 1);
        s.acquire("pi", "a", None, t0()).unwrap();
        s.acquire("pi", "b", None, t0()).unwrap();
        assert!(s.release("pi", "b", "b", t0()).unwrap().grants.is_empty());
        assert!(queue(&s, "pi").is_empty());
        assert_eq!(holders(&s, "pi"), ["a"]);
        assert!(matches!(
            s.release("pi", "b", "b", t0()),
            Err(ServiceError::NotFound(_))
        ));
        assert!(matches!(
            s.release("nope", "b", "b", t0()),
            Err(ServiceError::NotFound(_))
        ));
    }

    #[test]
    fn acquire_is_idempotent() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 2);
        s.acquire("pi", "a", None, t0()).unwrap();
        assert_eq!(s.acquire("pi", "a", None, t0()).unwrap(), Acquired::Held);
        assert_eq!(holders(&s, "pi"), ["a"], "no second slot");
        s.acquire("pi", "b", None, t0()).unwrap();
        s.acquire("pi", "c", None, t0()).unwrap();
        s.acquire("pi", "d", None, t0()).unwrap();
        assert!(matches!(
            s.acquire("pi", "d", None, t0()).unwrap(),
            Acquired::Queued { position: 2, .. }
        ));
        assert_eq!(queue(&s, "pi"), ["c", "d"]);
    }

    #[test]
    fn shrink_slots_keeps_holders() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 3);
        for h in ["a", "b", "c"] {
            s.acquire("pi", h, None, t0()).unwrap();
        }
        s.acquire("pi", "d", None, t0()).unwrap();
        let (r, g) = s.define_resource("pi", Some(1), None, "u", t0()).unwrap();
        assert!(g.is_empty());
        assert_eq!((r.slots, r.holders.len(), r.queue.len()), (1, 3, 1));
        // Two releases leave 1 hold = slots, so d still waits; the third frees it.
        assert!(s.release("pi", "a", "a", t0()).unwrap().grants.is_empty());
        assert!(s.release("pi", "b", "b", t0()).unwrap().grants.is_empty());
        let g = s.release("pi", "c", "c", t0()).unwrap().grants;
        assert_eq!(g[0].holder, "d");
    }

    #[test]
    fn growing_slots_grants_in_the_same_define() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 1);
        s.acquire("pi", "a", None, t0()).unwrap();
        s.acquire("pi", "b", None, t0()).unwrap();
        let (r, g) = s.define_resource("pi", Some(2), None, "u", t0()).unwrap();
        assert_eq!(g[0].holder, "b");
        assert_eq!(r.holders.len(), 2, "the returned resource shows the grant");
    }

    #[test]
    fn growing_1_to_3_with_3_queued_grants_2_fifo() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 1);
        s.acquire("pi", "a", None, t0()).unwrap();
        for (i, h) in ["b", "c", "d"].into_iter().enumerate() {
            s.acquire("pi", h, None, t0() + Duration::seconds(i as i64 + 1))
                .unwrap();
        }
        let (r, g) = s
            .define_resource("pi", Some(3), None, "u", t0() + Duration::seconds(5))
            .unwrap();
        let granted: Vec<&str> = g.iter().map(|g| g.holder.as_str()).collect();
        assert_eq!(granted, ["b", "c"]);
        let held: Vec<&str> = r.holders.iter().map(|h| h.holder.as_str()).collect();
        assert_eq!(held, ["a", "b", "c"]);
        assert_eq!(queue(&s, "pi"), ["d"]);
    }

    #[test]
    fn forced_release_is_credited_to_the_user() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 1);
        s.acquire("pi", "a", None, t0()).unwrap();
        s.acquire("pi", "b", None, t0()).unwrap();
        let out = s.release("pi", "b", USER, t0()).unwrap();
        assert!(!out.was_held && out.grants.is_empty());
        let out = s.release("pi", "a", USER, t0()).unwrap();
        assert!(out.was_held && out.grants.is_empty());
        let acts = s.resource_activity(2).unwrap();
        assert!(acts.iter().all(|a| a.actor == USER), "{acts:?}");
        let summaries: Vec<&str> = acts.iter().map(|a| a.summary.as_str()).collect();
        assert!(
            summaries.contains(&"you released a's hold on \"pi\""),
            "{summaries:?}"
        );
        assert!(
            summaries.contains(&"you removed b from the queue for \"pi\""),
            "{summaries:?}"
        );
    }

    #[test]
    fn delete_refused_while_held() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 1);
        s.acquire("pi", "a", None, t0()).unwrap();
        s.acquire("pi", "b", None, t0()).unwrap();
        assert!(matches!(
            s.delete_resource("pi", "u", t0()),
            Err(ServiceError::Invalid(_))
        ));
        s.release("pi", "a", "a", t0()).unwrap();
        s.release("pi", "b", "b", t0()).unwrap();
        s.delete_resource("pi", "u", t0()).unwrap();
        assert!(s.list_resources().unwrap().is_empty());
        assert!(matches!(
            s.delete_resource("pi", "u", t0()),
            Err(ServiceError::NotFound(_))
        ));
    }

    #[test]
    fn acquire_undefined_not_found() {
        let (_t, mut s) = store();
        assert!(matches!(
            s.acquire("pi", "a", None, t0()),
            Err(ServiceError::NotFound(_))
        ));
    }

    #[test]
    fn activity_records_grant() {
        let (_t, mut s) = store();
        defined(&mut s, "pi", 1);
        s.acquire(
            "pi",
            "a",
            Some("secret purpose"),
            t0() + Duration::seconds(1),
        )
        .unwrap();
        s.acquire("pi", "user", None, t0() + Duration::seconds(2))
            .unwrap();
        s.release("pi", "a", "a", t0() + Duration::seconds(3))
            .unwrap();
        let acts = s.resource_activity(10).unwrap();
        let actions: Vec<&str> = acts.iter().map(|a| a.action.as_str()).collect();
        assert_eq!(
            actions,
            ["granted", "released", "queued", "acquired", "defined"]
        );
        assert_eq!(acts[0].actor, "user");
        assert!(acts[0].summary.contains("you") && acts[0].summary.contains("pi"));
        assert!(acts.iter().all(|a| !a.summary.contains("secret")));
        assert_eq!(s.resource_activity(2).unwrap().len(), 2);
    }
}
