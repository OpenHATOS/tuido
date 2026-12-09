# tuido — workspace scaffold design

Date: 2026-12-09
Status: approved 2026-12-09. Scope later raised by the user to a working MVP: the "stubs" below were implemented for real; see docs/ for current behaviour.

## Intent and why

tuido is a small todo tracker that coding agents write to and a human watches.
The user keeps the TUI open in an hc pane; agents (Claude Code sessions, etc.)
create, update, and complete todos through MCP while they work.

Two reasons it exists:

1. **Follow along.** The user can see progress live without reading agent
   transcripts.
2. **Handoff.** When a session ends or another agent takes over the same
   branch/worktree, the list (and a log of who changed what) is already there.
   Continuity does not depend on someone writing a summary.

This document covers the **first deliverable: a skeleton workspace with
documentation**, not a working app. The goal is a clean baseline that
development work (by the user and by agents) can start from immediately.

## Goals (this deliverable)

- A Cargo workspace with four crates (shared lib, service, MCP, TUI/CLI) wired
  together with their dependencies, that builds, passes `cargo clippy` and
  `cargo test` cleanly.
- The data model, protocol types, and SQLite schema defined in code, so the
  shape of the system is concrete rather than only described.
- Home-directory bootstrap actually implemented (see below), because it is
  small, fully specified, and everything else depends on it.
- Everything else present as typed stubs with the intended signatures, so
  later work is filling in bodies, not inventing structure.
- Documentation: `README.md`, `AGENTS.md`, and `docs/*.md` covering
  architecture, data model, protocol, MCP tools, CLI/TUI, config, and a
  roadmap of what to build next.

## Non-goals (this deliverable)

- Working CRUD, a working daemon, a working MCP server, or a working TUI.
- Cross-machine sync, or storing lists inside repos.
- Windows support (Unix domain sockets are assumed; Linux and macOS only).
- Packaging, releases, CI pipelines (a CI workflow may be added later).

## Anti-goals (would be a failure even if it compiles)

- Agents having to know or pass a list ID to find "their" list.
- The TUI needing manual refresh to see agent changes (the design must keep
  push updates possible).
- More than one process writing the SQLite database.
- The user having to start or manage the service by hand.
- Stubs that panic (`todo!()`/`unimplemented!()`) on paths that the skeleton's
  own binary exercises; stubs return a typed "not implemented" error instead.

## Decisions made with the user

### List scoping: git context (user chose option 1)

- A list is keyed by **(project, branch)**.
- **Project identity** = the canonicalized absolute path of the repo's
  *common* git directory (`git rev-parse --git-common-dir`). The main checkout
  and all its worktrees therefore share one project. Two worktrees on the same
  branch share a list; different branches get different lists.
- **Branch** = `git rev-parse --abbrev-ref HEAD`. Detached HEAD uses the key
  `detached@<short-sha>`.
- **Outside a git repo**: fallback key is `path:<canonicalized cwd>` with no
  branch.
- Agents never pass a list ID. The MCP server resolves context from its own
  working directory at startup; tools accept an optional `branch` override.
- **Sessions are attribution, not scope.** Every mutation records an actor
  (e.g. `agent:<session-id>` or `user`) and a timestamp in an activity log.
- **Renamed/deleted branches**: lists persist; `tuido move-list <from> <to>`
  re-keys a list (stubbed in the skeleton).

### Storage: local only

- Everything lives in `~/.tuido/`:
  - `tuido.db` — SQLite database, owned exclusively by the service.
  - `config.toml` — configuration, for future use.
  - `tuido.sock` — the service's Unix socket.
  - `tuido.log` — service log (when daemonized).
- **Bootstrap on start**: every binary entry point (TUI, CLI subcommands,
  service, MCP) calls one shared function that creates `~/.tuido/` (mode
  0700) and writes a default `config.toml` if missing. The service
  additionally creates/migrates `tuido.db`. This is fully implemented and
  tested in the skeleton.
- `TUIDO_HOME` environment variable overrides the location (needed for tests;
  documented for users).
- `config.toml` default content: a `version = 1` key plus commented-out
  placeholders (e.g. socket path, log level, TUI refresh/theme). Unknown keys
  are ignored so older binaries tolerate newer configs.

### Architecture: background service owns the DB (user chose option A)

```
 Claude Code ──stdio──▶ tuido-mcp ─┐
 Claude Code ──stdio──▶ tuido-mcp ─┤  Unix socket         ┌───────────────┐
 user pane ───────────▶ tuido (TUI)┼──~/.tuido/tuido.sock─▶ tuido-service │──▶ tuido.db
 shell ───────────────▶ tuido add  ┘  NDJSON requests     │               │
                                      + event stream      └───────────────┘
```

- `tuido-service` is the only process that opens `tuido.db`.
- Clients (MCP server, TUI, CLI subcommands) talk to it over the Unix socket.
- The TUI subscribes and receives change events, so the pane updates live.
- **Auto-start**: any client that cannot connect spawns `tuido-service
  --daemon` detached, then retries connecting with a short backoff. A lock
  file (`~/.tuido/serve.lock`) prevents two services racing. (Stubbed in the
  skeleton; the doc and function signature exist.)

## Workspace layout

```
Cargo.toml                 # [workspace], shared deps, lints, edition 2024
rust-toolchain.toml        # stable
crates/
  tuido-core/              # shared lib
  tuido-service/           # bin `tuido-service`: daemon (socket server + SQLite store)
  tuido-mcp/               # bin `tuido-mcp`: MCP server (stdio) -> service client
  tuido-cli/               # bin `tuido`: CLI + TUI
docs/
  architecture.md
  data-model.md
  protocol.md
  mcp-tools.md
  cli-and-tui.md
  config.md
  roadmap.md
  superpowers/specs/...    # this design
README.md
AGENTS.md
CLAUDE.md                  # one line: see AGENTS.md
```

**Three separate binaries** (user decision, 2026-12-09): `tuido` (TUI + CLI),
`tuido-service`, and `tuido-mcp`. Each binary crate depends only on
`tuido-core`; none depends on another binary crate. SQLite/`rusqlite` is a
dependency of `tuido-service` only; `rmcp` of `tuido-mcp` only;
`ratatui`/`crossterm` of `tuido-cli` only. MCP config is
`command: "tuido-mcp"`.

**Finding the service binary for auto-start**: `config.toml`
`service.path` if set, else a `tuido-service` file next to the current
executable (`std::env::current_exe()`), else `tuido-service` on `PATH`.

### tuido-core (shared lib)

- `paths` — resolve `~/.tuido` (honouring `TUIDO_HOME`), and `bootstrap()`.
  **Implemented + unit tests** (creates dir, writes default config, idempotent,
  does not overwrite an existing config).
- `config` — `Config` struct (serde, `#[serde(default)]`), load from
  `config.toml`. **Implemented** (it is trivial).
- `model` — `Todo { id, list_id, parent_id: Option, title, note: Option,
  status, position, created_at, updated_at, created_by, updated_by }`,
  `Status { Pending, InProgress, Done, Blocked }`, `TodoList { id,
  project_key, branch: Option, created_at }`, `Activity { id, list_id,
  todo_id: Option, actor, action, summary, at }`, `Actor`. IDs are UUIDv7
  strings (sortable, generated client-agnostic).
- `context` — `ListKey { project, branch }` and `resolve(cwd) -> ListKey` by
  shelling out to `git` (no libgit2 dependency). **Implemented + tests**
  (inside repo, inside worktree, outside repo), since it is small and central.
- `protocol` — request/response/event enums shared by service and clients
  (see Protocol below). Types only.
- `client` — `ServiceClient` (connect, `call`, `subscribe`, `ensure_running`).
  Signatures + stub bodies returning `Error::NotImplemented`.
- `error` — `thiserror` error type.

### tuido-service (binary `tuido-service`)

- `clap` args: `--daemon` (detach; logs to `~/.tuido/tuido.log`), otherwise
  runs in the foreground logging to stderr. Calls `bootstrap()` on start.

- `store` — SQLite via `rusqlite` (bundled). Schema in
  `migrations/0001_init.sql`, applied with `PRAGMA user_version`.
  **Migration runner implemented** (opening the DB creates the schema) so
  `tuido-service` bootstrapping the DB works end to end. CRUD methods stubbed.
- `server` — tokio Unix socket listener, per-connection NDJSON loop, a
  `tokio::sync::broadcast` channel for events. Skeleton accepts connections and
  answers `Ping` and returns `NotImplemented` for everything else.
- Schema: `lists`, `todos` (`parent_id` FK `ON DELETE CASCADE`, `position`
  as integer, index on `(list_id, parent_id, position)`), `activity`.
  WAL mode, `foreign_keys=ON`.

### tuido-mcp (binary `tuido-mcp`)

- Calls `bootstrap()` on start. Logs to stderr only (stdout is the MCP
  channel).

- Uses `rmcp` (official Rust MCP SDK), stdio transport.
- Resolves `ListKey` from cwd at startup.
- **Connects lazily** (builder-check call): the MCP handshake and tool listing
  never need the service, so `tuido-mcp` works in Claude Code even against
  the skeleton. Each tool call connects (via `ensure_running`) on demand; in
  the skeleton that yields a tool error "not implemented yet".
- **Actor attribution** (builder-check call): it is not confirmed that Claude
  Code exposes a session id env var to MCP servers, so attribution must not
  depend on one. Actor = first of: the optional `actor` argument on any
  mutating tool; an env var named by `config.toml` `mcp.actor_env` (unset by
  default); `<clientInfo.name>:<short per-process id>` from the MCP
  initialize handshake. Verifying what Claude Code actually provides is a
  roadmap item.
- Tools declared with full input schemas and descriptions (agents read these):
  `list_todos`, `add_todo`, `update_todo`, `move_todo`, `delete_todo`,
  `get_activity`. Bodies stubbed (return a tool error "not implemented yet").

### tuido-cli (binary `tuido`)

- `clap` derive. `tuido` with no args opens the TUI. Subcommands:
  `add <title> [--parent <id>]`, `ls`,
  `done <id>`, `rm <id>`, `move-list <from> <to>`, `init` (just runs
  bootstrap and prints paths — **implemented**).
- **When the service is unreachable** (builder-check call): `add/ls/done/rm/
  move-list` call `ensure_running`; in the skeleton that returns a typed
  `NotImplemented`, printed as a one-line error with non-zero exit (no panic).
  The TUI starts regardless and shows `○ offline` in the header with
  placeholder data.
- **`move-list <from> <to>`** (builder-check call): arguments are branch names
  within the current project (the common case: a renamed branch). The
  protocol's `MoveList { from: ListKey, to: ListKey }` takes full keys, so a
  later `--project` flag (e.g. for a moved/re-cloned repo) needs no wire
  change.
- TUI with `ratatui` + `crossterm`: skeleton renders the layout below with
  placeholder data and quits on `q`, so the look is concrete from day one.

```
 tuido · hatos/tuido @ feat/auth                    ● live
 ─────────────────────────────────────────────────────────
 ▾ [~] Implement auth flow
     [x] Add users table migration
     [~] Login endpoint
       [ ] Rate limiting
     [!] OAuth callback — blocked: need client secret
 ▸ [ ] Write docs (2)
 ─────────────────────────────────────────────────────────
 14:02 agent:abc  ✓ Add users table migration
 j/k move  ⏎ fold  space status  a add  e edit  d del  q quit
```

## Protocol (types defined in skeleton, documented in docs/protocol.md)

Newline-delimited JSON over the Unix socket. Each request:
`{"id": <u64>, "actor": "...", "req": {"type": "...", ...}}`; each response:
`{"id": <u64>, "ok": ...}` or `{"id": <u64>, "err": {...}}`. A `Subscribe
{ list }` request turns the connection into a stream of
`{"event": {...}}` lines (`TodoChanged`, `TodoDeleted`, `ListMoved`).
Requests: `Ping`, `GetList { key }`, `AddTodo`, `UpdateTodo`, `MoveTodo`,
`DeleteTodo`, `GetActivity`, `MoveList`, `Subscribe`. Every request carries a
`ListKey`; the service creates the list lazily on first write.

## Dependencies (workspace-level)

tokio, serde, serde_json, toml, clap, ratatui, crossterm, rusqlite (bundled),
rmcp, thiserror, anyhow (binaries only), tracing + tracing-subscriber, uuid
(v7), time or chrono, directories-free home lookup via `std::env::home_dir`.
Versions: latest stable at scaffold time.

## Documentation deliverables

- **README.md** — what it is and why, quick start (`cargo build`, `tuido
  init`, add MCP config to Claude Code, open TUI in a pane), status: skeleton.
- **AGENTS.md** — for agents working *on* this repo: layout, build/test/lint
  commands, conventions (errors, no panics in stubs, where protocol types
  live, schema change = new migration file), definition of done. Also a short
  section on how agents should *use* tuido via MCP (keep the list current,
  mark in_progress before starting, read `get_activity` on pickup).
- **docs/architecture.md** — the diagram, process model, auto-start, why a
  single writer.
- **docs/data-model.md** — entities, statuses, nesting, cascade, ordering,
  activity log.
- **docs/protocol.md** — wire format and every request/event.
- **docs/mcp-tools.md** — each tool, inputs, outputs, intended agent usage.
- **docs/cli-and-tui.md** — commands, keybindings, the mockup.
- **docs/config.md** — `~/.tuido` layout, `TUIDO_HOME`, config keys.
- **docs/roadmap.md** — ordered milestones from skeleton to v1, each small
  enough to be one agent task.

## Left to the builder

- Exact module/file split inside each crate.
- Specific crate versions and minor dependency choices (e.g. chrono vs time).
- Logging details, error type granularity.
- Whether `position` uses integer gaps or renumbering (document the choice).
- Exact default `config.toml` placeholder keys beyond `version`.
