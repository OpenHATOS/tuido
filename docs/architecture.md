# Architecture

```
 Claude Code ──stdio──▶ tuido-mcp ─┐
 Claude Code ──stdio──▶ tuido-mcp ─┤  Unix socket         ┌───────────────┐
 user pane ───────────▶ tuido (TUI)┼──~/.tuido/tuido.sock─▶ tuido-service │──▶ tuido.db
 shell ───────────────▶ tuido add  ┘  NDJSON requests     │               │   (SQLite)
                                      + event stream      └───────────────┘
```

## Processes

- **`tuido-service`** is the only process that opens `tuido.db`. One instance
  per data directory, enforced by an exclusive lock on `serve.lock` (which
  holds the service's pid). It accepts any number of connections on
  `tuido.sock`, one task per connection, and serializes store access behind a
  mutex. Every change is published on an in-process broadcast channel.
- **`tuido-mcp`** is started by the agent harness (one per agent session) in
  the agent's working directory. At startup it resolves its list key from git
  and does **not** contact the service: the MCP handshake and `tools/list`
  work without it. Each tool call connects on demand.
- **`tuido`** with no arguments runs the TUI: it subscribes to its list's
  events and refetches the list and recent activity on each one. With a
  subcommand it makes a few requests and exits.

## Why a single writer

SQLite copes with several writers, but tuido also needs one place that knows
every change, so it can push events to every open pane. The service is that
place. Clients stay simple, and the push model means the pane needs no
polling.

## Auto-start

Clients call `tuido_core::client::ensure_running`:

1. Try to connect to `tuido.sock`.
2. If that fails, find the service binary, in order: `service.path` from
   `config.toml`, then `tuido-service` next to the running executable, then
   `tuido-service` on `PATH`.
3. Run it with `--daemon` and `TUIDO_HOME` set to the client's data
   directory. `--daemon` re-launches the service in its own process group
   with output appended to `tuido.log`, and returns at once.
4. Retry connecting with backoff (25 ms doubling, capped at 400 ms; about 3 s
   in total). Failure is `service unavailable: …` naming what was tried.

Two clients racing to start it is safe: the loser's service exits with
"already running" and both connect to the winner.

## Crash recovery

- A stale `tuido.sock` (no listener) is removed and rebound at startup. A
  live one makes a second service exit with `tuido-service: already running`.
- The lock is an OS file lock, released when the process dies.
- The TUI shows `○ offline` when its connection drops and retries every
  second. Running it again starts a new service.

## Stopping the service

`kill $(cat ~/.tuido/serve.lock)` (SIGTERM) or Ctrl-C in the foreground. The
lock file holds the pid only while the service runs (it is emptied on clean
shutdown). It
removes the socket on the way out. Nothing is lost: every request is
committed before it is answered.
