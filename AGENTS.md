# AGENTS.md

Guidance for agents (and people) working on this repository.

## Layout

```
crates/tuido-core     lib   model, protocol, paths/bootstrap, config, git context, client, tree
crates/tuido-service  bin   tuido-service: SQLite store + Unix socket server
crates/tuido-mcp      bin   tuido-mcp: stdio MCP server
crates/tuido-cli      bin   tuido: CLI subcommands + ratatui TUI
docs/                       design docs (start with architecture.md)
docs/superpowers/           original design spec and implementation plan
```

Dependency rules. Keep them: each binary must stay small and independent.

- Binary crates depend on `tuido-core` only, never on each other.
- `rusqlite` only in `tuido-service`; `rmcp`/`schemars` only in `tuido-mcp`;
  `ratatui` only in `tuido-cli` (use `ratatui::crossterm`, not a direct
  `crossterm` dependency).
- New dependencies go in the root `[workspace.dependencies]` and are used
  with `workspace = true`.

## Commands (definition of done)

All four must pass before a change is done:

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

## Conventions

- **Tests first.** Write the failing test, watch it fail, then implement.
- **No panics on runtime paths.** No `unwrap()`/`expect()`/`todo!()` outside
  tests. Errors are typed (`tuido_core::Error`, `tuido_service::ServiceError`)
  and binaries print `<binary>: <error>` and exit 1.
- **Protocol types live only in `tuido_core::protocol`.** The wire format is
  documented in `docs/protocol.md`; change both together.
- **Schema changes are new migration files**
  (`crates/tuido-service/migrations/000N_*.sql`, registered in `MIGRATIONS`
  in `store.rs`). Never edit a migration that has shipped.
- **Tests never mutate the process environment** (`set_var` is `unsafe` in
  edition 2024). Pass paths explicitly (`Paths::from_home(tempdir)`), or set
  env on spawned child processes. Never point tests at the real `~/.tuido`.
- **`tuido-mcp` stdout is the MCP channel.** Nothing else may print to it;
  log to stderr.
- **Tests never write a file in-process and then exec it.** Another test
  thread's fork can inherit the write fd, and the exec fails with ETXTBSY. Use
  `tuido_core::test_util::{write_executable, copy_executable}` (feature
  `test-util`, enabled from `[dev-dependencies]`). Integration tests that copy
  binaries put them under `env!("CARGO_TARGET_TMPDIR")`, not the tmpfs `/tmp`.
- **Tests that start a service must stop it.** The pid is in `serve.lock`
  (see `crates/tuido-service/tests/autostart.rs`).
- Work happens on `main`; commit per task.

## Adding a request end to end

1. `tuido-core/src/protocol.rs`: add the `Request` (and `Response`/`Event`)
   variant, plus a wire-format test.
2. `tuido-service/src/store.rs`: the storage method, with tests.
3. `tuido-service/src/server.rs`: handle it in `execute`, publishing an
   `Event` if it changes data.
4. Clients: an MCP tool in `tuido-mcp/src/server.rs`, a CLI subcommand in
   `tuido-cli/src/{cli,commands}.rs`, and/or a TUI action in `tui/app.rs` +
   `tui/mod.rs::perform`.
5. Update `docs/protocol.md`, `docs/mcp-tools.md`, `docs/cli-and-tui.md`.

## Using tuido while you work on tuido

If the `tuido` MCP server is configured, use it for your own task list:
call `get_activity`, `list_todos` and `get_notes` (the user's ideas for you) when you start or resume, break the work
into todos, mark each `in_progress` before starting and `done` when finished.
When you can't proceed, add a todo saying what would unblock you with `blocks`
set to the stuck todo (you can't set `blocked` directly). Put detail in
`description`, keep `note` to one line, and `search_todos` before adding
something that may already exist.
