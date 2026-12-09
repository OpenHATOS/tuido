# Plan F — Ideas tab: send a draft to a brainstorming agent, lock, archive — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Plan B's Notes tab becomes the Ideas tab. The user types a draft, presses Esc (normal mode, with confirm) or clicks Send, and the service opens a **new** `hc` agent that brainstorms the draft into tasks with the user. While it runs the draft is locked. When the helper calls `finish_ideas`, the draft is archived and cleared, and one idle working agent on the branch is nudged about the new tasks. If the helper dies first, the draft unlocks untouched.

**Architecture:** A new `idea_batches` table (plus `idea_batch_todos`) in the service; `SendIdeas` snapshots the notes body into a batch, writes it to `~/.tuido/ideas/<batch>.md`, and spawns the helper through plan D's `Herdr::run`. The helper's MCP process registers with `idea_batch` set (plan D `RegisterAgent`), which makes it a planner: the service refuses it `in_progress`/`done` and resource acquisition, records which todos it adds/updates, and offers it `finish_ideas`. GC and the watcher abandon the batch if the helper goes gone. Task nudges use plan D's list-level `enqueue_nudge`.

**Tech Stack:** existing workspace; no new crates (the TUI editor is plan B's `edtui`).

**Spec:** `docs/superpowers/specs/2026-12-09-agents-claims-resources-ideas-design.md`, section "Ideas tab (plan F)" and "Config additions". **Requires plan B** (Notes storage `notes` table, `GetNotes`/`SetNotes`/`Response::Notes`/`Event::NotesChanged`, `get_notes` MCP tool, the Notes tab with `edtui` and 2 s autosave — see `docs/superpowers/specs/2026-12-09-dependency-links-design.md` § Notes) **and plan D** (agents, `Herdr` with `run`, `enqueue_nudge` with `NudgeTarget::List`, `mark_gone`, `ErrorCode::Conflict`). Plan E is not required; if it has shipped, the helper is also refused `AcquireResource`.

## Global Constraints

- Everything in plan D's Global Constraints applies.
- `PROTOCOL_VERSION` becomes the next number after whatever has shipped (5 if D and E shipped).
- A list has at most **one** batch in status `brainstorming` at a time; `SendIdeas` while one exists → `Conflict`.
- Batch statuses: `brainstorming`, `archived`, `abandoned`.
- While a batch is `brainstorming`, `SetNotes` on that list → `Conflict("ideas are being brainstormed in <where>")`. The draft text is never changed by abandon.
- Send needs `hc`: without it, `SendIdeas` → `Invalid("sending ideas needs hc")` and the TUI disables Send with `needs hc`.
- Empty draft (only whitespace) → `Invalid("nothing to send")`.
- Helper name: `tuido-ideas-<last 6 of batch id>`; label `tuido.batch=<batch id>`; env `TUIDO_IDEA_BATCH=<batch id>`; flags `--no-parent --outlive-parent`; cwd = the TUI's cwd from the request.
- Default `ideas.helper_command` (argv after shell-style splitting; `{file}` and `{batch}` substituted):
  `claude "/superpowers:brainstorming Brainstorm the ideas in {file} into tuido tasks for this branch. You are a planner: add and update todos, don't start them. Call finish_ideas when the user is happy."`
- Task nudge text: `tuido: <N> new tasks from your ideas — see list_todos` (N = todos added + updated by the batch, de-duplicated); sent only if N > 0.
- The helper's terminal is left running after finish.
- Copy: TUI banner `brainstorming in <where> — [open] [cancel]`; abandoned message `brainstorm ended without finishing — draft unlocked`; confirm `Send to a new brainstorming agent? y/n`.

## Review Focus

1. **Helper killed mid-brainstorm** — the user closes the helper's pane; the batch must become `abandoned` within seconds (watcher) or 5 minutes (GC), the draft unlocks with exactly the original text, and tasks already written stay. (Task 2: `helper_gone_abandons_and_unlocks`.)
2. **`hc run` fails** (bad command, hc down) — no batch is left `brainstorming`; the draft stays editable; the TUI shows the error. (Task 2: `spawn_failure_leaves_no_batch`.)
3. **Two TUIs on the same branch** — the second sees the lock live (via `IdeasChanged`) and can't save over the locked draft; its unsaved local edits are kept locally and saved once unlocked, as plan B's rule says local edits win. (Task 4: `locked_draft_rejects_local_save_and_retries_after_unlock`.)
4. **Helper tries to do work** — `in_progress`/`done` from the helper are refused with a clear message; it can still add, edit titles/notes/descriptions, link and move. (Task 3: `helper_is_planner_only`.)
5. **Service restarts during brainstorming** — the batch stays `brainstorming` (it's in SQLite); the helper's MCP re-registers; `finish_ideas` still works. (Task 2: `batch_survives_service_restart`.)

---

### Task 1: Batch storage and the lock

**Files:**
- Create: `crates/tuido-service/migrations/000N_idea_batches.sql`, `crates/tuido-service/src/ideas.rs`
- Modify: `crates/tuido-service/src/store.rs` (`MIGRATIONS`; plan B's `set_notes` checks the lock), `crates/tuido-core/src/model.rs`

**Interfaces:**
- Schema: `idea_batches(id TEXT PRIMARY KEY, list_id TEXT NOT NULL REFERENCES lists(id) ON DELETE CASCADE, body TEXT NOT NULL, status TEXT NOT NULL CHECK (status IN ('brainstorming','archived','abandoned')), helper_agent_id TEXT, helper_terminal TEXT, helper_where TEXT, summary TEXT, started_by TEXT NOT NULL, started_at TEXT NOT NULL, finished_at TEXT)` with a partial unique index `ON idea_batches(list_id) WHERE status = 'brainstorming'`; `idea_batch_todos(batch_id TEXT NOT NULL REFERENCES idea_batches(id) ON DELETE CASCADE, todo_id TEXT NOT NULL, change TEXT NOT NULL CHECK (change IN ('added','updated')), PRIMARY KEY (batch_id, todo_id))` — `todo_id` is not a foreign key so history survives deleting the todo; an `added` row is never downgraded to `updated`.
- Produces (`tuido-core::model`): `IdeaBatch { id, key: ListKey, body: String, status: BatchStatus, helper_where: Option<String>, summary: Option<String>, started_at, finished_at: Option<DateTime<Utc>>, todos: Vec<BatchTodo> }`, `enum BatchStatus { Brainstorming, Archived, Abandoned }` (snake_case), `BatchTodo { todo_id, title: Option<String> /* None if deleted */, change: String }`.
- Produces (`impl Store` in `ideas.rs`, `now` explicit):
  - `begin_batch(&mut self, key, actor, now) -> Result<IdeaBatch>` — reads the notes body (plan B storage); `Invalid("nothing to send")` if blank; `Conflict` if one is brainstorming; creates the list if needed.
  - `attach_helper(&mut self, batch_id, terminal: &str, r#where: Option<&str>) -> Result<()>`.
  - `bind_helper_agent(&mut self, batch_id, agent_id) -> Result<()>` — called from `RegisterAgent` with `idea_batch` set.
  - `record_batch_change(&mut self, batch_id, todo_id, change: &str) -> Result<()>`.
  - `finish_batch(&mut self, batch_id, summary: &str, now) -> Result<(IdeaBatch, u32 /* N */)>` — status `archived`, clears the notes body to `''` (updated_by `tuido`), `Invalid` unless brainstorming.
  - `abandon_batch(&mut self, batch_id, reason: &str, now) -> Result<IdeaBatch>` — status `abandoned`, notes body untouched.
  - `active_batch(&self, key) -> Result<Option<IdeaBatch>>`, `batch_for_agent(&self, agent_id) -> Result<Option<String>>`, `list_batches(&self, key, limit: u32) -> Result<Vec<IdeaBatch>>` (newest first, excludes brainstorming).
  - `set_notes` (plan B) returns `Conflict("ideas are being brainstormed in <helper_where or terminal>")` while `active_batch` is `Some`.

- [ ] **Step 1: Write failing tests** in `ideas.rs`: `begin_snapshots_body`, `begin_blank_is_invalid`, `second_begin_conflicts`, `set_notes_locked_while_brainstorming`, `finish_archives_clears_and_counts` (2 added + 1 updated + 1 added-then-updated → N = 3), `abandon_keeps_draft_text`, `list_batches_newest_first_excludes_active`, `deleted_todo_shows_title_none`.
- [ ] **Step 2: Run** `cargo test -p tuido-service ideas` — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(service): idea batches lock and archive the notes draft`.

### Task 2: Sending, spawning the helper, abandon on helper death

**Files:**
- Modify: `crates/tuido-service/src/{server.rs,ideas.rs,agents.rs,watcher.rs,liveness.rs}`, `crates/tuido-core/src/{protocol.rs,config.rs}`
- Test: `crates/tuido-service/tests/server.rs`

**Interfaces:**
- Consumes: Task 1; plan D `Herdr::run`, `RunSpec`, `mark_gone`, `FakeHerdr`.
- Produces:
  - `config::Config` gains `ideas: IdeasConfig { helper_command: Option<String> }` with `fn helper_argv(&self, file: &Path, batch: &str) -> Result<Vec<String>>` (default command from Global Constraints; split with a minimal shell-words splitter supporting double and single quotes and backslash escapes — implement in `config.rs`, no new crate; `Invalid` on unbalanced quotes). `DEFAULT_CONFIG` gains the commented `[ideas]` block.
  - Requests: `SendIdeas { key: ListKey, cwd: PathBuf, hc_terminal: Option<String> }`, `CancelIdeas { key: ListKey }` (user only), `GetIdeas { key: ListKey, #[serde(default)] history: Option<u32> }`, `FinishIdeas { summary: String }` (helper only; batch from the caller's agent).
  - Responses: `Ideas { active: Option<IdeaBatch>, history: Vec<IdeaBatch>, hc: bool }` (`hc` = the service has a `Herdr`, so Send is possible), `IdeasFinished { tasks: u32 }`.
  - `Event::IdeasChanged { key }`.
  - `SendIdeas` handler (async part runs **outside** the store mutex): `begin_batch` → write `paths.home/ideas/<id>.md` (dir mode `0700`) → `herdr.run(RunSpec{…})` → `attach_helper` (with `herdr.get(addr)` for `where`) → publish `IdeasChanged` + `NotesChanged`. If writing the file or `run` fails: `abandon_batch(id, "spawn failed")`, delete the file, return the error (`Internal` with the hc message). Without `herdr` → `Invalid("sending ideas needs hc")` before `begin_batch`. Because `handle` is synchronous today, `SendIdeas` is dispatched in `connection()` to an `async fn handle_send_ideas(state, env) -> Reply` before calling `handle`.
  - Placement: the intent is a new tab in the same herdr space as the TUI. `SendIdeas` therefore also carries `#[serde(default)] hc_terminal: Option<String>` (the TUI's `$HC_TERMINAL_ID`); the builder checks how `hc run` chooses space/tab (e.g. a `herdr.space` label, or running from that terminal) and uses it if `hc` supports it, else accepts `hc`'s default placement.
  - `RegisterAgent` with `idea_batch` → `bind_helper_agent`.
  - `mark_gone` for a helper agent with an active batch → `abandon_batch(…, "helper gone")` + `IdeasChanged` + `NotesChanged`. Also: the watcher treats the helper's terminal (`helper_terminal`) as watched even before the helper's MCP registers; if that terminal ends while the batch is brainstorming, abandon.
  - `CancelIdeas` → `abandon_batch(…, "cancelled")`; the helper keeps running (the user may close it).

- [ ] **Step 1: Write failing tests** (`FakeHerdr`, temp `TUIDO_HOME` paths):
  - `send_spawns_helper_with_batch_env` — after `SendIdeas`, the fake's `run` log has name `tuido-ideas-…`, `cwd` from the request, env `TUIDO_IDEA_BATCH`, label `tuido.batch=…`, argv containing the batch file path; the file holds the draft.
  - `send_without_hc_is_invalid`, `send_blank_is_invalid`.
  - `spawn_failure_leaves_no_batch` (fake `run` → `Err`; `GetIdeas` has `active: None`, notes still editable, file removed).
  - `helper_gone_abandons_and_unlocks` (register helper agent with `idea_batch`, then `mark_gone` → batch `abandoned`, `SetNotes` succeeds, draft text equals original).
  - `helper_terminal_ends_before_register_abandons` (fake reports the helper terminal finished).
  - `cancel_unlocks` and `cancel_by_agent_refused`.
  - `batch_survives_service_restart` (stop/start `serve` on the same DB; `GetIdeas.active` still set).
  - `helper_argv_substitutes_and_splits` and `helper_argv_unbalanced_quote_invalid` (config unit tests).
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(service): send ideas to a new hc brainstorming agent`.

### Task 3: The helper is a planner; `finish_ideas` and the task nudge

**Files:**
- Modify: `crates/tuido-service/src/{store.rs,server.rs,ideas.rs}` (and `resources.rs` if plan E shipped), `crates/tuido-mcp/src/server.rs`, `crates/tuido-mcp/tests/stdio.rs`

**Interfaces:**
- Consumes: Tasks 1–2; plan D `Caller`, `enqueue_nudge(NudgeTarget::List)`.
- Produces:
  - In the server, before executing a request from an agent bound to a batch (`batch_for_agent`): `UpdateTodo` with status `InProgress` or `Done` → `Invalid("brainstorming agents plan; they don't start or finish todos")`; `AcquireResource` → same style refusal. After a successful `AddTodo` → `record_batch_change(added)`; `UpdateTodo`/`MoveTodo`/`AddLink` → `record_batch_change(updated)` for the todo.
  - `FinishIdeas` → `finish_batch` → publish `IdeasChanged` + `NotesChanged` → if N > 0, `enqueue_nudge(NudgeTarget::List(key), "tuido: N new tasks from your ideas — see list_todos")`. The list-level nudge must skip helper agents (plan D's `enqueue_nudge` and `pending_nudges_for` gain the rule: list-level nudges never go to agents with `idea_batch` set). Agent-level nudges to the helper are unaffected.
  - MCP: tool `finish_ideas(summary: String)` — listed only when `TUIDO_IDEA_BATCH` is set (filter the tool list in `list_tools` or register the tool conditionally; builder's choice of rmcp mechanism). When set, `INSTRUCTIONS` gets a helper preamble: "You were started to brainstorm the user's ideas (read them with get_notes) into tasks on this branch, interactively with the user in this terminal. Add and update todos; don't start or finish any, and don't change todos another agent has claimed. Call finish_ideas with a one-line summary when the user is satisfied."
  - MCP `get_notes` description (plan B) changes to: "The user's draft ideas for this branch. A brainstorming agent turns them into tasks; don't act on them directly unless the user asks."

- [ ] **Step 1: Write failing tests**: service — `helper_is_planner_only` (helper's in_progress and done refused; add, title edit, link, move allowed and recorded), `finish_nudges_one_idle_non_helper` (two working agents + helper on the list, `FakeHerdr`; finish; the first to go idle gets exactly one `send_if_idle` with the nudge text, the second none, the helper none), `finish_with_no_changes_sends_no_nudge`, `finish_from_non_helper_refused`; MCP stdio — `finish_ideas_listed_only_for_helper` (two `tuido-mcp` children, one with `TUIDO_IDEA_BATCH` set on the child).
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat: brainstorming helpers plan only; finish_ideas archives and nudges`.

### Task 4: TUI Ideas tab, CLI and docs

**Files:**
- Modify: `crates/tuido-cli/src/tui/{app.rs,mod.rs,ui.rs}` (plan B's Notes tab), `crates/tuido-cli/src/{cli.rs,commands.rs}`, `crates/tuido-cli/tests/cli.rs`, `docs/{protocol.md,mcp-tools.md,cli-and-tui.md,data-model.md,config.md}`

**Interfaces:**
- Consumes: Tasks 1–3; plan B's Notes tab state (editor, dirty flag, autosave timer, `NotesChanged` handling).
- Produces:
  - Tab renamed `Ideas` (still key `2`). `App` gains `ideas: Option<IdeaBatch>` (active), `history: Vec<IdeaBatch>`, `hc_available: bool` (from `Response::Ideas.hc`).
  - Keys/mouse on the Ideas tab: Esc in **normal** mode with a non-empty draft → confirm `Send to a new brainstorming agent? y/n` → `Action::SendIdeas`; Esc in insert mode only leaves insert mode. `[ Send ▸ ]` button (mouse) sends without confirm; it renders disabled with `needs hc` when `hc` is false. While `ideas` is active: editor read-only, banner `brainstorming in <where> — [open] [cancel]`; `[open]` shows `hc attach <terminal>` in the status line (my call: tuido doesn't focus herdr panes itself); `[cancel]` confirms then `Action::CancelIdeas`. On `IdeasChanged` → refetch `GetIdeas`; if the active batch disappeared as abandoned, status line shows `brainstorm ended without finishing — draft unlocked`.
  - `p` toggles `past (N)`: a list of archived/abandoned batches (time, status, summary, task count); Enter opens one read-only with its tasks (titles; `(deleted)` for `None`).
  - Plan B's rule "local edits win" applies when unlocked; while locked, autosave is suspended and unsaved local edits are saved once `IdeasChanged` shows no active batch (`locked_draft_rejects_local_save_and_retries_after_unlock`).
  - CLI: `tuido ideas` prints the draft and, if active, `brainstorming in <where>`; `tuido ideas send` (uses cwd), `tuido ideas cancel`, `tuido ideas history [-n N]`. `tuido notes` stays as an alias of `tuido ideas` (plan B shipped it).
  - Docs: requests/events/statuses in `protocol.md`; `finish_ideas`, helper mode and the `get_notes` wording in `mcp-tools.md`; the Ideas tab, keys, buttons and CLI in `cli-and-tui.md`; tables in `data-model.md`; `[ideas] helper_command` in `config.md`.

- [ ] **Step 1: Write failing tests** (`app.rs`, `ui.rs` buffer tests, `tests/cli.rs`): `esc_in_normal_mode_confirms_send`, `esc_in_insert_mode_only_leaves_insert`, `send_disabled_without_hc`, `locked_banner_and_read_only`, `cancel_confirms`, `locked_draft_rejects_local_save_and_retries_after_unlock`, `abandoned_message_shown`, `history_lists_batches`; CLI `ideas_send_without_hc_errors` (service started without `hc` on PATH: config `[hc] enabled = false`), `ideas_history_empty`.
- [ ] **Step 2: Run** — Expected: FAIL.
- [ ] **Step 3: Implement** and write the docs.
- [ ] **Step 4: Run** the done commands — Expected: pass.
- [ ] **Step 5: Commit** `feat(tui,cli): Ideas tab sends drafts to a brainstorming agent; docs for plan F`.
