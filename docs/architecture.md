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
  Besides requests it runs a **GC task** (every 30 s, on the serve runtime, so
  it is rebuilt with each in-place upgrade): it marks agents gone when their
  host process has exited or they missed heartbeats for `agents.timeout_secs`
  (releasing their claims and resource holds, taking them out of resource
  queues, handing freed slots to the next in line, and queueing a notice),
  and prunes agents gone for
  more than 7 days (on its first tick, then hourly). After a service suspend
  or downtime (a gap of more than two ticks, or the first tick after start)
  it only releases agents whose host process is dead, never timeouts, so
  neither suspend/resume nor a service restart releases live agents.
  When `hc` is available (`[hc] enabled`, detected at start) it also runs an
  **hc watcher**: a child process `hc events --json` whose terminal status
  changes update each agent's `hc_state`. When an agent goes idle (`idle`
  or `done` both count as idle) with nudges pending, the service types one
  joined line, `tuido: a · b`, into its terminal with `hc send` (`--if idle`
  where hc supports it, so it never types over a working agent or a person's
  draft). One send per idle transition: before sending, the agent's
  `hc_state` becomes `nudged` (shown as working); an idle reading then only
  counts as a new idle transition after hc has reported it non-idle, or 15 s
  after the send. Since hc may report nothing more, each GC tick re-checks
  (`hc get`) agents still `nudged` past those 15 s. `hc` failures (missing binary,
  non-zero exit, bad JSON) are logged at `warn`, treated as "no
  information", and never release an agent on their own. The child is
  killed when the watcher stops.
- **`tuido-mcp`** is started by the agent harness (one per agent session) in
  the agent's working directory. At startup it resolves its list key from git
  and does **not** contact the service: the MCP handshake and `tools/list`
  work without it. Each tool call connects on demand. It registers its agent (`RegisterAgent`)
  and then sends a `Heartbeat` every `agents.heartbeat_secs`; on exit it sends
  `DeregisterAgent` with a 1 s timeout. If the service has forgotten the
  agent (`not_found: agent`) it registers again and retries once.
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
4. Retry connecting with backoff (25 ms doubling, capped at 400 ms; up to 30 s
   in total, since a fresh store can be slow to open under load; the CLI prints
   `tuido: starting the service…` to stderr once after 3 s). Failure is `service unavailable: …` naming what was tried.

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

## Telemetry

`tuido_core::telemetry::init` installs each process's `tracing` subscriber.
OpenTelemetry export is off unless `[otel] endpoint` is set in
`config.toml`; the standard `OTEL_*` env vars never turn it on or set the
endpoint or resource. When it is off, no exporter, socket or thread exists.

- **What each process exports.** `tuido-service`, `tuido-mcp` and `tuido`
  (CLI and TUI share the name) each export spans, metrics and logs over
  OTLP (`http/protobuf` by default, or `grpc`) with resource attributes
  `service.name` and `service.version` only. `tuido-service` and
  `tuido-mcp` also log locally to stderr; `tuido` never writes logs to the
  terminal.
- **Target filter.** Each layer is filtered separately. Only events and
  spans whose target starts with `tuido` reach OTLP: spans at INFO and
  above whatever `log.level` says, logs by the usual `TUIDO_LOG` →
  `log.level` → per-binary default rule. `rmcp`, `tokio`, `hyper`, `tonic`,
  `reqwest` and the SDK's own (`opentelemetry*`) events never do. SDK
  errors reach the local log once, at WARN or above.
- **Failure.** Exports are batched on SDK threads with a 2 s timeout
  (`EXPORT_TIMEOUT`), so an unreachable or stalled collector never blocks a
  request or hangs a process. An invalid `[otel]` value (bad protocol,
  ratio, non-`http://` endpoint or header) is a startup error; an
  unreachable endpoint is not. Only plain `http://` is supported: run a
  local collector for TLS. Standard `OTEL_EXPORTER_OTLP_*` env vars cannot
  enable export or set the endpoint or resource, but with export on the SDK may
  still read `OTEL_EXPORTER_OTLP_HEADERS` (and per-signal `*_HEADERS`) and
  `OTEL_EXPORTER_OTLP_*COMPRESSION` on both protocols; the env header value
  wins on a key conflict.
- **Trace context.** `Envelope.traceparent` carries the caller's W3C trace
  context across the socket so service spans join the client's trace; see
  [protocol.md](protocol.md).
- **Flush before exec.** `telemetry::flush()` runs before every `exec`
  (the service upgrade and the TUI re-exec), so nothing buffered is lost;
  it flushes rather than shuts down so a failed exec keeps exporting. A
  clean exit flushes through the `Guard`'s drop. `init` runs, and the
  `Guard` drops, outside any tokio runtime; gRPC export owns its own
  one-worker runtime.
- **Privacy.** Titles, notes, descriptions, URLs, search queries, notes
  bodies and service error messages are never span attributes, span
  events, log fields or metric attributes. Allowed values are ids, request
  types, actors, list keys (project and branch), error codes, counts and
  durations.
