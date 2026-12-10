# Plan B — TUI views, mouse, search view, notes — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The TUI gets a view stack (a detail view and a search view on top of a main view with Todos and Notes tabs) and works with the mouse. Each branch gets one notes document: the user edits it in a vim-style editor that autosaves after 2 s, and agents read it through `get_notes`.

**Architecture:** Migration `0003_notes.sql` adds a `notes` table keyed by list. `GetNotes`/`SetNotes` go through the usual store → server → event path, and `SetNotes` publishes `NotesChanged`. `App` stays pure. It gains `key`, `todos`, `tab`, a `stack: Vec<View>`, notes state wrapping `edtui`, and a `HitMap` that `ui::render` refills every frame, so a click looks up its target without recomputing layout. `mod.rs` turns `App`'s actions into requests. Requests that answer with data (search, another list, a notes save) return a `Msg` back to the loop, and the loop also waits on the autosave deadline.

**Tech Stack:** Rust 2024, ratatui 0.30 (crossterm 0.29 through `ratatui::crossterm`), tokio, rusqlite, rmcp, clap. New dependency: `edtui` 0.11.11 with `default-features = false, features = ["mouse-support"]`, in `tuido-cli` only.

**Spec:** `docs/superpowers/specs/2026-12-09-dependency-links-design.md`. Read the sections TUI → "Views and mouse (plan B)" and "Notes (plan B)", plus Decisions, Non-goals and Docs. Plan A (links, url, description, search) has shipped. Plan G (self-restart) has shipped too: `Event::Restarting`, the hidden `--select`/`--restarted` flags, `Restore`, `App::restart_requested`/`take_due_restart`/`select_on_load` and `reexec` are in `crates/tuido-cli/src/tui/{app.rs,mod.rs}`.

## Global Constraints

- Work on `main`, one commit per task. Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Done = `cargo build --workspace`, `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --all --check` all pass at the end of every task.
- Dependency rules: `edtui` goes in root `[workspace.dependencies]` as `edtui = { version = "0.11.11", default-features = false, features = ["mouse-support"] }` and is used with `edtui.workspace = true` in `tuido-cli` only. There is still no direct `crossterm` dependency: edtui's crossterm 0.29 is the same crate as `ratatui::crossterm`. `rusqlite` stays in the service only, `rmcp` in the MCP crate only, and protocol types live only in `tuido_core::protocol`.
- Plan F builds on this plan without changes. Use these names exactly: table `notes`; `Request::GetNotes { key: ListKey }`; `Request::SetNotes { key: ListKey, body: String }`; `Response::Notes { body: String, updated_at: Option<DateTime<Utc>>, updated_by: Option<String> }`; `Event::NotesChanged { key: ListKey }`; MCP tool `get_notes`; `Store::get_notes` / `Store::set_notes`; the Notes tab built on `edtui` with a 2 s autosave.
- Plan G is in place: `Event::Restarting`, hidden `--select`/`--restarted`, `App::restart_requested`/`take_due_restart`. Don't rename them. Its "don't restart while the user is typing" rule must also cover the Notes editor in a non-normal mode, and unsaved notes are saved (awaited) before every re-exec.
- `PROTOCOL_VERSION` becomes the next number after the current one: 3, with the doc line `3: notes`. If plan D or E bumps it first, take the next free number.
- Schema changes go in a new migration only: `crates/tuido-service/migrations/0003_notes.sql`, registered third in `MIGRATIONS`.
- Notes: one document per list (repo + branch), at most **256 KiB** (262144 bytes, else `invalid`). Activity records `notes updated` at most once per **5 minutes** per actor per list. Agents never write notes.
- Double-click = two left clicks on the same target within **400 ms**. Autosave fires **2 s** after the last keystroke that changed the text.
- `q` quits only from the main view. `Esc` pops one view and no longer quits (see Rulings).
- Tests never mutate the process environment or touch the real `~/.tuido`. Use `Paths::from_home(tempdir)`, or set env on the spawned child.

## Rulings on spec gaps (mine)

- `Esc` in the main view no longer quits. With a view stack, a repeated Esc to back out would otherwise quit the app. `q` and `Ctrl-C` quit.
- The detail view of another list's hit is a snapshot fetched once with `GetList` on that key. It is read-only and not live, because the subscription covers only this list.
- Detail layout: a fixed top part (back, title, status, url, waits on, blocks) and, below it, a scrolled part (note, then description). Link rows never scroll, so their hit areas are plain rows.
- The Notes tab is not editable until the first `GetNotes` answer arrives (it shows `loading…`). Otherwise text typed while offline would count as "local edits win" and overwrite saved notes.
- While the editor is in insert, visual or search mode, every key except `Ctrl-C` goes to edtui. In edtui's normal mode the app keeps `q`, `1`, `2` and `/`. In normal mode `Esc` goes to edtui (plan F rebinds it).
- If the save on quit fails, the TUI stays open with `notes not saved: <err> — q again quits anyway`.
- `saved HH:MM` shows only after this pane's own save succeeds.

## Review Focus

1. **Notes typed before the first load (or while offline) must not overwrite the saved notes.** Test: Task 5 `notes_not_editable_until_loaded`.
2. **Unsaved notes must survive quit and self-restart**: saved first, or quit refused once with a warning. Tests: Task 5 `quit_saves_unsaved_notes_first`, `quit_after_failed_save_needs_second_q`, `restart_deferred_while_editing_notes`.
3. **A click on a scrolled tree must hit the row under the pointer, not the row at that index from the top.** Test: Task 6 `scrolled_list_maps_rows_with_offset`.
4. **Search results arriving out of order (fast toggling) must not replace newer ones.** Test: Task 4 `stale_hits_are_ignored`.
5. **A paste that pushes notes over 256 KiB**: the service refuses, the text stays in the editor, it stays dirty, and the footer says why. Tests: Task 1 `notes_too_large_is_invalid`; Task 5 `failed_save_rearms`.

Not tested, for the reviewer:
- An old TUI (protocol 2) gets an unknown `NotesChanged` event, goes offline and reconnects after 1 s. It does not crash.
- With mouse capture on, selecting text in the terminal needs Shift held while dragging (documented in Task 6).

---

### Task 1: Notes storage, protocol and service

**Files:**
- Create: `crates/tuido-service/migrations/0003_notes.sql`
- Modify: `crates/tuido-core/src/protocol.rs`, `crates/tuido-service/src/store.rs` (`MIGRATIONS`, `Notes`, `get_notes`, `set_notes`, a `log_at` helper), `crates/tuido-service/src/server.rs` (`execute`, `concerns`)
- Modify (compile only, new match arms): `crates/tuido-mcp/src/server.rs` `render`, plus any other exhaustive `Response`/`Event` match that stops compiling
- Test: `crates/tuido-service/tests/server.rs`
- Docs: `docs/protocol.md` (requests, response, event), `docs/data-model.md` (a "Notes" section)

**Interfaces:**
- Schema:
  ```sql
  CREATE TABLE notes (
    list_id TEXT PRIMARY KEY REFERENCES lists(id) ON DELETE CASCADE,
    body TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    updated_by TEXT NOT NULL
  );
  ```
- Produces (`protocol.rs`):
  - `Request::GetNotes { key: ListKey }`
  - `Request::SetNotes { key: ListKey, body: String }`
  - `Response::Notes { body: String, #[serde(default)] updated_at: Option<DateTime<Utc>>, #[serde(default)] updated_by: Option<String> }`. Both are `None` (and `body` empty) when the list has no notes yet.
  - `Event::NotesChanged { key: ListKey }`
  - `PROTOCOL_VERSION = 3`
- Produces (`store.rs`):
  ```rust
  pub const NOTES_MAX: usize = 256 * 1024;
  #[derive(Debug, Clone, PartialEq)]
  pub struct Notes { pub body: String, pub updated_at: Option<DateTime<Utc>>, pub updated_by: Option<String> }
  impl Store {
      /// Never creates the list.
      pub fn get_notes(&self, key: &ListKey) -> Result<Notes>;
      /// Creates the list if needed (as add_todo does); upserts the row with
      /// updated_at = now. Invalid over NOTES_MAX bytes. Logs action "notes",
      /// summary "notes updated", todo_id NULL, at = now — unless this actor's
      /// latest "notes" entry on this list is less than 5 minutes before now.
      pub fn set_notes(&mut self, key: &ListKey, body: &str, actor: &str, now: DateTime<Utc>) -> Result<Notes>;
  }
  ```
  `log` keeps its signature and calls a new `log_at(conn, list_id, todo_id, actor, action, summary, at: DateTime<Utc>)`.
- Server: `GetNotes` → `(Response::Notes{..}, None)`. `SetNotes` → `set_notes(.., Utc::now())`, then `(Response::Notes{..}, Some(Event::NotesChanged { key }))`. `concerns` matches `NotesChanged { key: k }` when `k == key`.

- [ ] **Step 1: Write the failing tests**

In `protocol.rs`:
```rust
#[test] fn notes_wire()
// Request::SetNotes{key,body:"x"} → json["type"]=="SetNotes", json["body"]=="x";
// `{"type":"Notes","body":""}` parses with updated_at None, updated_by None;
// EventFrame{NotesChanged{key}} round-trips with "type":"NotesChanged".
```
In the `store.rs` tests (helper `t0()` is a fixed `DateTime<Utc>`):
```rust
#[test] fn notes_empty_before_first_write()     // get_notes(unknown) == Notes{body:"",None,None}; get_list(key).0.is_none()
#[test] fn set_notes_creates_list_and_round_trips() // set "idea" by "user" → get_notes body "idea", updated_by Some("user"), updated_at Some(t0); list now exists
#[test] fn notes_too_large_is_invalid()          // "a"*(NOTES_MAX+1) → ServiceError::Invalid; "a"*NOTES_MAX ok
#[test] fn notes_activity_throttled_per_actor()
// user@t0, user@t0+1m → 1 "notes" activity; agent@t0+1m → 2; user@t0+6m → 3; each summary == "notes updated"
#[test] fn notes_are_per_branch()                // same project, branches "a" and "b" → independent bodies
#[test] fn notes_follow_move_list()              // set on "old"; move_list(old→new); get_notes(new).body == original; get_notes(old).body == ""
```
In `tests/server.rs`:
```rust
#[tokio::test] async fn notes_over_the_socket()
// subscribe on key("a") and key("b"); SetNotes{a,"hi"} → Response::Notes{body:"hi",updated_by:Some(actor),..};
// sub a gets Event::NotesChanged{key:a}; sub b gets nothing within 300 ms; GetNotes{a} → body "hi"
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `cargo test -p tuido-core notes_wire && cargo test -p tuido-service notes`
Expected: a compile error, because the variants and store methods don't exist.

- [ ] **Step 3: Implement to the interfaces above.** Bump `PROTOCOL_VERSION`. Write the docs.

- [ ] **Step 4: Run the tests and confirm they pass**

Run the four done commands. Expected: all pass. This includes the existing `ensure_running_refuses_older_service`, which uses `PROTOCOL_VERSION`.

- [ ] **Step 5: Commit**

Commit message: `feat(service): per-branch notes with GetNotes/SetNotes and NotesChanged`

---

### Task 2: Notes for agents (`get_notes`) and the CLI (`tuido notes`)

**Files:**
- Modify: `crates/tuido-mcp/src/server.rs` (tool, args, `INSTRUCTIONS`), `crates/tuido-mcp/tests/stdio.rs` (11 tools)
- Modify: `crates/tuido-cli/src/{cli.rs,commands.rs}`, `crates/tuido-cli/tests/cli.rs`
- Docs: `docs/mcp-tools.md` (the tool; count 11), `docs/cli-and-tui.md` (commands table), `AGENTS.md` ("Using tuido while you work": call `get_notes` when you start)

**Interfaces:**
- Consumes: `Request::GetNotes`, `Request::SetNotes`, `Response::Notes` (Task 1).
- Produces (MCP):
  - `#[derive(Deserialize, JsonSchema)] struct NotesArgs { branch: Option<String> }`. `get_notes` sends `GetNotes { key: self.key_for(a.branch) }` as actor `"reader"` and returns `{"body": <string>, "updated_at": <rfc3339 or null>}`.
  - Tool description: `The user's notes for this branch: ideas and reminders left for agents. Read them when you start; turn an idea into a todo when you act on it. Agents can't edit notes.`
  - Append this to `INSTRUCTIONS`, exactly: ` Read get_notes when you start; the user leaves ideas there. Turn one into a todo when you act on it; don't expect to edit notes.`
- Produces (CLI):
  ```rust
  Command::Notes { #[command(subcommand)] action: Option<NotesCommand> }
  #[derive(Debug, Subcommand)] pub enum NotesCommand { /// Edit the notes in $EDITOR.
      Edit }
  ```
  - `tuido notes` prints the body and adds a final newline if it lacks one. Empty notes print nothing.
  - `tuido notes edit` runs `editor::edit(&body)`. If the text changed (`Some(new)`), it sends `SetNotes` as `USER` and prints `notes saved`. `None` prints nothing.

- [ ] **Step 1: Write the failing tests**
  - `stdio.rs`: the expected tool list gains `"get_notes"` in sorted position (11 names). The test is still named `lists_six_tools_without_service`; rename it to `lists_tools_without_service`.
  - `server.rs` (MCP unit test): `instructions_mention_notes`. `INSTRUCTIONS` contains `"Read get_notes when you start"`.
  - `cli.rs` unit: `parses_notes`. `tuido notes` gives `Command::Notes { action: None }`, and `tuido notes edit` gives `Some(NotesCommand::Edit)`.
  - `tests/cli.rs`: `notes_edit_then_print`. In the temp dir, write an executable editor script `#!/bin/sh\nprintf 'idea one\n' > "$1"\n`. Run `tuido notes edit` with `EDITOR=<script>` set on the child (give `Home` an env-taking run helper). Stdout contains `notes saved`, and `tuido notes` then prints exactly `idea one\n`.

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `cargo test -p tuido-mcp && cargo test -p tuido-cli notes`
Expected: FAIL. The tool list has 10 names, and `Command::Notes` doesn't exist.

- [ ] **Step 3: Implement to the interfaces above, and write the docs**

- [ ] **Step 4: Run the four done commands.** Expected: all pass.

- [ ] **Step 5: Commit**

Commit message: `feat(mcp,cli): get_notes tool and tuido notes [edit]`

---

### Task 3: View stack and the detail view (keyboard)

**Files:**
- Modify: `crates/tuido-cli/src/tui/app.rs` (stack, `Detail`, keys), `crates/tuido-cli/src/tui/ui.rs` (detail render, view footers)
- Docs: `docs/cli-and-tui.md` (detail view; key table: `v`, Esc no longer quits)

**Interfaces:**
- Consumes: `tuido_core::model::dependents`, `Todo::effective_status`, `commands::{status_glyph, status_name}`.
- Produces (`app.rs`):
  ```rust
  pub struct Detail {
      pub key: ListKey,
      pub id: String,
      /// Some: a read-only snapshot of another list's todos (Task 4). None: this list, live.
      pub other: Option<Vec<Todo>>,
      pub scroll: u16,
      /// Index into App::detail_links().
      pub link: usize,
  }
  pub enum View { Detail(Detail) /* Task 4 adds Search(SearchView) */ }
  pub enum LinkKind { WaitsOn, Blocks }
  pub struct Link { pub id: String, pub title: String, pub status: Status, pub kind: LinkKind }
  // App gains:
  pub key: ListKey,          // set in App::new
  pub todos: Vec<Todo>,      // flat copy kept by set_snapshot
  pub stack: Vec<View>,      // empty = main view
  impl App {
      pub fn open_detail(&mut self, id: String);          // pushes Detail{key: self.key, other: None, ..}
      pub fn back(&mut self);                              // pops one view; no-op on main
      pub fn shown_todo(&self) -> Option<&Todo>;          // top Detail's todo; None = deleted (or no detail)
      pub fn detail_links(&self) -> Vec<Link>;            // blocked_by (all, in order) then dependents
  }
  pub const PAGE: u16 = 10;                                // PgUp/PgDn step
  ```
- Keys. `on_key` dispatches on the top of the stack:
  - **Main view:** add `v`, which opens the detail of the selected row. `Esc` does nothing.
  - **Detail:**
    - `Esc` → `back()`. `q` does nothing.
    - `↑`/`↓`/`k`/`j` move `link`, clamped. `Enter` → `open_detail(link.id)` for this list; for `other`, push a `Detail` with the same `key` and `other`.
    - `PgDn`/`PgUp` change `scroll` by `PAGE`, saturating at 0.
    - `space`, `e`, `u`, `E` and `o` act on `shown_todo()` exactly as they do on the selected row. Extract the shared code into `fn todo_key(&mut self, t: Todo, code: KeyCode) -> Option<Action>` and use it from both places.
    - On a read-only detail those five keys set `message = "read-only: open that branch with tuido -b <branch>"`.
    - On a deleted todo, only `Esc` works.
  - Input prompts opened from the detail view (`e`, `u`) use the existing global `Mode::Input`. After Enter or Esc the detail view is still on top.
- `ui.rs`:
  - In a detail view, row 0 shows `← back` on the left and the live dot on the right.
  - The fixed top part follows: the title in bold, then `status: <status_name>`, then `url: <url>` if set. Then `waits on:` and `blocks:`, each followed by one `  <glyph> <title>` line per link, the selected link reversed.
  - Below a rule comes a wrapped `Paragraph` with `.scroll((scroll, 0))`: `note: <note>` if set, a blank line, then the description.
  - A deleted todo renders `deleted — esc to go back`.
  - Detail footer: `esc back  ↑/↓ link  ⏎ open  space status  e edit  u url  E describe  o open url`. A read-only detail shows `read-only · <display_name> @ <branch>` instead.

- [ ] **Step 1: Write the failing tests** (`app.rs` tests use the existing `sample()` fixture, where `o` waits on `r`)

```rust
#[test] fn v_opens_detail_and_esc_returns()       // v on "p" → stack.len()==1, shown_todo().id=="p"; Esc → stack empty
#[test] fn esc_does_not_quit_main_view()          // press Esc on main → None; q → Some(Quit). Update quit_keys accordingly.
#[test] fn q_does_not_quit_from_detail()          // in detail, q → None, still in detail
#[test] fn detail_links_waits_on_then_blocks()    // detail "o": [Link{id:"r",kind:WaitsOn,..}]; detail "r": [Link{id:"o",kind:Blocks,..}]
#[test] fn enter_on_link_pushes_and_esc_pops_one() // detail "o", Enter → shown "r", stack 2; Esc → shown "o"
#[test] fn detail_keys_act_on_shown_todo()        // detail "d": space → SetStatus{id:"d",status:InProgress}; o → OpenUrl{..issues/7}; E → EditDescription{id:"d",current:"Cover the CLI."}
#[test] fn detail_marks_deleted_todo()            // detail "d"; set_snapshot without "d" → shown_todo() None; space → None; Esc pops
#[test] fn pgdn_scrolls_and_pgup_saturates()      // PgDn → scroll 10; PgUp twice → 0
```
In `ui.rs`:
```rust
#[test] fn detail_view_renders_fields()  // detail "o" at 80x20: "← back", "OAuth callback", "status: blocked", "waits on:", "[ ] Rate limiting"; detail "d": "url: https://github.com/o/r/issues/7", "Cover the CLI."
#[test] fn deleted_detail_says_deleted()
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `cargo test -p tuido-cli tui::`
Expected: a compile error, because `stack`, `open_detail` and `detail_links` don't exist.

- [ ] **Step 3: Implement to the interfaces above, and update the docs**

- [ ] **Step 4: Run the four done commands.** Expected: all pass, including plan G's restart tests, unchanged.

- [ ] **Step 5: Commit**

Commit message: `feat(tui): view stack and todo detail view`

---

### Task 4: Search view (keyboard)

**Files:**
- Modify: `crates/tuido-cli/src/tui/{app.rs,mod.rs,ui.rs}`
- Docs: `docs/cli-and-tui.md` (search view, `/`, footer)

**Interfaces:**
- Consumes: `Request::Search`, `Response::SearchResults`, `SearchHit` (plan A); `Detail`, `View`, `open_detail` (Task 3).
- Produces (`app.rs`):
  ```rust
  pub struct SearchView {
      pub query: String,
      /// The query line has focus (true on open).
      pub editing: bool,
      pub all_lists: bool,      // default false: this list
      pub include_done: bool,   // default false: open only
      pub hits: Vec<SearchHit>,
      pub selected: usize,
      /// Seq of the newest search sent; older results are dropped.
      pub seq: u64,
      /// The query the shown hits answer; None before the first run.
      pub ran: Option<String>,
  }
  View::Search(SearchView)
  Action::Search { seq: u64, query: String, all_lists: bool, include_done: bool }
  Action::OpenOther { key: ListKey, id: String }
  impl App {
      pub fn open_search(&mut self);                                   // pushes a fresh SearchView
      pub fn set_hits(&mut self, seq: u64, hits: Vec<SearchHit>);     // only if the top view is Search with that seq; selected = 0
      pub fn show_other(&mut self, key: ListKey, id: String, todos: Vec<Todo>); // pushes Detail{other: Some(todos)}
  }
  ```
  `seq` comes from a counter on `App` that increases with every `Action::Search`.
- Keys:
  - **Main view:** `/` → `open_search()`.
  - **Search, query focused (`editing`):** chars (including `q`, `j`, `k`) append; `Backspace` pops. `Enter` with a non-blank trimmed query → `Action::Search`, then `editing = false`; a blank query does nothing. `↓` → `editing = false`.
  - **Search, hits focused:** `↑`/`↓` move `selected`, clamped. `Enter` opens the selected hit: if `hit.key == self.key`, `open_detail(hit.id)`, else `Action::OpenOther { key, id }`. Any printable char sets `editing = true` and appends; `Backspace` sets `editing = true` and pops.
  - **Search, either focus:** `Esc` → `back()`. `Tab` toggles `all_lists`, `Ctrl-D` toggles `include_done`. When `ran` is `Some`, a toggle also returns a new `Action::Search` for `ran`.
- `mod.rs`:
  - `perform` now returns `tuido_core::Result<Option<Msg>>`, and the spawned task sends the `Msg` it gets back.
  - `Action::Search` → `Request::Search { key, query, all_lists, include_done, limit: None }` → `Msg::SearchResults { seq, hits }` → `app.set_hits`.
  - `Action::OpenOther` → `Request::GetList { key }` → `Msg::Other { key, id, todos }` → `app.show_other`.
- `ui.rs`:
  - The main header shows `[/ search]` before the live dot.
  - Search view:
    - Row 0 shows `← back`.
    - Row 1 is the query line, `/ <query>▏` (cursor only while `editing`), then the labels `[this list]` or `[all lists]` and `[open only]` or `[with done]`.
    - Then one line per hit: glyph, title, the snippet dimmed, and, while `all_lists` is on, `  · <display_name> @ <branch>`. The selected hit is reversed when not `editing`.
    - `no matches` when `ran` is `Some` and `hits` is empty.
  - Search footer: `esc back  ⏎ search/open  ↑/↓ hits  tab this list/all  ctrl-d done`.
  - Main `KEYS` becomes `q quit  j/k move  space status  a add  b blocker  / search  v open  A child  e edit  d del  ⏎ fold`.

- [ ] **Step 1: Write the failing tests** (`app.rs`)

```rust
#[test] fn slash_opens_search_with_query_focused()   // '/' → top is Search, editing, !all_lists, !include_done
#[test] fn typing_q_in_query_is_text()               // '/', type "qj" → query "qj", no Quit
#[test] fn enter_runs_search_and_toggles_rerun()     // '/', "oauth", Enter → Search{seq:1,query:"oauth",all_lists:false,include_done:false};
                                                      // Tab → Search{seq:2,..,all_lists:true}; Ctrl-D → Search{seq:3,..,include_done:true}
#[test] fn toggle_before_first_run_sends_nothing()   // '/', Tab → None, all_lists true
#[test] fn stale_hits_are_ignored()                  // run twice (seq 1, 2); set_hits(1, [h]) → hits empty; set_hits(2, [h]) → 1 hit
#[test] fn enter_on_current_list_hit_opens_detail()  // after a run, set_hits with hit{key: key(), id:"d"} (editing is false), Enter → top is Detail "d", other None
#[test] fn other_list_hit_opens_read_only()          // hit key branch "main" → Enter returns OpenOther{key,id:"x"}; show_other(key,"x",todos) → Detail other Some;
                                                      // space → None and message starts with "read-only"
#[test] fn typing_after_hits_returns_to_query()      // after a run, type 'x' → editing, query "oauthx"
```
In `ui.rs`:
```rust
#[test] fn search_view_shows_toggles_and_hits()  // "[this list]", "[open only]"; after Tab "[all lists]"; with all lists on, a hit shows "· tuido @ main"; empty run shows "no matches"
```
Update `renders_mockup_layout` to assert `[/ search]` and `/ search  v open` in the footer.

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `cargo test -p tuido-cli tui::`
Expected: a compile error, because `SearchView` and `open_search` don't exist.

- [ ] **Step 3: Implement to the interfaces above, and update the docs**

- [ ] **Step 4: Run the four done commands.** Expected: all pass.

- [ ] **Step 5: Commit**

Commit message: `feat(tui): search view over open todos, this list or all lists`

---

### Task 5: Notes tab with edtui, autosave, and the restart and quit rules

**Files:**
- Modify: `Cargo.toml` (`[workspace.dependencies]` gains `edtui`), `crates/tuido-cli/Cargo.toml`
- Create: `crates/tuido-cli/src/tui/notes.rs` (the editor wrapper and autosave state, with unit tests)
- Modify: `crates/tuido-cli/src/tui/{app.rs,mod.rs,ui.rs}`
- Docs: `docs/cli-and-tui.md` (Notes tab, keys, autosave)

**Interfaces:**
- Consumes: `Request::GetNotes`/`SetNotes`, `Response::Notes`, `Event::NotesChanged` (Task 1); `edtui::{EditorState, EditorEventHandler, EditorView, EditorTheme, EditorMode, Lines}`. Read the body with `state.lines.to_string()` and build it with `Lines::from(&str)`.
- Produces (`notes.rs`):
  ```rust
  pub const AUTOSAVE: Duration = Duration::from_secs(2);
  pub struct Notes {
      pub editor: EditorState,
      handler: EditorEventHandler,      // EditorEventHandler::vim_mode()
      /// Text the service last confirmed (loaded or saved).
      pub saved: String,
      pub last_edit: Option<Instant>,   // armed by a text-changing key; consumed by autosave
      pub saved_at: Option<DateTime<Utc>>, // set only by this pane's own successful save
      pub loaded: bool,
  }
  impl Notes {
      pub fn new() -> Notes;
      pub fn text(&self) -> String;
      pub fn dirty(&self) -> bool;          // loaded && text() != saved
      pub fn editing(&self) -> bool;        // editor.mode != EditorMode::Normal
      /// Feed a key to edtui; arms last_edit = Some(now) only if the text changed.
      pub fn key(&mut self, key: KeyEvent, now: Instant);
      pub fn mouse(&mut self, ev: MouseEvent);  // for Task 6
  }
  ```
- Produces (`app.rs`):
  ```rust
  pub enum Tab { Todos, Notes }
  pub tab: Tab,                 // App::new: Todos
  pub notes: Notes,
  pub quit_anyway: bool,        // set after a failed save on quit
  Action::SaveNotes { body: String }
  impl App {
      pub fn on_key_at(&mut self, key: KeyEvent, now: Instant) -> Option<Action>; // on_key(k) == on_key_at(k, Instant::now())
      /// From the service. Clean (or first load): replace the editor text (keep the cursor row if it
      /// still exists, else the last row), saved = body, loaded = true, None. Dirty: keep local text,
      /// Some(SaveNotes{body: text}) — local edits win.
      pub fn set_notes(&mut self, body: String) -> Option<Action>;
      pub fn notes_saved(&mut self, body: String, at: Option<DateTime<Utc>>); // saved = body; saved_at = at
      pub fn notes_save_failed(&mut self, err: String, now: Instant);         // message = "notes not saved: {err}"; last_edit = Some(now)
      pub fn save_deadline(&self) -> Option<Instant>;   // last_edit + AUTOSAVE when dirty
      pub fn autosave_due(&mut self, now: Instant) -> Option<Action>; // at/after the deadline: last_edit = None, Some(SaveNotes{text})
      pub fn unsaved_notes(&self) -> Option<String>;   // Some(text) when dirty
  }
  ```
- Keys:
  - **Main view, Todos tab:** `2` → `tab = Notes`.
  - **Main view, Notes tab, app `Mode::Normal`:**
    - Not `loaded`: keys are ignored except `q`, `1` and `/`.
    - `notes.editing()`: every key goes to `notes.key`, so `q`, `1`, `2`, `/` and `Esc` are text or editor commands.
    - edtui normal mode: `q` → `Quit`. `1` → `tab = Todos`, plus `SaveNotes` if dirty. `/` → `open_search()`. `2` does nothing. Every other key goes to `notes.key`.
  - `Ctrl-C` → `Quit` everywhere (as today).
- Restart (extends plan G):
  - `restart_requested` also defers (returns `None`, sets `restart_pending`) while `notes.editing()`.
  - `take_due_restart` also requires `!notes.editing()`.
- `mod.rs`:
  - The loop is `tokio::select!` over `rx.recv()` and `tokio::time::sleep_until(app.save_deadline())`. With no deadline it is a pending future. When the deadline fires, the loop spawns `autosave_due(Instant::now())`'s action.
  - `send_snapshot` also sends `GetNotes` → `Msg::Notes(body)` → `app.set_notes(body)`. Any action that returns is spawned. A `NotesChanged` event refetches like any other event.
  - `Action::SaveNotes { body }` → `SetNotes`. Success → `Msg::NotesSaved { body, updated_at }` → `notes_saved`. Failure → `Msg::NotesSaveFailed(err)` → `notes_save_failed(err, Instant::now())`.
  - **Quit:** if `app.unsaved_notes()` is `Some(body)` and `!app.quit_anyway`, await `SetNotes`. On failure, set `quit_anyway = true` and message `notes not saved: <err> — q again quits anyway`, and don't quit. On success, or when nothing is unsaved, break.
  - **Before every `reexec`** (both of plan G's call sites): await `SetNotes` for `unsaved_notes()`, ignoring failure. The re-exec'd process reloads from the service.
  - `ui::render` now takes `&mut App`, because `EditorView::new` needs `&mut EditorState`. Update the call site and the ui tests.
- `ui.rs`:
  - The main header shows tabs after the title. The active tab is bracketed: `[Todos] Notes` or `Todos [Notes]`.
  - The Notes label is `Notes •` when dirty, `Notes · saved HH:MM` (local time) when clean with `saved_at` set, and `Notes` otherwise.
  - Notes body: `EditorView::new(&mut app.notes.editor).theme(EditorTheme::default().hide_status_line()).wrap(true)`, or `loading…` until `loaded`. The activity pane shows only on the Todos tab.
  - Notes footer: `NORMAL  i insert  1 todos  / search  q quit`, or `<MODE>  esc normal` while editing, using `EditorMode::name()` upper-cased. Plan G's `RESTART_PENDING` notice goes in front, as it does for prompts.

- [ ] **Step 1: Write the failing tests** (`app.rs`, using `on_key_at` with explicit `Instant`s; `t0 = Instant::now()`)

```rust
#[test] fn two_switches_to_notes_and_one_back()          // '2' → tab Notes; set_notes("") ; '1' → tab Todos
#[test] fn notes_not_editable_until_loaded()             // '2', 'i', 'x' → text "" ; set_notes("old") → text "old", !dirty
#[test] fn insert_mode_keeps_app_keys_for_editor()       // loaded "", '2','i', type "q1/2" → text "q1/2", tab Notes, top is main, no Quit
#[test] fn normal_mode_q_quits()                          // loaded, '2', q → Some(Quit)
#[test] fn autosave_two_seconds_after_last_change()      // 'i','a'@t0 → deadline t0+2s; 'b'@t0+1s → deadline t0+3s;
                                                          // autosave_due(t0+2.5s) None; autosave_due(t0+3s) == Some(SaveNotes{body:"ab"}); then save_deadline() None
#[test] fn cursor_motion_does_not_arm_autosave()         // set_notes("a\nb"); '2','j' → save_deadline() None, !dirty
#[test] fn switching_tab_saves_unsaved()                  // type in insert, Esc, '1' → Some(SaveNotes{body})
#[test] fn remote_change_replaces_clean_notes()          // set_notes("x") then set_notes("y") → text "y", None
#[test] fn remote_change_keeps_dirty_and_saves()          // set_notes("x"); edit to "xz"; set_notes("y") → Some(SaveNotes{body:"xz"}), text "xz"
#[test] fn saved_clears_dirty_only_if_text_matches()     // edit "a"; notes_saved("a",Some(t)) → !dirty, saved_at Some; edit "ab" then notes_saved("a",..) → dirty
#[test] fn failed_save_rearms()                           // edit; autosave_due → Some; notes_save_failed("too large",t1) → dirty, message contains "notes not saved", save_deadline()==Some(t1+2s)
#[test] fn restart_deferred_while_editing_notes()        // '2','i','x' → restart_requested()==None, restart_pending; Esc → take_due_restart() true; unsaved_notes()==Some("x")
```
Also in `mod.rs` tests, extract the quit decision as `fn quit_now(app: &mut App, save: Result<(), String>) -> bool` and test it with `quit_saves_unsaved_notes_first` (with unsaved notes, `Ok` → true) and `quit_after_failed_save_needs_second_q` (`Err` → false, `quit_anyway` and the message set; the next call → true without saving). `quit_now` takes the result of the awaited save; the loop skips the save when `unsaved_notes()` is `None` or `quit_anyway` is set.

In `ui.rs`:
```rust
#[test] fn notes_tab_shows_dirty_marker_and_saved_time() // header "[Todos] Notes"; on Notes dirty "[Notes •]"; after notes_saved(.., Some(t)) "Notes · saved HH:MM"
#[test] fn notes_editor_renders_text_and_mode()          // set_notes("first idea"); '2' → "first idea" in body, footer starts "NORMAL"
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `cargo test -p tuido-cli tui::`
Expected: a compile error, because `Notes`, `Tab` and `on_key_at` don't exist.

- [ ] **Step 3: Add the dependency and implement to the interfaces above, then update the docs**

Check: `cargo tree -p tuido-cli -i crossterm` shows exactly one `crossterm v0.29`, and `cargo tree -p tuido-cli -i ratatui-core` shows one version. If either shows two, stop and report it.

- [ ] **Step 4: Run the four done commands.** Expected: all pass.

- [ ] **Step 5: Commit**

Commit message: `feat(tui): Notes tab with vim-style editing and 2 s autosave`

---

### Task 6: Mouse: capture, hit areas, clicks, double-click, wheel

**Files:**
- Modify: `crates/tuido-cli/src/tui/{app.rs,mod.rs,ui.rs,notes.rs}`
- Docs: `docs/cli-and-tui.md`: a new mockup with tabs and `[/ search]`; a "Mouse" section that includes "hold Shift while dragging to select terminal text"; the full key table for the main, detail, search and notes views

**Interfaces:**
- Consumes: everything from Tasks 3–5.
- Produces (`app.rs`):
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub enum Target { Tab(Tab), SearchButton, Back, Row(usize), Fold(usize), DetailUrl, Link(usize),
                    Hit(usize), ScopeToggle, DoneToggle, Query, Editor }
  #[derive(Debug, Default)]
  pub struct HitMap { areas: Vec<(Rect, Target)> }
  impl HitMap {
      pub fn clear(&mut self);
      pub fn push(&mut self, area: Rect, t: Target);
      pub fn at(&self, col: u16, row: u16) -> Option<&Target>;  // the last pushed area containing the point
  }
  pub const DOUBLE_CLICK: Duration = Duration::from_millis(400);
  pub hits: HitMap,                          // cleared and refilled by ui::render every frame
  last_click: Option<(Target, Instant)>,
  impl App { pub fn on_mouse(&mut self, ev: MouseEvent, now: Instant) -> Option<Action>; }
  ```
- `on_mouse` rules:
  - Ignore all mouse input while `mode` is not `Mode::Normal`.
  - A left `Down` on:
    - `Tab(t)`: as pressing `1`/`2`.
    - `SearchButton`: `open_search()`.
    - `Back`: `back()`.
    - `Row(i)`: `selected = i`. A second click on `Row(i)` within `DOUBLE_CLICK` opens the detail and resets `last_click`.
    - `Fold(i)`: select and toggle the fold. It never counts toward a double-click.
    - `DetailUrl`: `OpenUrl`.
    - `Link(i)`: open that link's detail.
    - `Hit(i)`: select it, with `editing = false`. A double-click opens it as `Enter` does.
    - `ScopeToggle` / `DoneToggle`: as `Tab` / `Ctrl-D`.
    - `Query`: `editing = true`.
    - `Editor`: `notes.mouse(ev)`, only when `loaded`.
  - `ScrollDown`/`ScrollUp`:
    - Todos tab: selection ±1, clamped.
    - Detail: `scroll` ±1.
    - Search: hit selection ±1.
    - Over `Editor`: forwarded to `notes.mouse`.
  - Any other event (`Drag`, `Up`) over `Editor` is forwarded too, so edtui can select text.
- `ui.rs` records hits while drawing:
  - The tab labels and `[/ search]` in the main header, and `← back` in stacked views.
  - **Tree rows:** after `render_stateful_widget`, read `state.offset()`. Screen row `body.y + k` is visible index `offset + k`. Push `Row(idx)` for the full row width, then `Fold(idx)` for the 2 cells of `▾`/`▸` at `body.x + 2*depth`.
  - Detail `url:` line → `DetailUrl`; each link line → `Link(i)`. Hit lines → `Hit(i)`. The query line → `Query`. The two labels → `ScopeToggle`/`DoneToggle`. The editor area → `Editor`.
- `mod.rs`:
  - `fn enter_terminal() -> DefaultTerminal` is `ratatui::init()` plus `execute!(stdout(), EnableMouseCapture)`. `fn leave_terminal()` is `DisableMouseCapture` plus `ratatui::restore()`. Use both everywhere `ratatui::init`/`restore` is called today: start, end, around `$EDITOR`, and in `reexec` and its failure path.
  - `spawn_input` also forwards `TermEvent::Mouse(m)` as `Msg::Mouse(m)`. The loop calls `app.on_mouse(m, Instant::now())` and routes the returned action through the same handling as key actions, including plan G's `take_due_restart` check.

- [ ] **Step 1: Write the failing tests**

`app.rs`: tests fill `app.hits` by hand with `HitMap::push`. `click(app, col, row, t)` builds `MouseEvent { kind: Down(Left), column, row, modifiers: NONE }`.
```rust
#[test] fn click_selects_row()
#[test] fn double_click_within_400ms_opens_detail()     // clicks @t0 and t0+300ms on Row(4) → detail "o"; @t0 and t0+500ms → no detail
#[test] fn click_fold_arrow_folds_and_never_double_clicks() // two Fold(0) clicks 100ms apart → folded then unfolded, stack empty
#[test] fn wheel_moves_selection_and_scrolls_detail()
#[test] fn back_button_pops()
#[test] fn search_button_and_toggle_labels()            // SearchButton → Search; ScopeToggle → all_lists true
#[test] fn click_link_opens_its_detail()                // detail "o", Link(0) → shown "r"
#[test] fn mouse_ignored_while_prompt_open()            // 'a' then click Row(3) → selected unchanged, still Mode::Input
```
`ui.rs` (render to `TestBackend`, then query `app.hits.at`):
```rust
#[test] fn render_records_header_row_and_fold_hits()   // 80x14: the cell of "[/ search]" → SearchButton; "Notes" → Tab(Notes);
                                                        // first body row col 0 → Fold(0); same row col 20 → Row(0)
#[test] fn scrolled_list_maps_rows_with_offset()        // height leaving 3 body rows; select last row ("d", index 5) and render;
                                                        // top body row → Row(offset) with offset > 0, and on_mouse there selects that todo, not index 0
#[test] fn detail_records_url_and_link_hits()
```

- [ ] **Step 2: Run the tests and confirm they fail**

Run: `cargo test -p tuido-cli tui::`
Expected: a compile error, because `HitMap`, `Target` and `on_mouse` don't exist.

- [ ] **Step 3: Implement to the interfaces above, and write the docs**

- [ ] **Step 4: Run the four done commands.** Expected: all pass.

- [ ] **Step 5: Manual check with hc** (temp `TUIDO_HOME`, never `~/.tuido`)

1. Run `cargo build --release`. Start the TUI with `hc run --bg --name b-tui --cwd <repo> -- env TUIDO_HOME=<tmp> target/release/tuido`.
2. Add a todo with `a`, open it with `v` (`hc read b-tui` shows `← back`), then Esc.
3. Press `/`, type a word from the title, then Enter. The hit is listed. Enter opens its detail.
4. Press `2`, then `i`, type `idea one`, then Esc. Within 3 s `hc read` shows `Notes · saved`. `TUIDO_HOME=<tmp> target/release/tuido notes` prints `idea one`.
5. In normal mode press `q`. The TUI exits.
6. Clean up: `hc rm b-tui`, then kill the pid in `<tmp>/serve.lock`.

- [ ] **Step 6: Commit**

Commit message: `feat(tui): mouse support with click, double-click, wheel and back button`
