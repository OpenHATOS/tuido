# Plan E — Shared resources (global semaphores with queue and nudge) — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Agents (and the user) can define named resources with a slot count — e.g. a Raspberry Pi test rig — acquire and release them, queue first-come when they're busy, and be nudged when they're granted one; holds live and die with the agent like claims.

**Architecture:** Three global tables in the service (`resources`, `resource_holds`, `resource_queue`) plus `resource_activity`. Store methods enforce slots and FIFO; plan D's `mark_gone` transaction also drops holds and queue entries and grants freed slots; grants go out through plan D's `enqueue_nudge`. New protocol requests, four MCP tools, a CLI subcommand, a TUI strip.

**Tech Stack:** existing workspace; no new crates.

**Spec:** `docs/superpowers/specs/2026-12-09-agents-claims-resources-ideas-design.md`, section "Shared resources (plan E)". **Requires plan D** (agents, `Caller`, `mark_gone`, `enqueue_nudge`, notices, `ErrorCode::Conflict`). Read both.

## Global Constraints

- Everything in plan D's Global Constraints applies (commit per task, done commands, dependency rules, next-free migration number, no real `hc` or `~/.tuido` in tests).
- `PROTOCOL_VERSION` becomes `4`.
- Resources are **global** (not per list). Names match `^[a-z0-9._-]{1,64}$`; description at most 1 KiB; `slots` is 1..=64, default 1.
- Queue is FIFO per resource; an agent (or `user`) appears at most once per queue and can't queue for a resource it holds.
- Holder/queue entry is an `agent_id` or the literal `user`. `user` holds are never garbage-collected.
- Grant nudge text: `tuido: resource "<name>" is yours now`. Delete is user-only and refused while held.
- Grant order on release: the freed slot goes to the queue head immediately, in the same transaction as the release.

## Review Focus

1. **Holder dies while others queue** — the slot passes to the queue head, which is nudged; a dead agent in the queue is skipped (removed), not granted. (Task 2: `gone_holder_grants_next_skipping_gone`.)
2. **Slots > 1** — with 2 slots, two agents hold, the third queues; one release grants the third. (Task 1: `two_slots_two_holders_third_queues`.)
3. **Re-acquire and re-queue** — acquiring a resource you already hold returns `held` without a second slot; acquiring while queued returns your current position. (Task 1: `acquire_is_idempotent`.)
4. **Shrinking slots below current holders** — redefining `slots` smaller doesn't evict holders; new grants wait until holders drop below the new count. (Task 1: `shrink_slots_keeps_holders`.)
5. **User hold** — agents queue behind `user`; GC never releases it; only `tuido resources release` does. (Task 2: `user_hold_survives_gc`.)

---

### Task 1: Storage and rules

**Files:**
- Create: `crates/tuido-service/migrations/000N_resources.sql`, `crates/tuido-service/src/resources.rs`
- Modify: `crates/tuido-service/src/store.rs` (`MIGRATIONS`), `crates/tuido-service/src/lib.rs`, `crates/tuido-core/src/model.rs`

**Interfaces:**
- Schema: `resources(name TEXT PRIMARY KEY, slots INTEGER NOT NULL DEFAULT 1 CHECK (slots BETWEEN 1 AND 64), description TEXT, created_at TEXT NOT NULL, created_by TEXT NOT NULL)`; `resource_holds(name TEXT NOT NULL REFERENCES resources(name) ON DELETE CASCADE, holder TEXT NOT NULL, purpose TEXT, acquired_at TEXT NOT NULL, PRIMARY KEY (name, holder))`; `resource_queue(name TEXT NOT NULL REFERENCES resources(name) ON DELETE CASCADE, holder TEXT NOT NULL, purpose TEXT, enqueued_at TEXT NOT NULL, seq INTEGER NOT NULL, PRIMARY KEY (name, holder))`; `resource_activity(id TEXT PRIMARY KEY, name TEXT NOT NULL, actor TEXT NOT NULL, action TEXT NOT NULL, summary TEXT NOT NULL, at TEXT NOT NULL)`. `holder` is not a foreign key (it may be `user`).
- Produces (in `tuido-core::model`): `Resource { name, slots: u32, description: Option<String>, holders: Vec<ResourceHolder>, queue: Vec<ResourceHolder> }`, `ResourceHolder { holder: String, label: String, purpose: Option<String>, since: DateTime<Utc> }` (`label` = `Agent::label()` or `"you"` for `user`).
- Produces (`impl Store` in `resources.rs`, `now` explicit):
  - `define_resource(&mut self, name, slots: Option<u32>, description: Option<&str>, actor, now) -> Result<Resource>` — create or update.
  - `delete_resource(&mut self, name, actor) -> Result<()>` — `Invalid` if held.
  - `acquire(&mut self, name, holder: &str, purpose: Option<&str>, now) -> Result<Acquired>`; `enum Acquired { Held, Queued { position: u32, held_by: Vec<ResourceHolder> } }`. `NotFound` if undefined.
  - `release(&mut self, name, holder: &str, now) -> Result<Vec<Grant>>` — removes a hold **or** a queue entry; `NotFound` if neither. Then `grant_free(name)`.
  - `grant_free(&mut self, name, now) -> Result<Vec<Grant>>` — while `holds < slots` and queue non-empty: move queue head (lowest `seq`) to holds. `pub struct Grant { pub name: String, pub holder: String }`.
  - `list_resources(&self) -> Result<Vec<Resource>>`, `resource_activity(&self, limit: u32) -> Result<Vec<ResourceActivity>>`.
  - Every change logs a `resource_activity` row (`defined`, `acquired`, `queued`, `released`, `granted`, `deleted`).

- [ ] **Step 1: Write failing tests** in `resources.rs`: `define_validates_name_and_slots` (`"Pi 4"` and `slots = 0`/`65` → `Invalid`), `acquire_free_holds`, `acquire_busy_queues_with_position`, `two_slots_two_holders_third_queues`, `release_grants_queue_head_fifo`, `release_while_queued_cancels`, `acquire_is_idempotent`, `shrink_slots_keeps_holders`, `delete_refused_while_held`, `acquire_undefined_not_found`, `activity_records_grant`.
- [ ] **Step 2: Run** `cargo test -p tuido-service resources` — Expected: FAIL.
- [ ] **Step 3: Implement.** Each method is one transaction.
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(service): global resources with slots and FIFO queue`.

### Task 2: Liveness integration and grant nudges

**Files:**
- Modify: `crates/tuido-service/src/agents.rs` (`mark_gone`), `crates/tuido-service/src/server.rs`, `crates/tuido-service/src/liveness.rs`, `crates/tuido-service/src/watcher.rs`

**Interfaces:**
- Consumes: plan D `mark_gone`, `Released`, `enqueue_nudge`, `NudgeTarget::Agent`; Task 1.
- Produces:
  - `Released` gains `pub holds: Vec<String>` (resource names) and `pub grants: Vec<Grant>`. `mark_gone` (same transaction) deletes the agent's holds and queue entries, runs `grant_free` for each affected resource, and adds the released hold names to the agent's "you were timed out" notice (`hold on "pi"`).
  - Every caller of `mark_gone` (deregister, GC, watcher) passes `released.grants` to `notify_grants(state, grants)`, which calls `enqueue_nudge(NudgeTarget::Agent(holder), "tuido: resource \"<name>\" is yours now")` for agent holders (not `user`) and publishes `Event::ResourcesChanged`.
  - `Event::ResourcesChanged` (no key; `concerns` returns true for every subscriber).

- [ ] **Step 1: Write failing tests**: `gone_holder_grants_next_skipping_gone` (A holds, B gone-but-queued is removed by B's own `mark_gone` first, C queued; A gone → C holds and gets a nudge via `FakeHerdr`/notices), `timed_out_notice_lists_holds`, `user_hold_survives_gc` (GC with every agent stale leaves `user` hold), `grant_nudge_falls_back_to_notice` (no herdr; C's next reply carries the grant text).
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(service): release holds with agents and nudge the next in line`.

### Task 3: Protocol, MCP tools, CLI, TUI and docs

**Files:**
- Modify: `crates/tuido-core/src/protocol.rs`, `crates/tuido-service/src/server.rs`, `crates/tuido-mcp/src/server.rs`, `crates/tuido-mcp/tests/stdio.rs`, `crates/tuido-cli/src/{cli.rs,commands.rs}`, `crates/tuido-cli/src/tui/{app.rs,mod.rs,ui.rs}`, `crates/tuido-cli/tests/cli.rs`, `docs/{protocol.md,mcp-tools.md,cli-and-tui.md,data-model.md}`

**Interfaces:**
- Consumes: Tasks 1–2; plan D `Caller` (holder = `caller.agent` or `"user"` when `None`).
- Produces:
  - Requests: `DefineResource { name, slots: Option<u32>, description: Option<String> }`, `DeleteResource { name }` (user only: an envelope with `agent` → `Invalid("only the user can delete resources")`), `AcquireResource { name, purpose: Option<String> }`, `ReleaseResource { name, #[serde(default)] holder: Option<String> }` (`holder` is the force-release target; only honoured without `agent`), `ListResources`, `ResourceActivity { limit: Option<u32> }`.
  - Responses: `Resources { resources: Vec<Resource> }`, `Acquired { held: bool, position: Option<u32>, held_by: Vec<ResourceHolder> }`, `ResourceActivity { entries: Vec<ResourceActivity> }`.
  - MCP tools (compact JSON): `list_resources()`, `define_resource(name, slots?, description?)`, `acquire_resource(name, purpose?)` → `{"held":true}` or `{"queued":2,"held_by":["tuido / 3: running smoke tests (4m)"]}` with text "you'll get a 'tuido:' notice when it's yours", `release_resource(name)`. Instructions gain: "Before using shared hardware or another exclusive resource, acquire_resource it; if queued, do other work until a 'tuido:' notice says it's yours. Release it as soon as you're done."
  - CLI: `tuido resources` (table: name, slots, holders with label/purpose/age, queue length), `tuido resources define <name> [--slots N] [--description …]`, `tuido resources acquire <name> [--purpose …]` (as `user`), `tuido resources release <name> [--holder <agent-label-or-id>]`, `tuido resources rm <name>`, `tuido resources log`.
  - TUI: a one-line resources strip under the header when any resource exists: `pi ■ tuido / 3 (+2) · phones □□` (■ held, □ free slot, `(+N)` queued); refreshed on `ResourcesChanged`. Key `R` opens a small picker listing resources; Enter on a held one asks `Force-release pi from tuido / 3? y/n`.

- [ ] **Step 1: Write failing tests**: protocol roundtrips for each new request; service `tests/server.rs` `delete_resource_by_agent_refused`, `force_release_needs_user`; `tests/stdio.rs` `acquire_queue_and_grant_between_two_mcp` (A acquires `pi`, B acquires → queued 1; A releases; B's next tool reply ends with `resource "pi" is yours now`); `tests/cli.rs` `resources_define_acquire_release`; `app.rs` `resources_strip_renders`, `r_force_release_confirms`.
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement** and update the four docs.
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat: shared resources over protocol, MCP, CLI and TUI; docs for plan E`.
