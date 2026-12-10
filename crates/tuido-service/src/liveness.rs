//! Agent liveness: is the agent's host process still running, and has it
//! been heard from recently. Garbage-collects agents that are not.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tuido_core::protocol::Event;

use crate::agents::Released;
use crate::resources::Grant;
use crate::server::State;
use crate::store::Store;

/// `starttime` (field 22 of `/proc/<pid>/stat`): identifies one incarnation of a pid.
#[cfg(target_os = "linux")]
pub fn process_start(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name (field 2) may contain spaces and parentheses, so
    // count fields from after the last `)`: the next one is field 3.
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    rest.split_whitespace().nth(19).map(str::to_owned)
}

/// The state letter (field 3) of a `/proc/<pid>/stat` line: `R`, `S`, `Z`, ...
pub fn stat_state(stat: &str) -> Option<char> {
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    rest.split_whitespace().next()?.chars().next()
}

#[cfg(not(target_os = "linux"))]
pub fn process_start(_pid: u32) -> Option<String> {
    None
}

/// Whether process `pid` is running (not a zombie), and (when `start` is
/// known) is still the same process that started at `start`, not a reused pid. Off Linux there is
/// no check and the heartbeat timeout decides.
#[cfg(target_os = "linux")]
pub fn host_alive(pid: u32, start: Option<&str>) -> bool {
    // An exited but unreaped process (a zombie) keeps its /proc entry.
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    if stat_state(&stat) == Some('Z') {
        return false;
    }
    match start {
        Some(s) => process_start(pid).as_deref() == Some(s),
        None => true,
    }
}

#[cfg(not(target_os = "linux"))]
pub fn host_alive(_pid: u32, _start: Option<&str>) -> bool {
    true
}

/// What the GC needs to know about one live agent.
#[derive(Debug, Clone)]
pub struct AgentLiveness {
    pub id: String,
    pub last_seen: DateTime<Utc>,
    pub host_alive: bool,
}

/// What one GC tick should do.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GcPlan {
    /// (agent id, reason) to mark gone.
    pub gone: Vec<(String, &'static str)>,
    /// The clock jumped (suspend): refresh everyone instead of releasing.
    pub touch_all: bool,
    /// Agents to refresh: on the first tick, every one whose host is alive
    /// (the service may have been down, so their last_seen is stale).
    pub touch: Vec<String>,
}

/// Decide a tick. If the previous tick was more than two `tick`s ago the
/// machine slept and no heartbeat could have arrived: release nobody. On the
/// first tick (`prev_tick` is `None`) the service may just have been down, so
/// only dead hosts are released, never timeouts, and live hosts are touched.
pub fn plan_gc(
    now: DateTime<Utc>,
    prev_tick: Option<DateTime<Utc>>,
    tick: Duration,
    timeout: Duration,
    agents: &[AgentLiveness],
) -> GcPlan {
    let timeout = chrono::Duration::from_std(timeout).unwrap_or(chrono::Duration::MAX);
    let gap = chrono::Duration::from_std(tick).map_or(chrono::Duration::MAX, |t| t * 2);
    if prev_tick.is_some_and(|p| now - p > gap) {
        return GcPlan {
            gone: Vec::new(),
            touch_all: true,
            touch: Vec::new(),
        };
    }
    let gone = agents
        .iter()
        .filter_map(|a| {
            if !a.host_alive {
                Some((a.id.clone(), "exited"))
            } else if prev_tick.is_some() && a.last_seen < now - timeout {
                Some((a.id.clone(), "timed out"))
            } else {
                None
            }
        })
        .collect();
    // First tick: no heartbeat could reach a stopped service, so a live
    // host's agent gets a fresh last_seen; otherwise the next tick would
    // time out everyone the downtime made stale.
    let touch = if prev_tick.is_none() {
        agents
            .iter()
            .filter(|a| a.host_alive)
            .map(|a| a.id.clone())
            .collect()
    } else {
        Vec::new()
    };
    GcPlan {
        gone,
        touch_all: false,
        touch,
    }
}

/// Gone agents are kept this long for the UI, then pruned.
const KEEP_GONE: chrono::Duration = chrono::Duration::days(7);
const PRUNE_EVERY: chrono::Duration = chrono::Duration::hours(1);

/// Every `tick`: mark agents gone whose host exited or who missed heartbeats
/// for `timeout`, release their claims, tell subscribers. Runs until aborted.
pub async fn gc_loop(state: Arc<State>, tick: Duration, timeout: Duration) {
    let mut interval = tokio::time::interval(tick);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut prev: Option<DateTime<Utc>> = None;
    let mut last_prune: Option<DateTime<Utc>> = None;
    loop {
        interval.tick().await;
        let now = Utc::now();
        let (events, grants) = gc_once(&state, now, prev, tick, timeout, &mut last_prune);
        prev = Some(now);
        for ev in events {
            // No subscribers is fine.
            let _ = state.events.send(ev);
        }
        // After gc_once: the store lock is released.
        crate::watcher::notify_grants(&state, grants);
        if let Some(herdr) = state.herdr.clone() {
            crate::watcher::recheck_nudged(&state, &*herdr, now).await;
        }
    }
}

/// One synchronous GC step; the store lock is not held past it. Returns the
/// events to publish and the resource grants to `notify_grants`.
fn gc_once(
    state: &State,
    now: DateTime<Utc>,
    prev: Option<DateTime<Utc>>,
    tick: Duration,
    timeout: Duration,
    last_prune: &mut Option<DateTime<Utc>>,
) -> (Vec<Event>, Vec<Grant>) {
    let mut events = Vec::new();
    let Ok(mut store) = state.store.lock() else {
        tracing::warn!("agent gc: store lock poisoned");
        return (events, Vec::new());
    };
    let hosts = match store.agent_hosts() {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!("agent gc: {e}");
            return (events, Vec::new());
        }
    };
    let agents: Vec<AgentLiveness> = hosts
        .into_iter()
        .map(|h| AgentLiveness {
            host_alive: host_alive(h.host_pid, h.host_start.as_deref()),
            id: h.id,
            last_seen: h.last_seen,
        })
        .collect();
    let plan = plan_gc(now, prev, tick, timeout, &agents);
    if plan.touch_all {
        tracing::warn!("agent gc: clock gap, refreshing all agents");
        if let Err(e) = store.touch_all(now) {
            tracing::warn!("agent gc: {e}");
        }
    }
    if !plan.touch.is_empty()
        && let Err(e) = store.touch_agents(&plan.touch, now)
    {
        tracing::warn!("agent gc: {e}");
    }
    let mut released = Released::default();
    let mut gone = Vec::new();
    for (id, reason) in &plan.gone {
        match store.mark_gone(id, reason, now) {
            Ok(rel) => {
                gone.push(id.as_str());
                tracing::info!(
                    agent = %id,
                    reason,
                    released = rel.claims.len(),
                    holds = rel.holds.len(),
                    "agent gone"
                );
                for k in rel.keys {
                    if !released.keys.contains(&k) {
                        released.keys.push(k);
                    }
                }
                released.claims.extend(rel.claims);
                released.holds.extend(rel.holds);
                released.queues.extend(rel.queues);
                released.grants.extend(rel.grants);
                released.abandoned.extend(rel.abandoned);
            }
            Err(e) => tracing::warn!(agent = %id, "agent gc: {e}"),
        }
    }
    // A grant to an agent released later in this tick went on down the
    // queue. One whose mark_gone failed still holds its grant: keep it.
    released
        .grants
        .retain(|g| !gone.contains(&g.holder.as_str()));
    for (_, batch) in &released.abandoned {
        crate::ideas::remove_batch_file(state.ideas.as_ref(), batch);
    }
    let (evs, grants) = released_events(&store, released);
    events.extend(evs);
    if last_prune.is_none_or(|p| now - p >= PRUNE_EVERY) {
        *last_prune = Some(now);
        match store.prune_gone(now - KEEP_GONE) {
            Ok(n) if n > 0 => tracing::debug!(pruned = n, "pruned gone agents"),
            Ok(_) => {}
            Err(e) => tracing::warn!("agent gc: {e}"),
        }
    }
    (events, grants)
}

/// The events telling subscribers what `mark_gone` released: each released
/// todo, then `AgentsChanged` for every affected list, then
/// `ResourcesChanged` if holds or queue entries went and nobody was granted
/// (grants are announced by `notify_grants`). Returns the grants, for
/// `notify_grants` once the store lock is released.
pub(crate) fn released_events(store: &Store, rel: Released) -> (Vec<Event>, Vec<Grant>) {
    let mut events = Vec::new();
    for (key, todo_id, _title) in rel.claims {
        // Titles stay out of logs; the event carries the todo itself.
        if let Ok(todo) = store.get_todo_by_id(&key, &todo_id) {
            events.push(Event::TodoChanged { key, todo });
        }
    }
    events.extend(rel.keys.into_iter().map(|key| Event::AgentsChanged { key }));
    // The draft unlocked: the batch and the notes both changed.
    for (key, _) in rel.abandoned {
        events.push(Event::IdeasChanged { key: key.clone() });
        events.push(Event::NotesChanged { key });
    }
    if rel.grants.is_empty() && !(rel.holds.is_empty() && rel.queues.is_empty()) {
        events.push(Event::ResourcesChanged);
    }
    (events, rel.grants)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> DateTime<Utc> {
        "2026-12-09T12:00:00Z".parse().unwrap()
    }

    fn agent(id: &str, last_seen: DateTime<Utc>, alive: bool) -> AgentLiveness {
        AgentLiveness {
            id: id.into(),
            last_seen,
            host_alive: alive,
        }
    }

    const T: Duration = Duration::from_secs(300);
    const TICK: Duration = Duration::from_secs(30);

    fn secs(n: i64) -> chrono::Duration {
        chrono::Duration::seconds(n)
    }

    #[test]
    fn plan_gc_times_out_stale() {
        let now = t0() + chrono::Duration::minutes(10);
        let agents = [
            agent("old", t0(), true),
            agent("fresh", now - secs(30), true),
        ];
        let plan = plan_gc(now, Some(now - secs(30)), TICK, T, &agents);
        assert_eq!(plan.gone, vec![("old".to_string(), "timed out")]);
        assert!(!plan.touch_all);
    }

    #[test]
    fn plan_gc_releases_dead_host() {
        let agents = [agent("a", t0(), false), agent("b", t0(), true)];
        let plan = plan_gc(t0(), Some(t0() - secs(30)), TICK, T, &agents);
        assert_eq!(plan.gone, vec![("a".to_string(), "exited")]);
    }

    #[test]
    fn gc_skips_release_after_clock_gap() {
        let now = t0() + chrono::Duration::minutes(30);
        let agents = [agent("a", t0(), false), agent("b", t0(), true)];
        let plan = plan_gc(
            now,
            Some(now - chrono::Duration::minutes(20)),
            TICK,
            T,
            &agents,
        );
        assert!(plan.touch_all);
        assert!(plan.gone.is_empty());
    }

    #[test]
    fn gc_treats_a_gap_over_two_ticks_as_suspend() {
        let now = t0() + chrono::Duration::minutes(30);
        let agents = [agent("a", t0(), false)];
        let gap = chrono::Duration::seconds(270);
        let plan = plan_gc(now, Some(now - gap), TICK, T, &agents);
        assert!(plan.touch_all && plan.gone.is_empty());
        // exactly two ticks is still normal
        let plan = plan_gc(now, Some(now - secs(60)), TICK, T, &agents);
        assert!(!plan.touch_all);
        assert_eq!(plan.gone.len(), 1);
    }

    #[test]
    fn first_tick_releases_dead_hosts_but_never_times_out() {
        let now = t0() + chrono::Duration::minutes(30);
        let agents = [agent("dead", now, false), agent("stale", t0(), true)];
        let plan = plan_gc(now, None, TICK, T, &agents);
        assert!(!plan.touch_all);
        assert_eq!(plan.gone, vec![("dead".to_string(), "exited")]);
        // The service may have been down: live hosts get a fresh last_seen.
        assert_eq!(plan.touch, vec!["stale".to_string()]);
        // Later ticks touch nobody.
        let plan = plan_gc(now, Some(now - secs(30)), TICK, T, &agents);
        assert!(plan.touch.is_empty());
    }

    fn gc_state() -> (tempfile::TempDir, State) {
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(&t.path().join("tuido.db")).unwrap();
        (t, State::new(store))
    }

    fn register_host(state: &State, id: &str, host_pid: u32, at: DateTime<Utc>) {
        let k = tuido_core::model::ListKey {
            project: "/r/.git".into(),
            branch: Some("main".into()),
        };
        let start = process_start(host_pid);
        state
            .store
            .lock()
            .unwrap()
            .register_agent(
                crate::agents::AgentReg {
                    id,
                    key: &k,
                    pid: host_pid,
                    host_pid,
                    host_start: start.as_deref(),
                    hc_terminal: None,
                    idea_batch: None,
                },
                "claude",
                at,
            )
            .unwrap();
    }

    fn live_ids(state: &State) -> Vec<String> {
        let s = state.store.lock().unwrap();
        s.live_agents().unwrap().into_iter().map(|a| a.id).collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn service_downtime_does_not_time_out_live_agents() {
        let (_t, state) = gc_state();
        let now = t0() + chrono::Duration::minutes(20);
        // Heard from 20 min ago (the service was down), host still running.
        register_host(&state, "live", std::process::id(), t0());
        let mut dead = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = dead.id();
        dead.wait().unwrap();
        register_host(&state, "dead", dead_pid, t0());
        let mut prune = None;
        let _ = gc_once(&state, now, None, TICK, T, &mut prune);
        assert_eq!(live_ids(&state), ["live"]);
        let next = now + secs(30);
        let _ = gc_once(&state, next, Some(now), TICK, T, &mut prune);
        assert_eq!(
            live_ids(&state),
            ["live"],
            "second tick timed out a live agent"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn user_hold_survives_gc() {
        let (_t, state) = gc_state();
        register_host(&state, "a1", std::process::id(), t0());
        register_host(&state, "a2", std::process::id(), t0());
        {
            let mut s = state.store.lock().unwrap();
            s.define_resource("pi", None, None, "u", t0()).unwrap();
            s.define_resource("gpu", None, None, "u", t0()).unwrap();
            s.acquire("pi", "user", None, t0()).unwrap();
            s.acquire("pi", "a1", None, t0()).unwrap();
            s.acquire("gpu", "a2", None, t0()).unwrap();
            s.acquire("gpu", "user", None, t0()).unwrap();
        }
        // Every agent is stale: both time out.
        let now = t0() + chrono::Duration::minutes(20);
        let mut prune = None;
        let (events, grants) = gc_once(&state, now, Some(now - secs(30)), TICK, T, &mut prune);
        assert!(live_ids(&state).is_empty());
        let r = state.store.lock().unwrap().list_resources().unwrap();
        let holders = |name: &str| -> Vec<String> {
            let res = r.iter().find(|x| x.name == name).unwrap();
            assert!(res.queue.is_empty(), "{res:?}");
            res.holders.iter().map(|h| h.holder.clone()).collect()
        };
        assert_eq!(holders("pi"), ["user"]);
        // a2's gpu hold went to the user, queued behind it: no nudge.
        assert_eq!(holders("gpu"), ["user"]);
        assert_eq!(
            grants,
            [crate::resources::Grant {
                name: "gpu".into(),
                holder: "user".into()
            }]
        );
        // There were grants: notify_grants (in gc_loop) announces them.
        assert!(
            !events.iter().any(|e| matches!(e, Event::ResourcesChanged)),
            "{events:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn grant_to_an_agent_gone_in_the_same_tick_is_dropped() {
        let (_t, state) = gc_state();
        register_host(&state, "a1", std::process::id(), t0());
        register_host(&state, "a2", std::process::id(), t0());
        {
            let mut s = state.store.lock().unwrap();
            s.define_resource("pi", None, None, "u", t0()).unwrap();
            s.acquire("pi", "a1", None, t0()).unwrap();
            s.acquire("pi", "a2", None, t0()).unwrap();
            s.acquire("pi", "user", None, t0()).unwrap();
        }
        let now = t0() + chrono::Duration::minutes(20);
        let mut prune = None;
        let (_, grants) = gc_once(&state, now, Some(now - secs(30)), TICK, T, &mut prune);
        // a1 → a2 (gone too) → user: only the user's grant stands.
        assert_eq!(
            grants,
            [crate::resources::Grant {
                name: "pi".into(),
                holder: "user".into()
            }]
        );
    }

    #[test]
    fn stat_state_reads_field_three() {
        assert_eq!(stat_state("42 (a) b) Z 1 2 3"), Some('Z'));
        assert_eq!(stat_state("42 (sleep) S 1 2 3"), Some('S'));
        assert_eq!(stat_state("garbage"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_alive_treats_zombie_as_dead() {
        // Exited but not reaped: a zombie keeps its /proc entry.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        let start = process_start(pid);
        let mut zombie = false;
        for _ in 0..200 {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            if stat_state(&stat) == Some('Z') {
                zombie = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(zombie, "child never became a zombie");
        assert!(!host_alive(pid, None));
        assert!(!host_alive(pid, start.as_deref()));
        child.wait().unwrap();
    }

    #[test]
    fn host_alive_self() {
        let me = std::process::id();
        assert!(host_alive(me, process_start(me).as_deref()));
        assert!(host_alive(me, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_alive_rejects_reused_pid() {
        assert!(!host_alive(std::process::id(), Some("1")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_alive_dead_pid() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!host_alive(pid, None));
        assert!(process_start(pid).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_start_parses_after_last_paren() {
        assert!(
            process_start(std::process::id())
                .unwrap()
                .chars()
                .all(|c| c.is_ascii_digit())
        );
    }
}
