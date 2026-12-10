# Configuration

## Data directory

`~/.tuido/`, or `$TUIDO_HOME` if set and non-empty. Created with mode `0700`
by every binary on startup if missing (`tuido init` does only that and prints
the paths).

| File | Written by | Purpose |
|---|---|---|
| `config.toml` | bootstrap (once, never overwritten) | settings |
| `tuido.db` (+ `-wal`, `-shm`) | `tuido-service` | SQLite database (WAL mode) |
| `tuido.sock` | `tuido-service` | Unix socket clients connect to |
| `serve.lock` | `tuido-service` | single-instance lock; holds the service pid while it runs |
| `tuido.log` | `tuido-service --daemon` | service log when auto-started |

`TUIDO_HOME` is inherited by an auto-started service, so a client and the
service it starts always agree on the directory. Use it for experiments and
tests:

```sh
TUIDO_HOME=$(mktemp -d) tuido
```

## config.toml

Every key is optional and unknown keys are ignored, so older binaries accept
newer files. A syntax error is reported with the file path, and the file is
never rewritten. The default file:

```toml
# tuido configuration. Unknown keys are ignored.
version = 1

[service]
# Binary used to auto-start the service.
# Default: tuido-service next to the running executable, then PATH.
# path = "/usr/local/bin/tuido-service"
# Seconds between checks for a newly installed tuido-service binary; 0 turns it off.
# upgrade_check_secs = 15

[mcp]
# Name of an env var whose value identifies the agent in the activity log.
# actor_env = "MY_AGENT_SESSION_ID"

# Herdr (`hc`) integration: shows where agents run and types nudges into idle ones.
[hc]
# enabled = true    # false turns every hc call off
# path = "/usr/local/bin/hc"   # default: hc from PATH

# Agent liveness.
[agents]
# heartbeat_secs = 60   # how often each tuido-mcp pings the service
# timeout_secs = 300    # silence after which an agent is gone

# The brainstorming helper that "send ideas" starts (needs hc). The command is
# split like a shell would (quotes, backslashes); {file} is the draft's path
# under <home>/ideas and {batch} the batch id.
[ideas]
# Default (shown here):
# helper_command = "claude \"/superpowers:brainstorming Brainstorm the ideas in {file} into tuido tasks for this branch. You are a planner: add and update todos, don't start them. Call finish_ideas when the user is happy.\""

[log]
# level = "info"

# OpenTelemetry export of spans, metrics and logs. Off unless endpoint is set.
[otel]
# endpoint = "http://localhost:4318"
# protocol = "http/protobuf"   # or "grpc" (then usually :4317)
# headers = { "x-api-key" = "…" }
# sample_ratio = 1.0

[tui]
# theme = "default"
```

| Key | Used by | Meaning |
|---|---|---|
| `version` | — | config format version (1) |
| `service.path` | `tuido`, `tuido-mcp` | service binary to auto-start |
| `service.upgrade_check_secs` | `tuido-service` | seconds between checks for a newly installed service binary (default 15; 0 turns it off) |
| `mcp.actor_env` | `tuido-mcp` | env var naming the agent in the activity log |
| `hc.enabled` | `tuido-service` | `false` disables all `hc` integration (no watcher, no typed nudges, no terminal lookups); default on. Set it in any test config that starts a service |
| `hc.path` | `tuido-service` | the `hc` binary; default `hc` from `PATH`. A missing or failing `hc` is logged at `warn` and treated as "no information" |
| `agents.heartbeat_secs` | `tuido-mcp` | seconds between heartbeats (default 60) |
| `agents.timeout_secs` | `tuido-service` | seconds without a heartbeat before an agent is gone (default 300) |
| `log.level` | `tuido-service`, `tuido-mcp` | tracing filter (`info` / `warn` defaults); `TUIDO_LOG` env overrides |
| `otel.endpoint` | all three binaries | OTLP collector URL (plain `http://` only); export is off when unset or blank |
| `otel.protocol` | all three binaries | `"http/protobuf"` (default, usually port 4318) or `"grpc"` (usually 4317) |
| `otel.headers` | all three binaries | table of header name to value sent with every export |
| `otel.sample_ratio` | all three binaries | fraction of traces kept, 0 to 1 (default 1.0) |
| `tui.theme` | — | reserved |

## Telemetry

With `[otel] endpoint` set, `tuido`, `tuido-mcp` and `tuido-service` send
spans, metrics and logs to that OTLP collector. With no endpoint nothing is
exported and nothing connects anywhere. An invalid `[otel]` value (`sample_ratio`
outside 0..=1, a non-`http://` endpoint, an empty or invalid header) is a startup error: `<binary>: invalid [otel] config: ...`, exit
1. An unreachable collector is never an error; exports are batched on
background threads, time out after 2 seconds, and never block a request.

- **Only the config turns it on.** The standard `OTEL_EXPORTER_OTLP_*`,
  `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES` env vars are not read, so
  a global setting in your shell does not start exporting.
- **Plain `http://` only.** `https://` is refused: there is no TLS support.
  Run a local collector and let it forward over TLS.
- **Header caveat.** Those env vars cannot enable export or set the
  endpoint or resource, but with export on the OpenTelemetry SDK may still read
  `OTEL_EXPORTER_OTLP_HEADERS` (and the per-signal `*_HEADERS`) and
  `OTEL_EXPORTER_OTLP_*COMPRESSION` on both protocols; the env header value
  wins on a key conflict. The SDK also reads its batching tuning vars (`OTEL_BSP_*`, `OTEL_METRIC_EXPORT_INTERVAL`).
- **Never exported:** todo titles, notes, descriptions, URLs, search queries,
  notes bodies and service error messages. Spans, logs and metrics carry only
  ids, request types, actors, list keys (project and branch), error codes,
  counts and durations.

### Seeing it locally

Run any OTLP collector on :4318, for example

```sh
docker run --rm -p 4317:4317 -p 4318:4318 otel/opentelemetry-collector
```

(its debug exporter prints what arrives) or Jaeger all-in-one, then set
`endpoint = "http://localhost:4318"` in `config.toml`.
