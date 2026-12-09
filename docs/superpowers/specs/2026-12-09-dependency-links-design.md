# tuido — dependency links, descriptions, search, and a mouse-driven TUI with notes

Status: approved by the user (2026-12-09), with OpenTelemetry added as plan C.

## Intent and why

A list is a nested tree, but real work isn't a single ordered line. Several
groups of tasks can run in parallel, each with its own dependencies before and
after it. Today "blocked" is a status someone sets by hand with a note, and
nothing records what a task is waiting on, so neither the user watching the
pane nor the next agent can see what is ready to start.

This change adds **"blocked by" links** between todos, separate from nesting,
and makes them the only source of "blocked". The user's rule: an agent that
gets stuck does not mark the task blocked. It creates a separate task that
says what would unblock it and links the stuck task to it. Finishing that task
unblocks the original.

It also adds an optional **tracker URL** to each todo, so a todo that matches
a GitHub issue (or a ticket elsewhere) can point at it.

Two more additions from the user:

- A **description** on each todo: longer detail than the one-line note, that
  the user can read in the TUI and an agent can fetch when it needs it.
- **Full-text search** in the database over every text field of a todo, so
  the user and agents can find work by what it says, not only by browsing
  the tree.

And three for the TUI:

- **Mouse support**: click to select, double-click a todo to open a full
  detail view, with a back button (and Esc) to return.
- A **search view** you can click or reach by keyboard, that searches the
  open (pending, in progress, blocked) todos by default.
- A **Notes tab**: a scratchpad with vim-style editing that saves itself 2
  seconds after the user stops typing, so an idea for later reaches the next
  agent on the branch.

## Goals

- A todo can wait on any number of other todos **in the same list**, and be
  waited on by any number.
- A todo is blocked exactly while it is not done and at least one todo it
  waits on is not done. Nobody sets blocked by hand.
- A blocked todo cannot be started or finished until it is unblocked.
- Agents can create an unblocking task and link it in one call.
- The TUI, CLI and MCP all show what a blocked todo is waiting on.
- An optional http(s) URL on each todo, shown in the TUI and CLI and
  returned to agents.
- An optional description on each todo, viewable in the TUI and CLI and
  fetchable by agents without bloating `list_todos`.
- Full-text search over title, note, description and URL, in the current
  list or across all lists, from the TUI, CLI and MCP.
- The TUI works with the mouse as well as the keyboard.
- One notes document per list (repo + branch), edited in the TUI, readable
  by agents.

## Non-goals

- Links between lists (other branches or worktrees). The user chose
  same-list only.
- Linking two existing todos, or removing a link, from inside the TUI. That
  needs a picker; agents and the CLI cover it for now (roadmap item).
- Critical-path views, "what's ready next" ordering, or any graph library.
- Fetching anything from the tracker (issue titles, state). The URL is a
  plain reference.
- Editing the description inside the TUI's own input line. The TUI hands it
  to `$EDITOR` instead.
- Searching the activity log, or by status or actor. Search covers todo text
  only; notes are not searched.
- Agents writing notes. Notes are the user's; agents read them and turn
  ideas into todos.
- A full vim: no `:` commands, macros, registers beyond what the editor
  crate gives, or config.

## Anti-goals

- Two meanings of "blocked". A manual blocked state that disagrees with the
  links would bring back the problem this solves.
- A link that can point at a todo in another list, or at a deleted todo.
- A dependency loop (A waits on B, B waits on A) that leaves both
  permanently blocked.

## Approaches

1. **Links table (chosen by the user).** A `todo_links` table, one row per
   "X waits on Y", with foreign keys that cascade on delete. The service
   works out blocked state when it reads a list. One new migration; no change
   to existing todo rows beyond the URL column.
2. **A "blocked by" field on each todo.** No new table, but deleting a todo
   leaves stale ids unless every delete path cleans up, finding what a todo
   blocks means scanning the list, and the database can't enforce that ids
   are real.
3. **A graph crate (petgraph).** Adds a dependency for a loop check and an
   ordering that a few lines cover at tens of todos per list, and the links
   still need a table. Dropped.

## Decisions made with the user

- Links determine the status; there is no manual blocked status.
- To block a task, create a separate task describing what would unblock it.
- Links stay within one list.
- Store links in their own table (approach 1).
- Add an optional tracker URL field.
- Add a description field that the user and agents can view.
- Add full-text search in the database over all task fields.
- Mouse: double-click opens a todo's detail; back button and Esc return.
- A clickable / keyboard search over open todos.
- A Notes tab, vim-like, autosaving after 2 seconds idle, shared with agents.
- Notes are **per branch** (same key as the todo list), not per repo.
- Delivery as plan A (data) then plan B (TUI); approved.
- An optional OpenTelemetry endpoint in config, receiving metrics, logs and
  spans from every tuido process (plan C).

## Design

### Status

- The **stored** status is one of `pending`, `in_progress`, `done`.
- The **effective** status is `blocked` when the stored status is not `done`
  and `waiting_on` (below) is non-empty; otherwise it is the stored status.
- `Status` keeps its `Blocked` variant, now meaning only the effective state.
  Requests that try to set it are refused with `invalid` and a message saying
  to add a blocker instead.
- Setting the stored status to `in_progress` or `done` on a todo whose
  `waiting_on` is non-empty is refused with `invalid`; the message names the
  blocking todos by title. Setting it to `pending` is always allowed.
- A todo that is already `in_progress` and then gains an open blocker keeps
  its stored status; it shows as blocked, and returns to in progress when
  unblocked.
- Reopening a blocker (done → pending or in progress) blocks its dependents
  again.

### Data model (migration `0002_links_url_description_search.sql`)

- `ALTER TABLE todos ADD COLUMN url TEXT;`
- `ALTER TABLE todos ADD COLUMN description TEXT;`
- `UPDATE todos SET status = 'pending' WHERE status = 'blocked';` Notes stay as
  they are. (SQLite can't change the existing CHECK constraint in place; the
  service refuses `blocked` instead.)
- `todo_links(blocked_id TEXT NOT NULL REFERENCES todos(id) ON DELETE
  CASCADE, blocker_id TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
  created_at TEXT NOT NULL, created_by TEXT NOT NULL, PRIMARY KEY
  (blocked_id, blocker_id))`, plus an index on `blocker_id`.
- `Todo` gains:
  - `url: Option<String>`
  - `description: Option<String>`
  - `blocked_by: Vec<String>`: ids of every todo it waits on, done or not, in
    the order the links were added. Lets agents and the CLI remove links.
  - `waiting_on: Vec<String>`: the subset of `blocked_by` not yet done.
  - `effective_status()` on `Todo` in `tuido-core`, from the rules above.
- Both id lists are filled by the service on every read, including the todo
  carried in `TodoChanged`. Both default to empty when absent from JSON, and
  `url` and `description` to `None`.

### Link rules (enforced by the service)

- Both todos must exist and be in the request's list; otherwise `not_found`.
- A todo cannot wait on itself or on anything that would close a loop
  (checked by walking existing links from the blocker); each is refused with
  `invalid`. Links ignore the tree: a todo may wait on its parent or child.
  (My call: this keeps `MoveTodo` unchanged, since no move can break a link
  rule.)
- Adding a link that already exists succeeds and changes nothing.
- Adding a blocker to a todo that is already `done` is refused with
  `invalid` ("reopen it first").
- Deleting a todo removes its links (cascade). If it was a blocker, its
  dependents may become unblocked; that is intended.
- Each add or remove writes an activity entry (`linked` / `unlinked`) on the
  blocked todo, e.g. "OAuth callback now waits on Get OAuth client secret".

### URL rules

- Optional. When given, it must start with `http://` or `https://` and contain
  no whitespace, and at most 2048 characters; otherwise `invalid`.
- On update, an empty string clears it (as it does for `note`).

### Description rules

- Optional plain text (Markdown is fine, shown as-is), at most 64 KiB;
  longer is `invalid`.
- The note stays the short one-line "where this is at"; the description is
  the long "what this is and how". (My call, so the two don't overlap.)
- On update, an empty string clears it.
- Activity records "description updated", not the text.

### Full-text search

- An FTS5 table (the bundled SQLite already has FTS5) indexing `title`,
  `note`, `description` and `url`, kept in step with `todos` by
  insert/update/delete triggers; the migration fills it from existing rows.
  Tokenizer `unicode61 remove_diacritics 2`. "All task fields" means these
  four text fields (my call: ids, timestamps, status and actor names aren't
  worth searching by text).
- Query handling: the input is split on whitespace and each word is matched
  as a prefix, all words required (`"oauth"* AND "secr"*`). FTS5 operators
  typed by the user are treated as plain words, so no input is a syntax
  error. An empty query is `invalid`.
- Ranking by `bm25` with title weighted highest (title 10, note 2,
  description 1, URL 1).
- Scope: the request's list by default; `all_lists: true` searches every
  list on the machine.
- Status: done todos are left out unless `include_done: true`.
- Each hit carries the list key, todo id, title, effective status, and a
  short snippet with the matched words marked (FTS5 `snippet()`, about 12
  words, from whichever field matched).
- Limit: default 20, at most 100.

### Protocol (`tuido-core::protocol`)

- `AddTodo` gains `url: Option<String>` and `blocks: Option<String>`. With
  `blocks`, the new todo is created and the named todo is linked to wait on
  it, in one transaction. `blocks` follows the link rules; if the link is
  refused, the todo is not created.
- `AddTodo` and `UpdateTodo` gain `description: Option<String>`.
- `UpdateTodo` gains `url: Option<String>`.
- `GetList` todos include `description` (lists are small; the TUI needs it
  for the detail pane). The MCP trims it, below.
- New `Search { key, query, all_lists: bool, include_done: bool, limit:
  Option<u32> }` (both bools default false), answered
  with `Response::SearchResults { hits: Vec<SearchHit> }`, where `SearchHit {
  key, id, title, status, snippet }`.
- New `AddLink { key, id, blocker_id }` and `RemoveLink { key, id,
  blocker_id }`, both answered with `Response::Todo` carrying the updated
  blocked todo. Removing a link that doesn't exist is `not_found`.
- Events: link changes emit `TodoChanged` for the blocked todo. When a todo's
  status changes, its dependents' effective status may change too; clients
  already refetch the whole list on any event, so no new event type is
  needed.
- All new fields use `#[serde(default)]` so older clients and newer servers
  still parse each other's messages within this workspace.

### MCP (`tuido-mcp`)

- `add_todo` gains `url` and `blocks` (the id of the todo the new one
  unblocks).
- `update_todo` gains `url`; its `status` no longer accepts `blocked`.
- `add_todo` and `update_todo` gain `description`.
- New tool `get_todo(id)`: the full todo, including description, note, URL,
  and the titles (not just ids) of what it waits on and what waits on it.
- New tool `search_todos(query, all_lists?, include_done?, limit?)`: the
  hits above. Hits
  from other lists show their list's display name and branch.
- New tools `add_blocker(id, blocker_id)` and `remove_blocker(id,
  blocker_id)`.
- `list_todos` compact output: `status` is the effective status, plus
  `waiting_on` (ids) when non-empty, `blocked_by` (ids) when non-empty,
  `url` when set, and `has_description: true` instead of the text.
- Write tools (`add_todo`, `update_todo`, `move_todo`, `add_blocker`,
  `remove_blocker`) return the same compact form as `list_todos`, not the
  full todo with timestamps and list id. (Found while using tuido on itself:
  the full form wastes agent tokens.)
- Instructions text: replace "mark it blocked with a note" with: "When you
  can't proceed, add a todo describing what would unblock it with
  `blocks` set to the stuck todo's id. Blocked status comes only from these
  links. Don't start a todo whose status is blocked."
- Instructions also say: put the detail of a todo in `description`, keep
  `note` to one line, and use `search_todos` before adding a todo that may
  already exist.
- Tool count goes from 6 to 10; the stdio test's expected list changes with
  it.

### CLI (`tuido`)

- `tuido add <title> [--parent ID] [--blocks ID] [--url URL]
  [--description TEXT]`.
- `tuido show <id>`: every field, the description in full, and the titles of
  what it waits on and what waits on it.
- `tuido describe <id> [TEXT]`: set the description; with no TEXT, read it
  from stdin when stdin isn't a terminal, otherwise open `$EDITOR` (falling
  back to `vi`) on the current text. An empty result clears it.
- `tuido search <words…> [--all] [--done]`: one hit per line with glyph,
  title, short id, snippet, and the list's name when `--all`.
- `tuido block <id> <blocker-id>` and `tuido unblock <id> <blocker-id>`
  (both ids resolved like today's short ids).
- `tuido ls` shows the effective status glyph (`[!]` for blocked), a
  `waiting on: <title>, <title>` suffix on blocked todos, and the URL at the
  end of the line when set.

### TUI

- `[!]` and red now mean effectively blocked. A blocked row shows
  `⧗ waiting on: <title>[, …]` after its title, dimmed, truncated to fit.
- A todo with a URL shows a `↗` marker after its title; one with a
  description shows `≡`.
- `E` edits the description in `$EDITOR` (falling back to `vi`): the TUI
  suspends, the editor opens on a temp file holding the current text, and on
  exit the TUI resumes and saves the result if it changed.
- `b` changes from "toggle blocked" to **add a blocker**: a prompt for the
  title of a new todo that the selected todo will wait on. The new todo goes
  at the end of the selected todo's siblings (same parent).
- `u` edits the selected todo's URL (prompt prefilled with the current
  value; empty clears).
- `o` opens the URL with `xdg-open` (Linux) or `open` (macOS), detached, its
  output discarded. Without a URL it shows a footer message.
- `space` on a blocked todo: the service refuses it and the footer shows its
  message (the existing error path).
- Footer hints: add `b blocker` after `a add`, and `/ search`, `v open`
  after that. `u`, `o` and `E` appear only in the key table in
  `docs/cli-and-tui.md`, not in the footer (my call: no help screen in this
  change).

#### Views and mouse (plan B)

```
 tuido · hatos/tuido @ main   [Todos] Notes        [/ search]   ● live
 ▾ [~] Auth flow
     [!] OAuth callback  ≡ ↗  ⧗ waiting on: Get OAuth client secret
     [ ] Get OAuth client secret
 ── activity ──
 q quit  a add  b blocker  / search  v open  space status …
```

- The TUI has a stack of views: the **main view** (tabs Todos and Notes),
  and on top of it the **detail view** or the **search view**. Esc or the
  `← back` button pops back one level. `q` quits only from the main view.
- Mouse capture is on (crossterm). Selecting terminal text then needs Shift
  held while dragging in most terminals; say so in `docs/cli-and-tui.md`.
- Every clickable thing is a hit area recorded during render (tabs,
  `[/ search]`, `← back`, rows, fold arrows), so click handling never
  recomputes layout.
- **Tree:** click selects a row; click on `▾`/`▸` folds; a double-click (two
  left clicks on the same row within 400 ms) opens the detail view; the wheel
  moves the selection.
- **Detail view** (full screen, `v` or double-click): `← back`, title,
  effective status, URL (click opens it, as `o`), waits on and blocks (each
  a title you can click or select with arrows + Enter to open that todo's
  detail), note, then the description, wrapped. Wheel and `PgUp`/`PgDn`
  scroll. `E`, `u`, `e` and `space` work here on the shown todo. It stays
  live: if the todo changes it re-renders; if it's deleted the view shows
  "deleted" and Esc goes back.
- **Search view** (`/` or click `[/ search]`): a query line at the top,
  focused when opened; Enter runs the search. Below it, the hits (glyph,
  title, snippet, and the list's name and branch when searching all lists),
  navigated with arrows or the mouse; Enter or double-click opens a hit's
  detail view. `Tab` toggles this list / all lists; `ctrl-d` toggles
  including done. Both toggles are also clickable labels next to the query
  (`[this list]`, `[open only]`). Default: this list, open only. Typing
  again goes back to the query line. A hit from another list opens its
  detail read-only (my call: edits to other branches' lists stay explicit,
  via `-b`).
- **Notes tab** (`2`, `1` back to Todos, or click the tab): see Notes.

#### Notes (plan B)

- Storage: `notes(list_id TEXT PRIMARY KEY REFERENCES lists(id) ON DELETE
  CASCADE, body TEXT NOT NULL, updated_at TEXT NOT NULL, updated_by TEXT NOT
  NULL)` in migration `0003_notes.sql`. One document per list, so notes are
  per branch and move with `move-list`. At most 256 KiB.
- Protocol: `GetNotes { key }` and `SetNotes { key, body }`, both answered
  with `Response::Notes { body, updated_at, updated_by }` (empty body and no
  timestamp when none exist yet). `SetNotes` emits `Event::NotesChanged {
  key }`. Writing notes creates the list if needed, as adding a todo does.
  Activity records "notes updated" at most once per 5 minutes per actor, so
  autosave doesn't flood it.
- Editor: the `edtui` crate (vim-style modes, motions, `dd`, `yy`/`p`,
  undo), with default features off and `mouse-support` on. It's the only
  maintained vim-style editor on ratatui 0.30; `tui-textarea` is still on
  0.29. `edtui` stays in `tuido-cli` only.
- Autosave: 2 seconds after the last keystroke that changed the text, send
  `SetNotes`. Also save on switching tabs and on quit. The tab shows
  `Notes •` while unsaved and `saved 22:14` after.
- While the Notes tab is in insert mode, the app's own keys (`q`, `1`/`2`,
  `/`) go to the editor; Esc returns to normal mode, and in normal mode they
  work as usual (`q` saves then quits).
- A `NotesChanged` from another client replaces the text if there are no
  unsaved local edits; otherwise local edits win and are saved over it (my
  call: only TUIs write notes, so this only happens with two panes on the
  same branch).
- MCP: `get_notes()` returns the body with its `updated_at`. Instructions:
  "Read get_notes when you start; the user leaves ideas there. Turn one into
  a todo when you act on it; don't expect to edit notes." Tool count becomes
  11.
- CLI: `tuido notes` prints them; `tuido notes edit` opens `$EDITOR`.

### Delivery

Two implementation plans from this one design (my proposal):

- **Plan A, data:** links and blocked status, URL, description, full-text
  search; service, protocol, MCP tools and CLI; the TUI only as far as it
  must change for these (status glyphs, waiting-on suffix, `≡`/`↗` markers,
  `b`, `u`, `o`, `E`).
- **Plan B, TUI:** view stack, mouse, detail view, search view, Notes tab
  with `edtui`, notes storage/protocol/MCP/CLI.

B builds on A's protocol, so A goes first.

- **Plan C, OpenTelemetry:** independent of A and B; runs after them.

### OpenTelemetry (plan C)

- Config, all optional; with no `endpoint`, nothing is exported and nothing
  connects anywhere:
  ```toml
  [otel]
  # endpoint = "http://localhost:4318"
  # protocol = "http/protobuf"   # or "grpc" (then usually :4317)
  # headers = { "x-api-key" = "…" }
  # sample_ratio = 1.0
  ```
  Only the config turns it on (my call: the standard `OTEL_EXPORTER_OTLP_*`
  env vars are not read, so a global setting in the user's shell doesn't
  silently start exporting). `DEFAULT_CONFIG` gains the commented section.
- All three binaries export, each with `service.name` `tuido-service`,
  `tuido-mcp` or `tuido` (the CLI/TUI), plus `service.version`. Built in
  `tuido-core` as one `telemetry::init(&Config, service_name) -> Guard` so
  each binary calls one function; the guard flushes and shuts down the
  exporters on drop.
- **Logs:** the existing `tracing` events go to OTLP as well as where they go
  today (stderr / the service log). The TUI writes no logs to the terminal;
  with OTel on, its events go only to OTLP.
- **Spans:** one per request in the service (`request.type`, `actor`,
  `list.project`, `list.branch`, outcome / error code), one per MCP tool
  call, one per CLI command or TUI action. Trace context crosses the socket:
  `Envelope` gains an optional `traceparent` (W3C), so an MCP tool call and
  the service request it causes are one trace.
- **Metrics:**
  - `tuido.requests` (counter) and `tuido.request.duration` (histogram, ms),
    by `request.type` and outcome, in the service.
  - `tuido.todos.changed` (counter) by action (added, status, moved,
    deleted, linked) and new status.
  - `tuido.connections` and `tuido.subscribers` (up/down counters) in the
    service.
  - `tuido.mcp.tool_calls` (counter) by tool and outcome.
- **Privacy:** todo text never leaves the machine through telemetry. Titles,
  notes, descriptions, URLs, search queries and notes bodies are not span
  attributes or log fields. Ids, request types, actors, list keys (repo path
  and branch), counts and durations are. Existing log lines that include
  titles are changed to use ids.
- **Failure:** an unreachable endpoint never blocks or fails tuido. Exports
  are batched in the background; errors are logged once at `warn` locally.
- Crates (in `[workspace.dependencies]`): `opentelemetry`,
  `opentelemetry_sdk`, `opentelemetry-otlp` (features for http/protobuf and
  grpc), `tracing-opentelemetry`, `opentelemetry-appender-tracing`, at
  versions that agree with each other at planning time.
- Docs: `docs/config.md` (the section above), `docs/architecture.md`
  (telemetry), and a short "seeing it locally" note (any OTLP collector on
  :4318).

### Docs

Update `docs/data-model.md`, `docs/protocol.md`, `docs/mcp-tools.md`,
`docs/cli-and-tui.md` and `AGENTS.md` ("Using tuido while you work") to the
rules above. Add "TUI: link picker (link and unlink existing todos)" and "TUI:
help screen listing every key" to the wiki roadmap
(https://github.com/OpenHATOS/tuido/wiki/Roadmap): clone the wiki repo to a
scratch dir, edit `Roadmap.md`, push. The user put the roadmap there, so this
push is part of the change.

## Left to the builder

- How the loop check is written (a DFS over the list's links is enough).
- Whether `blocked_by`/`waiting_on` are filled with one query per list or per
  todo; lists are small.
- Exact layout of the detail and search views, within the above.
- How the view stack is modeled in `App`.
- Exact wording of error and activity messages, within the rules above.
- Test layout, following the existing per-crate pattern.
