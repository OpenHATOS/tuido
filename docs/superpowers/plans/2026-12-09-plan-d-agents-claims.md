# Plan D — Agent registry, liveness, nudges and task claims — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every `tuido-mcp` process registers as an agent (with its herdr terminal, tab and space when it runs in `hc`), stays alive through a background heartbeat, and is garbage-collected when it vanishes. Starting a todo claims it as a hard lock against other agents, with a user override. The service can nudge an idle agent by typing into its `hc` terminal, with a tool-reply footer as the fallback.

**Architecture:** All state lives in `tuido-service`'s SQLite store (new tables `agents`, `claims`, `nudges`). A new `herdr` module in the service wraps the `hc` CLI behind a trait (real impl shells out with `tokio::process`; a fake for tests). A GC task ticks every 30 s; a watcher task follows `hc events --json` and re-checks registered terminals with `hc get`. The envelope gains an optional `agent` id, and replies gain `notices` that `tuido-mcp` appends as a footer line.

**Tech Stack:** existing workspace (Rust 2024, rusqlite, tokio, rmcp, ratatui, clap). No new crates: `hc` is a subprocess; process liveness reads `/proc`.

**Spec:** `docs/superpowers/specs/2026-12-09-agents-claims-resources-ideas-design.md`, section "Agents (plan D)", plus Goals, Anti-goals, Constraints and "Config additions". Read it alongside this plan.

## Global Constraints

- Work on `main`; commit at the end of every task; end messages with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Done = `cargo build --workspace`, `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check` pass at the end of every task.
- AGENTS.md rules hold: binaries depend only on `tuido-core`; `rusqlite` only in the service; protocol types only in `tuido_core::protocol` (and `docs/protocol.md` changes with them); no `unwrap`/`expect` outside tests; tests never mutate process env, never use the real `~/.tuido`, never run a real `hc`.
- New schema is a new migration file named with the **next free number** at execution time (`0003` if plan B hasn't shipped `0003_notes.sql`, else `0004`, …), registered in `MIGRATIONS`.
- `PROTOCOL_VERSION` becomes `3`.
- Values from the spec: heartbeat every **60 s**; agent gone after **300 s** without a heartbeat; GC tick every **30 s**; gone agents pruned after **7 days**; deregister timeout **1 s**; nudge text starts `tuido: `; `done` and `idle` hc states both mean idle.
- The user override keys off **no `agent` on the envelope** (CLI/TUI), never the actor string.
- Built-in subagents of one session share its agent (one MCP process = one agent).
- `hc` failures (binary missing, non-zero exit, bad JSON) are logged at `warn` and treated as "no information"; never fatal, never release an agent on their own.

## Review Focus

1. **Suspend/resume** — the machine sleeps 20 minutes; on wake, no agent loses claims because of the gap. (Task 4: `gc_skips_release_after_clock_gap`.)
2. **PID reuse** — the agent's host process exits and the OS reuses its pid for another program; the agent must still be detected gone. (Task 4: `host_alive_rejects_reused_pid`.)
3. **Agent passes `actor: "user"`** — it must not bypass another agent's claim. (Task 3: `actor_user_string_does_not_override`.)
4. **Service restart while agents run** — agents and claims survive the restart (they're in SQLite); MCP processes keep heartbeating; an agent unknown to the service (DB wiped) re-registers on the next heartbeat. (Task 7: `heartbeat_reregisters_when_unknown`.)
5. **`hc` flakes** — `hc get` failing or timing out must not mark an agent gone; only a successful reply with `state != "live"` or a missing terminal does. (Task 6: `hc_error_does_not_release`.)

---

### Task 1: Protocol, model and config types

**Files:**
- Modify: `crates/tuido-core/src/protocol.rs`, `crates/tuido-core/src/model.rs`, `crates/tuido-core/src/config.rs`, `crates/tuido-core/src/client.rs`
- Modify (compile only): every construction of `Envelope`, `Reply`, `Todo` across the workspace

**Interfaces:**
- Produces:
  - `Envelope` gains `#[serde(default, skip_serializing_if = "Option::is_none")] pub agent: Option<String>` (the `agent_id`).
  - `Reply` gains `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub notices: Vec<String>`.
  - `ErrorCode::Conflict` (wire `"conflict"`).
  - `model::Agent { pub id: String, pub actor: String, pub key: ListKey, pub pid: u32, pub host_pid: u32, pub hc_terminal: Option<String>, pub hc_space: Option<String>, pub hc_tab: Option<String>, pub hc_where: Option<String>, pub hc_state: Option<String>, pub registered_at: DateTime<Utc>, pub last_seen: DateTime<Utc>, pub gone_at: Option<DateTime<Utc>>, #[serde(default)] pub idea_batch: Option<String> }` and `impl Agent { pub fn label(&self) -> String }` → `hc_where` if set, else `hc_terminal`, else `actor`.
  - `Todo` gains `#[serde(default, skip_serializing_if = "Option::is_none")] pub claimed_by: Option<String>` (the claimer's `Agent::label()`, filled by the service).
  - `Request::RegisterAgent { agent_id: String, key: ListKey, pid: u32, host_pid: u32, hc_terminal: Option<String>, #[serde(default)] idea_batch: Option<String> }`, `Request::Heartbeat { agent_id: String }`, `Request::DeregisterAgent { agent_id: String }`, `Request::ListAgents { key: ListKey, #[serde(default)] all: bool }`, `Request::Unclaim { key: ListKey, id: String }`.
  - `Response::Agents { agents: Vec<Agent> }`, `Response::Ok` (for heartbeat/register/deregister).
  - `Event::AgentsChanged { key: ListKey }`; `server::concerns` matches it on `key`.
  - `config::Config` gains `hc: HcConfig { enabled: Option<bool>, path: Option<PathBuf> }`, `agents: AgentsConfig { heartbeat_secs: Option<u64>, timeout_secs: Option<u64> }` with `fn heartbeat(&self) -> Duration` (default 60 s) and `fn timeout(&self) -> Duration` (default 300 s); `DEFAULT_CONFIG` gains the commented `[hc]` and `[agents]` blocks from the spec.
  - `ServiceClient::call_as(&mut self, actor: &str, agent: Option<&str>, req: Request) -> Result<(Response, Vec<String>)>`; existing `call` delegates with `None` and drops notices.
  - `PROTOCOL_VERSION = 3`.

- [ ] **Step 1: Write failing wire-format tests** in `protocol.rs`:

```rust
#[test]
fn envelope_agent_is_optional_on_the_wire() {
    let old = r#"{"id":1,"actor":"user","req":{"type":"Ping"}}"#;
    let env: Envelope = serde_json::from_str(old).unwrap();
    assert_eq!(env.agent, None);
    assert!(!serde_json::to_string(&env).unwrap().contains("agent"));
}

#[test]
fn reply_notices_default_empty_and_skip() {
    let r: Reply = serde_json::from_str(r#"{"id":1,"ok":{"type":"Pong"}}"#).unwrap();
    assert!(r.notices.is_empty());
    assert!(!serde_json::to_string(&r).unwrap().contains("notices"));
}

#[test]
fn register_agent_roundtrip() { /* serialize → deserialize equals; type tag "RegisterAgent" */ }

#[test]
fn conflict_code_is_snake_case() {
    assert_eq!(serde_json::to_string(&ErrorCode::Conflict).unwrap(), "\"conflict\"");
}
```

Plus in `model.rs`: `agent_label_prefers_where_then_terminal_then_actor`; in `config.rs`: `agents_defaults_are_60_and_300` and `default_config_parses_with_hc_and_agents`.

- [ ] **Step 2: Run** `cargo test -p tuido-core` — Expected: FAIL (fields/variants missing).
- [ ] **Step 3: Implement** the types above; fix every constructor in other crates with `agent: None`, `notices: vec![]`, `claimed_by: None` and stub match arms returning `ServiceError::Core(Error::NotImplemented(..))` for the new requests.
- [ ] **Step 4: Run** the four done commands — Expected: all pass.
- [ ] **Step 5: Commit** `feat(core): agent, claim and notice protocol types (protocol 3)`.

### Task 2: Agent and nudge storage

**Files:**
- Create: `crates/tuido-service/migrations/000N_agents_claims.sql`
- Create: `crates/tuido-service/src/agents.rs` (store methods as `impl Store` in its own file; `pub(crate) conn` is already reachable)
- Modify: `crates/tuido-service/src/store.rs` (`MIGRATIONS`), `crates/tuido-service/src/lib.rs`

**Interfaces:**
- Schema:
  - `agents(id TEXT PRIMARY KEY, actor TEXT NOT NULL, list_id TEXT REFERENCES lists(id) ON DELETE SET NULL, project TEXT NOT NULL, branch TEXT, pid INTEGER NOT NULL, host_pid INTEGER NOT NULL, host_start TEXT, hc_terminal TEXT, hc_space TEXT, hc_tab TEXT, hc_where TEXT, hc_state TEXT, idle_since TEXT, idea_batch TEXT, registered_at TEXT NOT NULL, last_seen TEXT NOT NULL, gone_at TEXT)` — `project`/`branch` are stored so an agent on a never-written list still has a key; `list_id` is filled lazily once the list exists.
  - `claims(todo_id TEXT PRIMARY KEY REFERENCES todos(id) ON DELETE CASCADE, agent_id TEXT NOT NULL REFERENCES agents(id), claimed_at TEXT NOT NULL)`.
  - `nudges(id TEXT PRIMARY KEY, agent_id TEXT REFERENCES agents(id), project TEXT, branch TEXT, text TEXT NOT NULL, created_at TEXT NOT NULL, delivered_at TEXT, delivered_to TEXT)` — exactly one of `agent_id` (agent-level) or `project` (list-level, used by plan F) is set.
- Produces (`impl Store`, all take `now: DateTime<Utc>` explicitly so tests control time):
  - `register_agent(&mut self, reg: AgentReg<'_>, actor: &str, now) -> Result<Agent>` — upsert; clears `gone_at`. `AgentReg { id, key, pid, host_pid, host_start: Option<&str>, hc_terminal, idea_batch }`.
  - `set_agent_hc(&mut self, id: &str, info: &TerminalInfo) -> Result<()>` (space/tab/where/state; `TerminalInfo` from Task 5 — define the struct here in `agents.rs` and re-export it from `herdr.rs` later).
  - `heartbeat(&mut self, id: &str, actor: &str, now) -> Result<HeartbeatOutcome>`; `enum HeartbeatOutcome { Alive, Unknown, Returned { released: Vec<String> } }` — `Returned` when the agent was gone: it is revived (`gone_at = NULL`) and `released` is the notice text recorded at release time (see `mark_gone`).
  - `deregister_agent(&mut self, id: &str, now) -> Result<Released>` = `mark_gone(id, "deregistered", now)`.
  - `mark_gone(&mut self, id: &str, reason: &str, now) -> Result<Released>`; `pub struct Released { pub keys: Vec<ListKey>, pub claims: Vec<(ListKey, String /*todo id*/, String /*title*/)> }`. In one transaction: delete the agent's claims and set those todos `status = 'pending'` with activity `claim released: <label> <reason>` (actor `tuido`), store an agent-level nudge `tuido: you were timed out — released claim on "<title>", …` (delivered only if the agent returns), set `gone_at`. Plan E extends this function's transaction for resource holds.
  - `list_agents(&self, key: Option<&ListKey>) -> Result<Vec<Agent>>` — live only (`gone_at IS NULL`), ordered by `registered_at`.
  - `live_agents(&self) -> Result<Vec<Agent>>` and `stale_agents(&self, cutoff) -> Result<Vec<String>>` (live with `last_seen < cutoff`).
  - `touch_all(&mut self, now) -> Result<()>` (sets every live agent's `last_seen = now`; used by the suspend rule).
  - `prune_gone(&mut self, before) -> Result<usize>`.
  - `add_nudge(&mut self, target: NudgeTarget<'_>, text: &str, now) -> Result<String>`; `enum NudgeTarget<'a> { Agent(&'a str), List(&'a ListKey) }`.
  - `pending_nudges_for(&self, agent_id: &str) -> Result<Vec<(String, String)>>` (id, text): agent-level for it, plus list-level for its key, oldest first.
  - `deliver_nudge(&mut self, nudge_id: &str, agent_id: &str, now) -> Result<bool>` — `UPDATE … WHERE id = ? AND delivered_at IS NULL`; returns whether this call delivered it (so a list-level nudge goes to exactly one agent).

- [ ] **Step 1: Write failing tests** in `agents.rs`:
  - `register_then_list_shows_agent_on_key` (two agents on two keys; `list_agents(Some(k1))` returns only one).
  - `register_is_upsert_and_revives` (register, `mark_gone`, register again → live, `gone_at` none).
  - `heartbeat_unknown_agent` → `Unknown`.
  - `heartbeat_after_gone_returns_released_notice` → `Returned { released }` with one string containing the claimed todo's title (claim inserted directly via SQL; claims API is Task 3).
  - `mark_gone_releases_claims_to_pending` (todo `in_progress` claimed → `pending`, claim row gone, activity entry `claim released: …`).
  - `stale_agents_uses_cutoff`, `prune_gone_removes_old_only`.
  - `list_nudge_delivers_once` (two agents on a key, `deliver_nudge` true for the first, false for the second).
  - `migration_keeps_existing_todos` (open a v2 DB with rows, migrate, rows intact).
- [ ] **Step 2: Run** `cargo test -p tuido-service agents` — Expected: FAIL.
- [ ] **Step 3: Implement** the migration and methods.
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(service): agents, claims and nudges tables`.

### Task 3: Claims and the hard lock

**Files:**
- Modify: `crates/tuido-service/src/store.rs` (`update_todo`, `move_todo`, `delete_todo`, hydration), `crates/tuido-service/src/agents.rs`, `crates/tuido-service/src/error.rs`

**Interfaces:**
- Consumes: Task 2 tables.
- Produces:
  - `pub struct Caller<'a> { pub actor: &'a str, pub agent: Option<&'a str> }`. `update_todo`, `move_todo`, `delete_todo` take `caller: Caller<'_>` instead of `actor: &str` (callers in `server.rs` and tests updated). `add_todo`, `add_link`, `remove_link` keep `actor` (not lock-checked: the spec allows others to add children and links).
  - `ServiceError::Conflict(String)` → `ErrorCode::Conflict`.
  - Rules in `update_todo`: if the todo is claimed by agent X and `caller.agent` is `Some(Y != X)` → `Conflict("claimed by <label> since <HH:MM>")`. If `caller.agent` is `Some(A)` and the new status is `InProgress` → insert/keep claim for A. Status `Done` or `Pending` from anyone → delete the claim. `caller.agent == None` (user) is never refused and its status change deletes the claim.
  - `move_todo` / `delete_todo`: same refusal for another agent; user allowed (delete cascades the claim).
  - `pub fn unclaim(&mut self, key: &ListKey, id: &str, actor: &str) -> Result<Todo>` — removes the claim, logs `unclaimed`, leaves status alone.
  - Hydration fills `Todo::claimed_by` with the claimer's `Agent::label()`.

- [ ] **Step 1: Write failing tests** (store tests):
  - `starting_claims_for_agent` (A sets in_progress → `claimed_by` = A's label).
  - `other_agent_refused_update_move_delete` (B's update, move, delete each → `Conflict`, message contains A's label).
  - `other_agent_may_add_child_and_link` (B adds child under the claimed todo and links it → ok).
  - `done_or_pending_releases_claim`.
  - `user_overrides_and_releases` (caller agent `None` sets done on A's claim → ok, claim gone).
  - `actor_user_string_does_not_override` (caller `{ actor: "user", agent: Some("B") }` → `Conflict`).
  - `unclaim_keeps_status`.
  - `starting_claimed_by_self_is_noop`.
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(service): claims lock todos to the agent that started them`.

### Task 4: Liveness: host process check, timeout GC, suspend rule

**Files:**
- Create: `crates/tuido-service/src/liveness.rs`
- Modify: `crates/tuido-service/src/server.rs` (spawn the GC task in `serve`), `crates/tuido-service/src/lib.rs`

**Interfaces:**
- Produces:
  - `pub fn process_start(pid: u32) -> Option<String>` — field 22 (`starttime`) of `/proc/<pid>/stat`, parsed after the last `)`; `None` if unreadable. `#[cfg(not(target_os = "linux"))]` returns `None`.
  - `pub fn host_alive(pid: u32, start: Option<&str>) -> bool` — `/proc/<pid>` exists and (if `start` is `Some`) `process_start(pid)` equals it. Non-Linux: `true` (fall back to the timeout).
  - `pub struct GcPlan { pub gone: Vec<(String, &'static str)>, pub touch_all: bool }` and `pub fn plan_gc(now, prev_tick: Option<DateTime<Utc>>, timeout: Duration, agents: &[AgentLiveness]) -> GcPlan`; `AgentLiveness { id, last_seen, host_alive: bool }`. Pure: if `prev_tick` is more than `timeout` before `now` → `touch_all = true, gone = []`. Else gone = host dead (`"exited"`) or `last_seen < now - timeout` (`"timed out"`).
  - `pub async fn gc_loop(state: Arc<State>, tick: Duration, timeout: Duration)` — every tick: read `live_agents`, compute `host_alive` per agent (host_start is recorded by `register_agent` via `process_start(host_pid)` in the server handler), apply `plan_gc`, call `mark_gone`/`touch_all`, publish `AgentsChanged` (and `TodoChanged` for released todos), and once per hour `prune_gone(now - 7 days)`.
  - `serve` gains a `ServeOptions { gc_tick: Duration, timeout: Duration, herdr: Option<Arc<dyn Herdr>> }` parameter (tests pass short durations; `herdr` is used from Task 6). `main.rs` builds it from config (`gc_tick` fixed 30 s).

- [ ] **Step 1: Write failing tests**:
  - `plan_gc_times_out_stale` / `plan_gc_releases_dead_host` / `gc_skips_release_after_clock_gap` (prev tick 20 min ago → `touch_all`, no gone).
  - `host_alive_self` (`host_alive(std::process::id(), process_start(own pid).as_deref())` is true).
  - `host_alive_rejects_reused_pid` (own pid with a wrong start string → false).
  - `host_alive_dead_pid` (spawn `true`, wait, use its pid → false).
  - Integration in `tests/server.rs`: `gc_releases_agent_whose_host_exits` — spawn `sleep 30`, register an agent with that pid as `host_pid`, claim a todo, kill the child, run `serve` with `gc_tick = 100ms`; within 2 s the todo is `pending` and unclaimed.
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement.** Hold the store mutex only inside each synchronous step; never across `.await`.
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(service): garbage-collect agents by host process and heartbeat timeout`.

### Task 5: The `hc` adapter

**Files:**
- Create: `crates/tuido-service/src/herdr.rs`
- Modify: `crates/tuido-service/Cargo.toml` (tokio feature `process`), `crates/tuido-service/src/lib.rs`

**Interfaces:**
- Produces:
  - `pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;`
  - `pub struct TerminalInfo { pub address: String, pub state: String, pub status: Option<String>, pub space: Option<String>, pub tab: Option<String>, pub r#where: Option<String> }` — parsed from `hc get <t> --json`: `address`, `state`, `status.state`, `labels."herdr.space"`, `labels."herdr.tab"`, `labels.where`. (Move the struct here from Task 2 and re-export.)
  - `pub enum SendOutcome { Sent, NotIdle }`
  - `pub struct RunSpec { pub name: String, pub cwd: PathBuf, pub argv: Vec<String>, pub env: Vec<(String, String)>, pub labels: Vec<(String, String)> }` (used by plan F).
  - `pub trait Herdr: Send + Sync { fn get(&self, t: &str) -> BoxFut<'_, Result<Option<TerminalInfo>, HcError>>; fn send_if_idle(&self, t: &str, text: &str) -> BoxFut<'_, Result<SendOutcome, HcError>>; fn run(&self, spec: RunSpec) -> BoxFut<'_, Result<String /*address*/, HcError>>; fn events(&self) -> BoxFut<'_, Result<mpsc::Receiver<String /*terminal address*/>, HcError>>; }`
  - `pub struct HcCli { path: PathBuf }`, `impl HcCli { pub async fn detect(cfg: &HcConfig) -> Option<HcCli> }` — `None` if `enabled == Some(false)` or `<path> server status` fails/times out (2 s).
  - `HcCli` impl: `get` → `hc get <t> --json` (exit non-zero with "not found"-style output → `Ok(None)`; other failures → `Err`); `send_if_idle` → `hc send --if idle <t> <text>` (non-zero exit because not idle → `NotIdle`; builder confirms the exact exit/output by running `hc send --if idle` against a working terminal); `run` → `hc run --bg --json --name … --cwd … --no-parent --outlive-parent --label k=v… -- <argv>` with `env` set on the child, returns `address`; `events` → spawns `hc events --json`, reads lines, sends the `terminal` of each `{"method":"event","params":{"terminal":…}}` line and every `address` of the first snapshot line (`{"terminals":[…]}`); the channel closes when the child exits. Every call has a 5 s timeout (except `events`).
  - `pub struct FakeHerdr` — a plain `pub` type in `herdr.rs` (not `cfg(test)`, so `tests/server.rs` can use it; it has no runtime cost) with settable terminals (`set(addr, Option<TerminalInfo>)`, `fail_get(bool)`), a log of `send_if_idle` calls, a scripted `NotIdle`, a log of `run` specs, and `emit(addr)` to push an event.

- [ ] **Step 1: Write failing tests** for the pure parsers: `parse_get_json` (use the real `hc get` JSON shape captured in the spec recon — address `t1r`, labels with `herdr.space`, `herdr.tab`, `where: "tuido / 4"`, `status.state: "working"`), `parse_get_json_null_status`, `parse_events_snapshot_line`, `parse_events_event_line`, `parse_events_ignores_garbage`. Plus `detect_disabled_by_config` and `detect_none_for_missing_binary` (`path = "/nonexistent/hc"`).
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement** `HcCli` with `tokio::process::Command`, `kill_on_drop(true)`, stdin null.
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(service): hc adapter behind a trait`.

### Task 6: hc watcher, nudge delivery and reply notices

**Files:**
- Create: `crates/tuido-service/src/watcher.rs`
- Modify: `crates/tuido-service/src/server.rs` (`handle` passes `env.agent`; `RegisterAgent`/`Heartbeat`/`DeregisterAgent`/`ListAgents`/`Unclaim` arms; notices), `crates/tuido-service/src/main.rs` (detect `HcCli`, pass in `ServeOptions`)

**Interfaces:**
- Consumes: Tasks 2–5.
- Produces:
  - `handle(state, env)`: `execute` gets `Caller { actor, agent: env.agent.as_deref() }`. Any request carrying `agent` counts as a heartbeat for it (`heartbeat()`, ignoring `Unknown`). After executing, if `agent` is set, `pending_nudges_for(agent)` are each `deliver_nudge`d to it and their texts go into `Reply::notices`.
  - `RegisterAgent` arm: `register_agent` with `host_start = liveness::process_start(host_pid)`; then, if `herdr` is set and `hc_terminal` is `Some`, spawns a task: `herdr.get(t)` → `set_agent_hc` → publish `AgentsChanged`. Replies `Response::Ok`.
  - `Heartbeat` arm: `Unknown` → `ServiceError::NotFound("agent")` (MCP re-registers on this); `Returned { released }` → notices carry `released`.
  - `pub async fn watch(state: Arc<State>, herdr: Arc<dyn Herdr>)` — loop: `events()`; on start (and every restart) **reconcile**: `get` each live agent's terminal; per address received, if it's a registered agent's terminal, `get` it and apply `on_terminal(agent, info)`; on channel close, back off 1 s → 2 s → … max 30 s and restart.
  - `fn on_terminal(...)`: `Ok(None)` or `state != "live"` → `mark_gone(id, "terminal ended")`. `Err(_)` → nothing. Otherwise store `hc_state`; when status becomes `done`/`idle` from anything else, set `idle_since = now` and call `try_nudge(agent)`.
  - `pub async fn try_nudge(state, herdr, agent_id)` — for each `pending_nudges_for(agent)`: `send_if_idle(terminal, text)`; on `Sent` → `deliver_nudge` (if it returns false, another agent got a list-level nudge first — fine, the duplicate text was already typed only if the race lost; to avoid that, call `deliver_nudge` **before** sending and, on `NotIdle`, un-deliver with `UPDATE nudges SET delivered_at = NULL, delivered_to = NULL WHERE id = ?`). Expose `Store::undeliver_nudge(id)`.
  - `pub fn enqueue_nudge(state, herdr, target, text)` — stores it, then for `Agent(id)` calls `try_nudge(id)` if that agent's `hc_state` is idle; for `List(key)` tries the live non-helper agents on the key whose `hc_state` is idle, longest-idle (`idle_since` ascending) first, stopping at the first `Sent`. (Plans E and F call this.)
  - `ListAgents` → `Response::Agents`; `Unclaim` → `store.unclaim` + `TodoChanged`.

- [ ] **Step 1: Write failing tests** (with `FakeHerdr`, in `watcher.rs` and `tests/server.rs`):
  - `terminal_finished_marks_gone` (fake terminal state `finished` → claims released).
  - `missing_terminal_marks_gone` (`get` → `Ok(None)`).
  - `hc_error_does_not_release` (`get` → `Err`).
  - `idle_transition_sends_pending_nudge` (agent nudge stored while `working`; fake flips to `done`; one `send_if_idle` with the text; nudge delivered).
  - `not_idle_keeps_nudge_pending` (scripted `NotIdle` → nudge still pending; next idle transition sends it).
  - `list_nudge_goes_to_longest_idle_only` (two idle agents; exactly one `send_if_idle` call, to the one with the older `idle_since`).
  - `notices_ride_on_next_reply` (no hc; agent-level nudge stored; the agent's next `GetList` reply has it in `notices`; the one after doesn't).
  - `register_fills_hc_where` (fake `get` returns `where: "tuido / 3"`; after register, `ListAgents` shows it).
  - `reconcile_on_start_releases_dead` (agent registered in DB with terminal the fake reports finished; starting `watch` releases it).
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(service): hc watcher, nudges and reply notices`.

### Task 7: `tuido-mcp`: register, heartbeat, deregister, footer, `list_agents`

**Files:**
- Modify: `crates/tuido-mcp/src/main.rs`, `crates/tuido-mcp/src/server.rs`
- Create: `crates/tuido-mcp/src/lifecycle.rs`
- Test: `crates/tuido-mcp/tests/stdio.rs`

**Interfaces:**
- Consumes: Task 1 (`call_as`, new requests), Task 6 (service behaviour).
- Produces:
  - `TuidoMcp::call` uses `call_as(actor, Some(&self.proc_id), req)` and `send` appends the notices to the tool result as one extra text block: `notices.join(" · ")` (each already starts `tuido: `; keep only the first `tuido: ` prefix when joining).
  - `lifecycle::registration(&TuidoMcp) -> Request` — `RegisterAgent { agent_id: proc_id, key, pid: std::process::id(), host_pid: std::os::unix::process::parent_id(), hc_terminal: env HC_TERMINAL_ID (non-blank), idea_batch: env TUIDO_IDEA_BATCH (non-blank) }` (reading env is fine in the binary; tests set env on the spawned child).
  - `lifecycle::heartbeat_loop(server: TuidoMcp, every: Duration)` — sends `RegisterAgent` once, then `Heartbeat` every `every`; a `not_found` error triggers `RegisterAgent` again; service unreachable is logged at `debug` and retried next tick (it does **not** auto-start the service for heartbeats; use `ServiceClient::connect`, not `ensure_running`).
  - `main.rs`: spawn `heartbeat_loop(server.clone(), cfg.agents.heartbeat())` before `serve`; after `running.waiting()` returns, send `DeregisterAgent` with a 1 s `tokio::time::timeout`. `TuidoMcp` derives `Clone` (fields are cheap; wrap in `Arc` if needed).
  - Tool `list_agents(all: Option<bool>)` → compact JSON `[{ "agent": label, "actor", "state": hc_state, "you": bool }]`.
  - `INSTRUCTIONS` gains: "Starting a todo (in_progress) claims it for you until you finish it or set it back to pending; other agents can't change a todo you've claimed. Lines starting 'tuido:' at the end of a reply are notices for you."

- [ ] **Step 1: Write failing tests**:
  - Unit: `registration_reads_hc_terminal` (construct with explicit env values via a `registration_from(env: impl Fn(&str) -> Option<String>)` helper, so tests don't touch process env), `footer_joins_notices`.
  - `tests/stdio.rs`: rename the tool-count test to reflect **12** tools (or the current count + 1; assert on the presence of `list_agents`). New `registers_and_deregisters_with_real_service`: start the service binary with a temp `TUIDO_HOME`, spawn `tuido-mcp` with `HC_TERMINAL_ID=t99`, do the MCP handshake, call `list_agents` → one agent, `you: true`; close stdin; within 2 s a fresh `ListAgents` from a test client shows none. Stop the service at the end (pid from `serve.lock`, as `tests/autostart.rs` does).
  - `heartbeat_reregisters_when_unknown`: `tuido-mcp` reads an undocumented env `TUIDO_HEARTBEAT_MS` (tests set it to 200 on the child only) that overrides the heartbeat interval. Start service + MCP; stop the service, delete `tuido.db*`, start it again; within 1 s `ListAgents` shows the agent (re-registered after `not_found`).
  - `claim_conflict_between_two_mcp_processes`: two `tuido-mcp` children; A adds and starts a todo; B's `update_todo` to done returns a tool error containing `claimed by`.
- [ ] **Step 2: Run** `cargo test -p tuido-mcp` — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(mcp): register, heartbeat and deregister; notices footer; list_agents`.

### Task 8: CLI, TUI and docs

**Files:**
- Modify: `crates/tuido-cli/src/{cli.rs,commands.rs}`, `crates/tuido-cli/src/tui/{app.rs,mod.rs,ui.rs}`, `crates/tuido-cli/tests/cli.rs`
- Modify: `docs/protocol.md`, `docs/mcp-tools.md`, `docs/cli-and-tui.md`, `docs/data-model.md`, `docs/config.md`, `docs/architecture.md`

**Interfaces:**
- Consumes: Tasks 1, 3, 6.
- Produces:
  - CLI `tuido agents [--all]` — one line per agent: `<label>  <actor>  <state or "-">  <branch>  seen 12s ago`. `tuido unclaim <id>` (short ids accepted, as other commands). `tuido ls` shows `⚑ <label>` after claimed todos.
  - TUI: claimed rows show `⚑ <label>` (dim); header gains `agents: <label> ●|○ …` (● working, ○ idle/unknown), refreshed on `AgentsChanged`; key `C` on a claimed todo asks `Unclaim from <label>? y/n` and sends `Unclaim`. `App` gains `agents: Vec<Agent>` and `Action::Unclaim(String)`.
  - Docs: every new request/response/event/error code in `protocol.md`; `list_agents`, claims and the footer in `mcp-tools.md`; `agents`, `unclaim`, `C`, markers in `cli-and-tui.md`; tables in `data-model.md` (schema version bump); `[hc]`/`[agents]` in `config.md`; the GC task and watcher in `architecture.md` (processes section: the service may run `hc events` as a child).

- [ ] **Step 1: Write failing tests**: `app.rs` — `c_on_claimed_asks_then_unclaims`, `c_on_unclaimed_does_nothing`, `agents_strip_renders_labels` (ui test buffer); `tests/cli.rs` — `agents_lists_none_then_one` (register via a raw client in the test) and `unclaim_by_short_id`.
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement** and write the docs.
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(cli,tui): agents, claim markers and unclaim; docs for plan D`.
