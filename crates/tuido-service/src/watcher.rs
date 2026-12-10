//! The `hc` watcher: follows agent terminals, marks agents gone when their
//! terminal ends, and types pending nudges when an agent turns idle.
//!
//! Privacy: nudge texts name todos by title, so they never reach logs or
//! spans. Log agent ids, terminal addresses and counts only.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tuido_core::protocol::Event;

use crate::ServiceError;
use crate::agents::{NUDGED, NudgeBatch, NudgeTarget, is_idle_state};
use crate::herdr::{HcError, Herdr, SendOutcome, TerminalInfo};
use crate::liveness::released_events;
use crate::resources::{Grant, USER};
use crate::server::State;
use crate::store::Store;

/// Restart backoff for `hc events`: 1 s, doubling, at most this.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const MIN_BACKOFF: Duration = Duration::from_secs(1);
/// After a typed nudge, an idle reading within this long is taken to be
/// from before the turn started, unless hc reported non-idle in between.
const NUDGE_GRACE: chrono::Duration = chrono::Duration::seconds(15);

/// Follow `hc events` until aborted. On every (re)start, reconcile: check
/// each live agent's terminal with `hc get`. When the stream ends, back off
/// and restart.
pub async fn watch(state: Arc<State>, herdr: Arc<dyn Herdr>) {
    let mut backoff = MIN_BACKOFF;
    loop {
        let started = Instant::now();
        match herdr.events().await {
            Ok(mut rx) => {
                reconcile(&state, &*herdr).await;
                while let Some(addr) = rx.recv().await {
                    on_address(&state, &*herdr, &addr).await;
                }
                tracing::warn!("hc events ended; restarting");
            }
            Err(e) => tracing::warn!(error = e.kind(), "hc events failed"),
        }
        // A stream that ran for a while was healthy: start over at 1 s.
        if started.elapsed() >= MAX_BACKOFF {
            backoff = MIN_BACKOFF;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Run `f` on the store; errors are logged (ids only) and become `None`.
/// The lock never outlives this call, so it is never held across an await.
fn with_store<T>(
    state: &State,
    what: &str,
    f: impl FnOnce(&mut Store) -> Result<T, ServiceError>,
) -> Option<T> {
    let Ok(mut store) = state.store.lock() else {
        tracing::warn!("hc watcher: store lock poisoned");
        return None;
    };
    match f(&mut store) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!(
                op = what,
                code = e.code().as_str(),
                "hc watcher: store error"
            );
            None
        }
    }
}

fn publish(state: &State, events: Vec<Event>) {
    for ev in events {
        // No subscribers is fine.
        let _ = state.events.send(ev);
    }
}

async fn reconcile(state: &Arc<State>, herdr: &dyn Herdr) {
    let agents = with_store(state, "live_agents", |s| s.live_agents()).unwrap_or_default();
    let mut checked = 0;
    for a in agents {
        if let Some(t) = &a.hc_terminal {
            checked += 1;
            check(state, herdr, &a.id, t).await;
        }
    }
    tracing::debug!(agents = checked, "hc watcher reconciled");
    check_helpers(state, herdr, None).await;
}

async fn on_address(state: &Arc<State>, herdr: &dyn Herdr, addr: &str) {
    let agents =
        with_store(state, "agents_on_terminal", |s| s.agents_on_terminal(addr)).unwrap_or_default();
    for a in agents {
        check(state, herdr, &a.id, addr).await;
    }
    check_helpers(state, herdr, Some(addr)).await;
}

/// Watch the terminals of brainstorming batches (all, or just `only`): the
/// helper's MCP may never register, so a terminal that ended is noticed
/// here and its batch abandoned. An hc failure changes nothing.
async fn check_helpers(state: &Arc<State>, herdr: &dyn Herdr, only: Option<&str>) {
    let batches =
        with_store(state, "helper_terminals", |s| s.helper_terminals()).unwrap_or_default();
    for (batch, terminal) in batches {
        if only.is_some_and(|a| a != terminal) {
            continue;
        }
        match herdr.get(&terminal).await {
            Ok(Some(info)) if info.state == "live" => {}
            Ok(_) => abandon_batch_of_gone_helper(state, &batch, &terminal),
            Err(_) => {}
        }
    }
}

fn abandon_batch_of_gone_helper(state: &Arc<State>, batch: &str, terminal: &str) {
    let abandoned = with_store(state, "abandon_batch", |s| {
        s.abandon_batch(batch, "helper gone", Utc::now())
    });
    if let Some(b) = abandoned {
        tracing::info!(batch = %batch, terminal = %terminal, "idea batch abandoned: helper terminal ended");
        crate::ideas::remove_batch_file(state.ideas.as_ref(), batch);
        publish(
            state,
            vec![
                Event::IdeasChanged { key: b.key.clone() },
                Event::NotesChanged { key: b.key },
            ],
        );
    }
}

async fn check(state: &Arc<State>, herdr: &dyn Herdr, agent_id: &str, terminal: &str) {
    let got = herdr.get(terminal).await;
    if on_terminal(state, agent_id, got, Utc::now()) {
        try_nudge(state, herdr, agent_id).await;
    }
}

/// Apply one `hc get` answer for `agent_id`. A missing terminal or one not
/// `live` marks the agent gone; an hc error changes nothing. Otherwise the
/// facts are stored. True when the agent just turned idle.
pub(crate) fn on_terminal(
    state: &Arc<State>,
    agent_id: &str,
    got: Result<Option<TerminalInfo>, HcError>,
    now: DateTime<Utc>,
) -> bool {
    match got {
        // Already logged by the adapter; never release on an hc failure.
        Err(_) => false,
        Ok(Some(info)) if info.state == "live" => record(state, agent_id, &info, now),
        Ok(_) => {
            let r = with_store(state, "mark_gone", |s| {
                let rel = s.mark_gone(agent_id, "terminal ended", now)?;
                if !rel.keys.is_empty() {
                    tracing::info!(
                        agent = %agent_id,
                        released = rel.claims.len(),
                        holds = rel.holds.len(),
                        "agent gone: terminal ended"
                    );
                }
                for (_, batch) in &rel.abandoned {
                    crate::ideas::remove_batch_file(state.ideas.as_ref(), batch);
                }
                Ok(released_events(s, rel))
            });
            let (events, grants) = r.unwrap_or_default();
            publish(state, events);
            // The store lock is released: enqueue_nudge takes it.
            notify_grants(state, grants);
            false
        }
    }
}

/// Re-check, with `hc get`, every live agent still marked `nudged` longer
/// than the grace: hc may never report again (no event after the typed line),
/// and the mark would otherwise keep nudges from being typed for good. The
/// answer is applied as any other reading; an idle one is a transition and
/// its pending nudges are tried. Called from the GC tick, without the lock.
pub(crate) async fn recheck_nudged(state: &Arc<State>, herdr: &dyn Herdr, now: DateTime<Utc>) {
    let stale = with_store(state, "stale_nudged", |s| {
        let mut out = Vec::new();
        for a in s.live_agents()? {
            if a.hc_state.as_deref() != Some(NUDGED) {
                continue;
            }
            let Some(t) = a.hc_terminal else { continue };
            if s.idle_since(&a.id)?
                .is_none_or(|sent| now - sent >= NUDGE_GRACE)
            {
                out.push((a.id, t));
            }
        }
        Ok(out)
    })
    // A store error was logged at warn (by code) in `with_store`; nothing
    // to re-check this tick.
    .unwrap_or_default();
    for (id, terminal) in stale {
        let got = herdr.get(&terminal).await;
        if on_terminal(state, &id, got, now) {
            try_nudge_at(state, herdr, &id, now).await;
        }
    }
}

/// Store a live terminal's facts for `agent_id` (tell subscribers when they
/// changed). True when the agent just turned idle; `idle_since` is then `now`.
pub(crate) fn record(
    state: &State,
    agent_id: &str,
    info: &TerminalInfo,
    now: DateTime<Utc>,
) -> bool {
    let r = with_store(state, "set_agent_hc", |s| {
        let Some(a) = s.agent(agent_id)?.filter(|a| a.gone_at.is_none()) else {
            return Ok(None);
        };
        let reading = info.stored_state();
        let nudged = a.hc_state.as_deref() == Some(NUDGED);
        // After a typed nudge hc may still say idle before the turn starts:
        // that reading keeps the sentinel unless the grace has passed. Any
        // non-idle reading replaces it, so a later idle one is a transition.
        let keep_sentinel = nudged
            && is_idle_state(reading)
            && s.idle_since(agent_id)?
                .is_some_and(|sent| now - sent < NUDGE_GRACE);
        let new = if keep_sentinel { NUDGED } else { reading };
        let was_idle = a.hc_state.as_deref().is_some_and(is_idle_state);
        let changed = a.hc_state.as_deref() != Some(new)
            || a.hc_where != info.r#where
            || a.hc_space != info.space
            || a.hc_tab != info.tab;
        let mut stored = info.clone();
        if keep_sentinel {
            stored.status = Some(NUDGED.to_string());
        }
        s.set_agent_hc(agent_id, &stored)?;
        let became_idle = is_idle_state(new) && !was_idle;
        if became_idle {
            s.set_idle_since(agent_id, now)?;
        }
        Ok(Some((a.key, changed, became_idle)))
    });
    match r.flatten() {
        Some((key, changed, became_idle)) => {
            if changed {
                publish(state, vec![Event::AgentsChanged { key }]);
            }
            became_idle
        }
        None => false,
    }
}

/// Type `agent_id`'s pending nudges into its terminal: all of them as one
/// line (`tuido: a · b`), with one `send_if_idle`, so at most one send per
/// idle transition (never type mid-turn). Under one store lock the agent's
/// idle `hc_state` is checked, the nudges are marked delivered and the
/// `nudged` sentinel is set, all before sending; if hc refuses, fails, or
/// the task is aborted mid-send, the nudges and the previous state are put
/// back. A send that timed out may have typed the text, so it keeps the
/// sentinel and only puts the nudges back. Returns how many nudges went out.
pub async fn try_nudge(state: &State, herdr: &dyn Herdr, agent_id: &str) -> usize {
    try_nudge_at(state, herdr, agent_id, Utc::now()).await
}

/// `try_nudge` with the send time given.
pub(crate) async fn try_nudge_at(
    state: &State,
    herdr: &dyn Herdr,
    agent_id: &str,
    now: DateTime<Utc>,
) -> usize {
    let Some(batch) = with_store(state, "begin_nudge", |s| s.begin_nudge(agent_id, now)).flatten()
    else {
        return 0;
    };
    let NudgeBatch {
        terminal,
        key,
        prev_state,
        prev_idle_since,
        nudges,
    } = batch;
    let (ids, texts): (Vec<String>, Vec<String>) = nudges.into_iter().unzip();
    let mut guard = Undeliver {
        state,
        agent_id,
        ids,
        prev: Some((prev_state, prev_idle_since)),
    };
    // Not idle, or hc failed: the guard puts them back for the next idle
    // transition or the footer.
    let line = join_nudges(&texts);
    match herdr.send_if_idle(&terminal, &line).await {
        Ok(SendOutcome::Sent) => {
            guard.ids.clear();
            guard.prev = None;
            // The typed line starts a turn; hc will say so later. Until then
            // the sentinel keeps everyone else from typing (see `record`).
            publish(state, vec![Event::AgentsChanged { key }]);
            tracing::info!(agent = %agent_id, terminal = %terminal, sent = texts.len(), "nudged");
            texts.len()
        }
        Err(HcError::Timeout) => {
            // The text may already be typed: keep the sentinel so nothing
            // types mid-turn (the grace and the GC re-check end it), but
            // put the nudges back for the footer, which may repeat them.
            guard.prev = None;
            0
        }
        _ => 0,
    }
}

/// Puts nudges back to pending, and the agent's state from before the
/// `nudged` sentinel, when dropped still holding them: on a refused send,
/// and when the task is aborted mid-send (serve stop, upgrade).
struct Undeliver<'a> {
    state: &'a State,
    agent_id: &'a str,
    ids: Vec<String>,
    prev: Option<(Option<String>, Option<DateTime<Utc>>)>,
}

impl Drop for Undeliver<'_> {
    fn drop(&mut self) {
        let ids = std::mem::take(&mut self.ids);
        let prev = self.prev.take();
        if ids.is_empty() && prev.is_none() {
            return;
        }
        let agent_id = self.agent_id;
        with_store(self.state, "undeliver_nudge", |s| {
            ids.iter().try_for_each(|id| s.undeliver_nudge(id))?;
            match &prev {
                Some((st, since)) => s.end_nudge_unsent(agent_id, st.as_deref(), *since),
                None => Ok(()),
            }
        });
    }
}

/// Join nudge texts the way the MCP footer does: `tuido: a · b`, one prefix.
pub(crate) fn join_nudges(texts: &[String]) -> String {
    let parts: Vec<&str> = texts
        .iter()
        .map(|t| t.strip_prefix("tuido: ").unwrap_or(t))
        .collect();
    format!("tuido: {}", parts.join(" · "))
}

/// Store a nudge, then try to type it now. An agent-level nudge is tried if
/// that agent is idle; a list-level one goes to the live non-helper agents
/// on the list that are idle, longest idle first, stopping at the first
/// that takes it. Otherwise it waits for an idle transition or a footer.
pub fn enqueue_nudge(
    state: &Arc<State>,
    target: NudgeTarget<'_>,
    text: &str,
) -> Result<String, ServiceError> {
    let (id, candidates) = {
        let mut store = state
            .store
            .lock()
            .map_err(|_| ServiceError::Invalid("store lock poisoned".into()))?;
        let id = store.add_nudge(target, text, Utc::now())?;
        let candidates = match target {
            NudgeTarget::Agent(a) => store
                .agent(a)?
                .filter(|a| {
                    a.gone_at.is_none()
                        && a.hc_terminal.is_some()
                        && a.hc_state.as_deref().is_some_and(is_idle_state)
                })
                .map(|a| vec![a.id])
                .unwrap_or_default(),
            NudgeTarget::List(k) => store.idle_agents_on(k)?,
        };
        (id, candidates)
    };
    if let (Some(herdr), false) = (state.herdr.clone(), candidates.is_empty()) {
        let st = state.clone();
        state.spawn(async move {
            for a in candidates {
                if try_nudge(&st, &*herdr, &a).await > 0 {
                    break;
                }
            }
        });
    }
    Ok(id)
}

/// Tell each agent just granted a resource that it is theirs (the user,
/// who sees it in the TUI, gets no nudge), and tell subscribers. Call only
/// after the store lock is released: `enqueue_nudge` takes it.
pub(crate) fn notify_grants(state: &Arc<State>, grants: Vec<Grant>) {
    if grants.is_empty() {
        return;
    }
    for g in &grants {
        if g.holder == USER {
            continue;
        }
        let text = crate::resources::grant_text(&g.name);
        match enqueue_nudge(state, NudgeTarget::Agent(&g.holder), &text) {
            Ok(_) => tracing::info!(agent = %g.holder, resource = %g.name, "resource granted"),
            Err(e) => tracing::warn!(
                agent = %g.holder,
                resource = %g.name,
                code = e.code().as_str(),
                "grant nudge failed"
            ),
        }
    }
    publish(state, vec![Event::ResourcesChanged]);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tuido_core::model::{ListKey, Status};

    use super::*;
    use crate::agents::AgentReg;
    use crate::herdr::FakeHerdr;
    use crate::store::{Caller, NewTodo, Store, TodoChanges};

    fn key() -> ListKey {
        ListKey {
            project: "/r/.git".into(),
            branch: Some("main".into()),
        }
    }

    fn t0() -> DateTime<Utc> {
        "2026-12-09T12:00:00Z".parse().unwrap()
    }

    fn setup() -> (tempfile::TempDir, Arc<FakeHerdr>, Arc<State>) {
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(&t.path().join("tuido.db")).unwrap();
        let fake = Arc::new(FakeHerdr::new());
        let herdr: Arc<dyn Herdr> = fake.clone();
        (t, fake, Arc::new(State::with_herdr(store, Some(herdr))))
    }

    fn info(addr: &str, state: &str, status: Option<&str>) -> TerminalInfo {
        TerminalInfo {
            address: addr.into(),
            state: state.into(),
            status: status.map(Into::into),
            ..Default::default()
        }
    }

    /// Register `id` on terminal `t`, with the terminal live and `status`.
    fn agent(state: &State, fake: &FakeHerdr, id: &str, t: &str, status: &str) {
        let mut s = state.store.lock().unwrap();
        let k = key();
        s.register_agent(
            AgentReg {
                id,
                key: &k,
                pid: 1,
                host_pid: 1,
                host_start: None,
                hc_terminal: Some(t),
                idea_batch: None,
            },
            "claude",
            t0(),
        )
        .unwrap();
        let i = info(t, "live", Some(status));
        s.set_agent_hc(id, &i).unwrap();
        fake.set(t, Some(i));
    }

    /// A todo started (claimed) by `agent`.
    fn claimed(state: &State, agent: &str) -> String {
        let mut s = state.store.lock().unwrap();
        let k = key();
        let todo = s
            .add_todo(
                &k,
                NewTodo {
                    title: "Claimed work",
                    ..Default::default()
                },
                "u",
            )
            .unwrap();
        s.update_todo(
            &k,
            &todo.id,
            TodoChanges {
                status: Some(Status::InProgress),
                ..Default::default()
            },
            Caller {
                actor: "claude",
                agent: Some(agent),
            },
        )
        .unwrap();
        todo.id
    }

    fn status_of(state: &State, id: &str) -> Status {
        let s = state.store.lock().unwrap();
        s.get_todo_by_id(&key(), id).unwrap().status
    }

    fn is_live(state: &State, id: &str) -> bool {
        let s = state.store.lock().unwrap();
        s.live_agents().unwrap().iter().any(|a| a.id == id)
    }

    fn pending(state: &State, id: &str) -> usize {
        state
            .store
            .lock()
            .unwrap()
            .pending_nudges_for(id)
            .unwrap()
            .len()
    }

    fn hc_state(state: &State, id: &str) -> Option<String> {
        let s = state.store.lock().unwrap();
        s.agent(id).unwrap().and_then(|a| a.hc_state)
    }

    async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
        for _ in 0..200 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[tokio::test]
    async fn terminal_finished_marks_gone() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "working");
        let todo = claimed(&state, "a1");
        on_terminal(&state, "a1", Ok(Some(info("t1", "finished", None))), t0());
        assert!(!is_live(&state, "a1"));
        assert_eq!(status_of(&state, &todo), Status::Pending);
    }

    #[tokio::test]
    async fn missing_terminal_marks_gone() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "working");
        let todo = claimed(&state, "a1");
        on_terminal(&state, "a1", Ok(None), t0());
        assert!(!is_live(&state, "a1"));
        assert_eq!(status_of(&state, &todo), Status::Pending);
    }

    #[tokio::test]
    async fn hc_error_does_not_release() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "working");
        let todo = claimed(&state, "a1");
        on_terminal(&state, "a1", Err(HcError::Timeout), t0());
        assert!(is_live(&state, "a1"));
        assert_eq!(status_of(&state, &todo), Status::InProgress);
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("working"));
    }

    #[tokio::test]
    async fn idle_transition_sends_pending_nudge() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "working");
        let herdr: Arc<dyn Herdr> = fake.clone();
        let w = tokio::spawn(watch(state.clone(), herdr));
        state
            .store
            .lock()
            .unwrap()
            .add_nudge(NudgeTarget::Agent("a1"), "tuido: look", t0())
            .unwrap();
        // Wait for the watcher's reconcile to settle on `working`.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(fake.sends().is_empty());
        fake.set("t1", Some(info("t1", "live", Some("done"))));
        fake.emit("t1");
        eventually("a send", || !fake.sends().is_empty()).await;
        assert_eq!(
            fake.sends(),
            [("t1".to_string(), "tuido: look".to_string())]
        );
        eventually("delivery", || pending(&state, "a1") == 0).await;
        w.abort();
    }

    #[tokio::test]
    async fn not_idle_keeps_nudge_pending() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "working");
        let herdr: Arc<dyn Herdr> = fake.clone();
        let w = tokio::spawn(watch(state.clone(), herdr));
        state
            .store
            .lock()
            .unwrap()
            .add_nudge(NudgeTarget::Agent("a1"), "tuido: look", t0())
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        fake.set_not_idle(true);
        fake.set("t1", Some(info("t1", "live", Some("idle"))));
        fake.emit("t1");
        eventually("a refused send", || fake.sends().len() == 1).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(pending(&state, "a1"), 1);

        // Back to working, then idle again: retried and sent.
        fake.set_not_idle(false);
        fake.set("t1", Some(info("t1", "live", Some("working"))));
        fake.emit("t1");
        eventually("working", || {
            hc_state(&state, "a1").as_deref() == Some("working")
        })
        .await;
        fake.set("t1", Some(info("t1", "live", Some("idle"))));
        fake.emit("t1");
        eventually("a second send", || fake.sends().len() == 2).await;
        eventually("delivery", || pending(&state, "a1") == 0).await;
        w.abort();
    }

    #[tokio::test]
    async fn list_nudge_goes_to_longest_idle_only() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "working");
        agent(&state, &fake, "a2", "t2", "working");
        // a2 turned idle first, then a1.
        fake.set("t2", Some(info("t2", "live", Some("idle"))));
        fake.set("t1", Some(info("t1", "live", Some("done"))));
        assert!(on_terminal(
            &state,
            "a2",
            Ok(Some(info("t2", "live", Some("idle")))),
            t0()
        ));
        assert!(on_terminal(
            &state,
            "a1",
            Ok(Some(info("t1", "live", Some("done")))),
            t0() + chrono::Duration::seconds(5)
        ));
        enqueue_nudge(&state, NudgeTarget::List(&key()), "tuido: for one").unwrap();
        eventually("a send", || !fake.sends().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            fake.sends(),
            [("t2".to_string(), "tuido: for one".to_string())]
        );
        assert_eq!(pending(&state, "a1"), 0);
    }

    #[tokio::test]
    async fn list_nudge_falls_through_when_the_first_is_not_idle() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "working");
        agent(&state, &fake, "a2", "t2", "working");
        // The store thinks both are idle (a2 longest), but a2's terminal is
        // busy again by the time the send is tried.
        assert!(on_terminal(
            &state,
            "a2",
            Ok(Some(info("t2", "live", Some("idle")))),
            t0()
        ));
        assert!(on_terminal(
            &state,
            "a1",
            Ok(Some(info("t1", "live", Some("idle")))),
            t0() + chrono::Duration::seconds(5)
        ));
        fake.set("t1", Some(info("t1", "live", Some("idle"))));
        fake.set("t2", Some(info("t2", "live", Some("working"))));
        enqueue_nudge(&state, NudgeTarget::List(&key()), "tuido: next one").unwrap();
        eventually("two sends", || fake.sends().len() == 2).await;
        assert_eq!(
            fake.sends(),
            [
                ("t2".to_string(), "tuido: next one".to_string()),
                ("t1".to_string(), "tuido: next one".to_string())
            ]
        );
        eventually("delivery", || pending(&state, "a2") == 0).await;
    }

    #[test]
    fn list_nudges_skip_helpers_in_the_footer() {
        let (_t, _fake, state) = setup();
        let mut s = state.store.lock().unwrap();
        let k = key();
        for (id, batch) in [("a1", None), ("h1", Some("b1"))] {
            s.register_agent(
                AgentReg {
                    id,
                    key: &k,
                    pid: 1,
                    host_pid: 1,
                    host_start: None,
                    hc_terminal: None,
                    idea_batch: batch,
                },
                "claude",
                t0(),
            )
            .unwrap();
        }
        s.add_nudge(NudgeTarget::List(&k), "tuido: for the list", t0())
            .unwrap();
        assert_eq!(s.pending_nudges_for("a1").unwrap().len(), 1);
        assert!(s.pending_nudges_for("h1").unwrap().is_empty());
    }

    #[tokio::test]
    async fn pending_nudges_go_in_one_send() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "idle");
        {
            let mut s = state.store.lock().unwrap();
            s.add_nudge(NudgeTarget::Agent("a1"), "tuido: first", t0())
                .unwrap();
            s.add_nudge(
                NudgeTarget::Agent("a1"),
                "tuido: second",
                t0() + chrono::Duration::seconds(1),
            )
            .unwrap();
        }
        assert_eq!(try_nudge(&state, &*fake, "a1").await, 2);
        assert_eq!(
            fake.sends(),
            [("t1".to_string(), "tuido: first · second".to_string())]
        );
        assert_eq!(pending(&state, "a1"), 0);

        // Refused: both stay pending, still one call.
        {
            let mut s = state.store.lock().unwrap();
            s.set_agent_hc("a1", &info("t1", "live", Some("idle")))
                .unwrap();
            s.add_nudge(NudgeTarget::Agent("a1"), "tuido: third", t0())
                .unwrap();
            s.add_nudge(NudgeTarget::Agent("a1"), "tuido: fourth", t0())
                .unwrap();
        }
        fake.set_not_idle(true);
        assert_eq!(try_nudge(&state, &*fake, "a1").await, 0);
        assert_eq!(fake.sends().len(), 2);
        assert_eq!(pending(&state, "a1"), 2);
    }

    #[test]
    fn join_keeps_one_prefix() {
        assert_eq!(join_nudges(&["tuido: a".into()]), "tuido: a");
        assert_eq!(
            join_nudges(&["tuido: a".into(), "tuido: b".into(), "c".into()]),
            "tuido: a · b · c"
        );
    }

    #[tokio::test]
    async fn abort_mid_send_undelivers() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "idle");
        state
            .store
            .lock()
            .unwrap()
            .add_nudge(NudgeTarget::Agent("a1"), "tuido: x", t0())
            .unwrap();
        fake.hang_sends(true);
        let (st, h) = (state.clone(), fake.clone());
        let task = tokio::spawn(async move { try_nudge(&st, &*h, "a1").await });
        eventually("a send in flight", || fake.sends().len() == 1).await;
        assert_eq!(pending(&state, "a1"), 0, "delivered before sending");
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("nudged"));
        task.abort();
        let _ = task.await;
        assert_eq!(pending(&state, "a1"), 1);
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("idle"));
    }

    #[tokio::test]
    async fn enqueue_for_busy_agent_waits() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "working");
        enqueue_nudge(&state, NudgeTarget::Agent("a1"), "tuido: later").unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(fake.sends().is_empty());
        assert_eq!(pending(&state, "a1"), 1);
    }

    #[tokio::test]
    async fn one_send_per_idle_transition_across_enqueues() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "idle");
        enqueue_nudge(&state, NudgeTarget::Agent("a1"), "tuido: first").unwrap();
        eventually("a send", || fake.sends().len() == 1).await;
        eventually("delivery", || pending(&state, "a1") == 0).await;
        // hc hasn't reported the new turn yet: the agent counts as busy.
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("nudged"));
        enqueue_nudge(&state, NudgeTarget::Agent("a1"), "tuido: second").unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(fake.sends().len(), 1, "typed twice in one idle window");
        assert_eq!(pending(&state, "a1"), 1);
        // try_nudge on its own also refuses until the next idle transition.
        assert_eq!(try_nudge(&state, &*fake, "a1").await, 0);
        assert_eq!(fake.sends().len(), 1);

        let w = info("t1", "live", Some("working"));
        assert!(!on_terminal(&state, "a1", Ok(Some(w)), t0()));
        let i = info("t1", "live", Some("idle"));
        assert!(on_terminal(&state, "a1", Ok(Some(i)), t0()));
        assert_eq!(try_nudge(&state, &*fake, "a1").await, 1);
        assert_eq!(
            fake.sends()[1],
            ("t1".to_string(), "tuido: second".to_string())
        );
    }

    fn secs(n: i64) -> chrono::Duration {
        chrono::Duration::seconds(n)
    }

    fn idle_since(state: &State, id: &str) -> Option<DateTime<Utc>> {
        state.store.lock().unwrap().idle_since(id).unwrap()
    }

    /// a1 (idle on t1) was typed one nudge at t0; a second one waits.
    async fn sent_once(state: &State, fake: &FakeHerdr) {
        agent(state, fake, "a1", "t1", "idle");
        let add = |text: &str| {
            state
                .store
                .lock()
                .unwrap()
                .add_nudge(NudgeTarget::Agent("a1"), text, t0())
                .unwrap();
        };
        add("tuido: first");
        assert_eq!(try_nudge_at(state, fake, "a1", t0()).await, 1);
        add("tuido: second");
        assert_eq!(hc_state(state, "a1").as_deref(), Some("nudged"));
        assert_eq!(idle_since(state, "a1"), Some(t0()));
    }

    #[tokio::test]
    async fn idle_reading_right_after_a_send_is_not_a_transition() {
        let (_t, fake, state) = setup();
        sent_once(&state, &fake).await;
        // hc hasn't seen the typed line start a turn yet: still idle.
        let i = info("t1", "live", Some("idle"));
        assert!(!on_terminal(&state, "a1", Ok(Some(i)), t0() + secs(1)));
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("nudged"));
        assert_eq!(try_nudge_at(&state, &*fake, "a1", t0() + secs(1)).await, 0);
        assert_eq!(fake.sends().len(), 1, "typed a second line mid-turn");
        assert_eq!(pending(&state, "a1"), 1);
    }

    #[tokio::test]
    async fn non_idle_then_idle_after_a_send_is_a_transition() {
        let (_t, fake, state) = setup();
        sent_once(&state, &fake).await;
        let w = info("t1", "live", Some("working"));
        assert!(!on_terminal(&state, "a1", Ok(Some(w)), t0() + secs(1)));
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("working"));
        let i = info("t1", "live", Some("idle"));
        assert!(on_terminal(&state, "a1", Ok(Some(i)), t0() + secs(2)));
        assert_eq!(idle_since(&state, "a1"), Some(t0() + secs(2)));
        assert_eq!(try_nudge_at(&state, &*fake, "a1", t0() + secs(2)).await, 1);
        assert_eq!(fake.sends().len(), 2);
    }

    #[tokio::test]
    async fn idle_reading_after_the_grace_is_a_transition() {
        let (_t, fake, state) = setup();
        sent_once(&state, &fake).await;
        let i = || info("t1", "live", Some("idle"));
        assert!(!on_terminal(&state, "a1", Ok(Some(i())), t0() + secs(14)));
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("nudged"));
        assert!(on_terminal(&state, "a1", Ok(Some(i())), t0() + secs(15)));
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("idle"));
        assert_eq!(idle_since(&state, "a1"), Some(t0() + secs(15)));
    }

    #[tokio::test]
    async fn gc_recheck_ends_a_stale_nudged_mark() {
        // hc never reports again after the send: the GC re-checks with
        // `hc get` once the grace has passed.
        let (_t, fake, state) = setup();
        sent_once(&state, &fake).await;
        recheck_nudged(&state, &*fake, t0() + secs(10)).await;
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("nudged"));
        assert_eq!(fake.sends().len(), 1);
        recheck_nudged(&state, &*fake, t0() + secs(16)).await;
        // Idle again: the waiting nudge is typed, and the mark is set anew.
        assert_eq!(fake.sends().len(), 2, "{:?}", fake.sends());
        assert_eq!(fake.sends()[1].1, "tuido: second");
        assert_eq!(idle_since(&state, "a1"), Some(t0() + secs(16)));
        assert_eq!(pending(&state, "a1"), 0);
    }

    #[tokio::test]
    async fn gc_recheck_leaves_working_agents_alone() {
        let (_t, fake, state) = setup();
        sent_once(&state, &fake).await;
        fake.set("t1", Some(info("t1", "live", Some("working"))));
        recheck_nudged(&state, &*fake, t0() + secs(16)).await;
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("working"));
        assert_eq!(fake.sends().len(), 1);
    }

    #[tokio::test]
    async fn refused_send_restores_state() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "idle");
        {
            let mut s = state.store.lock().unwrap();
            s.set_idle_since("a1", t0() - secs(5)).unwrap();
            s.add_nudge(NudgeTarget::Agent("a1"), "tuido: x", t0())
                .unwrap();
        }
        fake.set_not_idle(true);
        assert_eq!(try_nudge_at(&state, &*fake, "a1", t0()).await, 0);
        assert_eq!(fake.sends().len(), 1);
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("idle"));
        assert_eq!(idle_since(&state, "a1"), Some(t0() - secs(5)));
        assert_eq!(pending(&state, "a1"), 1);
    }

    #[tokio::test]
    async fn timed_out_send_keeps_the_sentinel_but_undelivers() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "idle");
        state
            .store
            .lock()
            .unwrap()
            .add_nudge(NudgeTarget::Agent("a1"), "tuido: x", t0())
            .unwrap();
        fake.timeout_sends(true);
        assert_eq!(try_nudge_at(&state, &*fake, "a1", t0()).await, 0);
        assert_eq!(fake.sends().len(), 1);
        // The text may have been typed: never type again mid-turn ...
        assert_eq!(hc_state(&state, "a1").as_deref(), Some("nudged"));
        assert_eq!(idle_since(&state, "a1"), Some(t0()));
        // ... but the nudge is pending again, for the footer.
        assert_eq!(pending(&state, "a1"), 1);
        fake.timeout_sends(false);
        assert_eq!(try_nudge_at(&state, &*fake, "a1", t0()).await, 0);
        assert_eq!(fake.sends().len(), 1, "sentinel blocks a second send");
    }

    #[tokio::test]
    async fn gone_holder_grants_next_and_nudges_it() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a", "t1", "working");
        agent(&state, &fake, "b", "t2", "working");
        agent(&state, &fake, "c", "t3", "idle");
        {
            let mut s = state.store.lock().unwrap();
            s.define_resource("pi", None, None, "u", t0()).unwrap();
            for h in ["a", "b", "c"] {
                s.acquire("pi", h, None, t0()).unwrap();
            }
        }
        let mut rx = state.events.subscribe();
        // b's terminal ends first: it leaves the queue; a still holds.
        on_terminal(&state, "b", Ok(None), t0());
        on_terminal(&state, "a", Ok(None), t0());
        let r = state.store.lock().unwrap().list_resources().unwrap();
        let holders: Vec<&str> = r[0].holders.iter().map(|h| h.holder.as_str()).collect();
        assert_eq!(holders, ["c"]);
        assert!(r[0].queue.is_empty());
        eventually("the grant nudge", || !fake.sends().is_empty()).await;
        assert_eq!(
            fake.sends(),
            [(
                "t3".to_string(),
                "tuido: resource \"pi\" is yours now".to_string()
            )]
        );
        let mut evs = Vec::new();
        while let Ok(e) = rx.try_recv() {
            evs.push(e);
        }
        assert!(
            evs.iter().any(|e| matches!(e, Event::ResourcesChanged)),
            "{evs:?}"
        );
    }

    #[tokio::test]
    async fn reconcile_on_start_releases_dead() {
        let (_t, fake, state) = setup();
        agent(&state, &fake, "a1", "t1", "working");
        let todo = claimed(&state, "a1");
        fake.set("t1", Some(info("t1", "finished", None)));
        let herdr: Arc<dyn Herdr> = fake.clone();
        let w = tokio::spawn(watch(state.clone(), herdr));
        eventually("release", || !is_live(&state, "a1")).await;
        assert_eq!(status_of(&state, &todo), Status::Pending);
        w.abort();
    }
}
