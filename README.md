# tuido

A shared todo list that coding agents write to and you watch.

Open `tuido` in a terminal pane (a Herdr pane, tmux split, anything). Agents
working in the same repository and branch create, update and complete todos
through MCP while they work. You see progress live, without reading their
transcripts. When a session ends or another agent picks up the branch, the
list and a log of who changed what are already there, so handoff does not
depend on someone writing a summary.

```
 tuido · hatos/tuido @ feat/auth                    ● live
 ─────────────────────────────────────────────────────────
 ▾ [~] Implement auth flow
     [x] Add users table migration
   ▾ [~] Login endpoint
       [ ] Rate limiting
     [!] OAuth callback ⧗ waiting on: Get OAuth client secret
     [ ] Get OAuth client secret ≡
   [ ] Write docs ↗
 ─────────────────────────────────────────────────────────
 14:02 claude-code:3f2a9c1e  status → done: "Add users table migration"
 q quit  j/k move  space status  a add  b blocker  A child  e edit  d del  ⏎ fold
```

**Status: MVP.** Lists, nesting, live updates, the CLI, the TUI and the MCP
tools work, plus "blocked by" links between todos, tracker urls, long
descriptions and full-text search. See the [roadmap](https://github.com/OpenHATOS/tuido/wiki/Roadmap) for what's next.

## How it fits together

Three programs, one shared library:

| Binary | Crate | Role |
|---|---|---|
| `tuido` | `crates/tuido-cli` | TUI (no arguments) and CLI subcommands |
| `tuido-service` | `crates/tuido-service` | Background service; the only process that touches the database |
| `tuido-mcp` | `crates/tuido-mcp` | MCP server (stdio) that agents use |
| — | `crates/tuido-core` | Model, protocol, paths, git context, service client |

A list belongs to a **repository + branch**, worked out from git. Agents
never pass a list id. All worktrees of a repo share a project, and each
branch has its own list. Outside git, the list belongs to the directory.

You never start the service yourself: the first `tuido` or `tuido-mcp` that
needs it starts it. Data lives in `~/.tuido/` by default, or in the app data directory under Hat Rack.
`$TUIDO_HOME` overrides either location. See
[docs/architecture.md](docs/architecture.md).

## Quick start

```sh
# Install all three binaries into the same directory (~/.cargo/bin).
cargo install --path crates/tuido-cli
cargo install --path crates/tuido-service
cargo install --path crates/tuido-mcp

tuido init                                   # creates ~/.tuido and prints paths

# Give Claude Code the MCP server, for every project:
claude mcp add --scope user tuido -- tuido-mcp
```

Or add it to a project's `.mcp.json`:

```json
{ "mcpServers": { "tuido": { "command": "tuido-mcp" } } }
```

Then, in the repository you're working in, open a pane and run `tuido`.
Under herdr-core you can keep it running as a named terminal and attach to it:

```sh
hc run --bg --name todo --cwd "$PWD" tuido
hc attach todo          # Ctrl+\ detaches
```

From a shell:

```sh
tuido add "Write migration"          # → added 3ff22948  Write migration
tuido add "Backfill" --parent 3ff22948  # nest under a todo (short id = last 8 chars)
tuido ls
tuido done 3ff22948
tuido -b other-branch ls             # another branch's list
```

### Upgrading

`cargo install` is enough. Within about 15 s the running service notices its
new binary and restarts itself in place, and every open TUI pane restarts
with it (same pane, same selected todo; a pane with a half-typed prompt waits
until you finish it). Run `/mcp` in Claude Code to reconnect `tuido-mcp`.

Panes started before this feature need one manual restart.

## Documentation

- [docs/architecture.md](docs/architecture.md): processes, auto-start, single writer
- [docs/data-model.md](docs/data-model.md): lists, todos, statuses, nesting, activity
- [docs/protocol.md](docs/protocol.md): the socket protocol between service and clients
- [docs/mcp-tools.md](docs/mcp-tools.md): tools agents get, and how to use them
- [docs/cli-and-tui.md](docs/cli-and-tui.md): commands and keybindings
- [docs/config.md](docs/config.md): `~/.tuido`, `TUIDO_HOME`, `config.toml`
- [Roadmap](https://github.com/OpenHATOS/tuido/wiki/Roadmap) (wiki): what's next
- [AGENTS.md](AGENTS.md): for agents (and people) working on this repo

## Development

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

Linux and macOS only (Unix domain sockets). MIT licensed.

## Package for HATOS

Install the Rust `x86_64-unknown-linux-musl` target, a native x86-64 musl C compiler, and Python 3.11 or newer. Point `HATOS_SOURCE` at a HATOS checkout containing the [Hat Rack package builder](https://github.com/OpenHATOS/hatos/wiki/Hat-Rack-RFC).

```sh
HATOS_SOURCE=/path/to/hatos scripts/package-hatos.sh
```

The archive is written under `target/hatos/`. The **Package for HATOS** workflow builds and attaches an archive on relevant pull requests using a pinned HATOS builder. Supply the builder commit when dispatching a manual run. The build produces an application archive for the catalog publisher to hash and include in a signed bundle. The package includes the sibling user-space service for automatic startup and the MCP command.

With Hat Rack app data, the daemon uses exclusive SQLite WAL so it can
keep the WAL index in memory. It uses `XDG_RUNTIME_DIR/tuido.sock` when the
session provides an absolute runtime directory. Rack launches use a single-threaded async runtime. Configuration, database and
logs remain under the app data directory. A separate `TUIDO_HOME` uses the
conventional Tuido paths. [SQLite WAL without shared memory](https://sqlite.org/wal.html#use_of_wal_without_shared_memory)
