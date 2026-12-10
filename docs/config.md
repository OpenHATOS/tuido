# Configuration

## Data directory

Tuido uses `$TUIDO_HOME` when set and non-empty. Hat Rack launches default
to the absolute directory supplied in `$HATOS_APP_DATA_DIR`. Other launches
default to `~/.tuido/`. Each binary creates the directory with mode `0700`
if it is missing. `tuido init` creates the configuration and prints the paths.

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

[log]
# level = "info"

[tui]
# theme = "default"
```

| Key | Used by | Meaning |
|---|---|---|
| `version` | — | config format version (1) |
| `service.path` | `tuido`, `tuido-mcp` | service binary to auto-start |
| `service.upgrade_check_secs` | `tuido-service` | seconds between checks for a newly installed service binary (default 15; 0 turns it off) |
| `mcp.actor_env` | `tuido-mcp` | env var naming the agent in the activity log |
| `log.level` | `tuido-service`, `tuido-mcp` | tracing filter (`info` / `warn` defaults); `TUIDO_LOG` env overrides |
| `tui.theme` | — | reserved |
