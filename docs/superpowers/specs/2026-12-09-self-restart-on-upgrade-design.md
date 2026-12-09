# Self-restart on upgrade — design

Status: draft for approval.

## Intent

After `cargo install` replaces the tuido binaries, every long-lived tuido process keeps running
old code until someone kills it by hand: the service until `kill $(cat ~/.tuido/serve.lock)`,
the TUI pane until it is quit and relaunched. The user wants upgrades to take effect on their own.

## Decided by the user

- Self-restarts are fine (a process replacing itself in place).
- The **service** restarts itself when **its own binary** is updated.
- The **TUI** restarts when **the service tells it to**.
- Approach 1: the service polls its binary and `exec`s the new one in place; **check interval 15 s**.

## Goals, non-goals, anti-goals

- Goal: within ~15 s of an install, the service runs the new binary and every open TUI pane
  is running the new `tuido`, in the same pane, without user action.
- Non-goal: `tuido-mcp`. Claude Code owns that process; re-exec would break its MCP session.
  It already connects per tool call, so it reaches the new service; the user reconnects with
  `/mcp` to pick up a new tuido-mcp.
- Non-goal: the one-shot CLI (it exits after each command anyway).
- Non-goal: Windows (tuido is Unix-only today).
- Anti-goal: a restart that loses data the user is typing, or a restart loop, or a service that
  goes away and does not come back because the new binary is broken.

## Approaches considered

1. **Poll + exec in place (chosen).** The service checks its binary every 15 s and replaces
   itself; it is back within a second even if no client is open.
2. Poll + exit. The next client auto-starts the new service. Rejected: nothing runs until a
   client calls, and a broken binary surfaces as a client error instead of being caught.
3. Filesystem notifications (inotify/`notify` crate). Rejected: a new dependency and directory
   watching (installs replace by rename) for latency nobody needs at a 15 s cadence.

## Design

### Service: detect

- At startup, record the binary's path from `std::env::current_exe()` **before** anything can
  replace it (on Linux, `/proc/self/exe` reads `… (deleted)` once the file is replaced), and a
  fingerprint of that path's metadata: device, inode, size, mtime.
- Every 15 s, `stat` the recorded path. A different fingerprint (or the file reappearing after
  being briefly absent) means "updated". A missing or non-executable file means "not yet":
  check again next tick.
- *My call:* on a detected change, wait **2 s** and re-stat; restart only if the fingerprint is
  unchanged across the 2 s (settle window, so a partly written file or an install still copying
  sibling binaries is never picked up).
- *My call:* the interval is config `service.upgrade_check_secs` (default 15; `0` disables).
  This is mainly so tests can use a short interval through `TUIDO_HOME/config.toml` without
  touching process env.

### Service: restart

In order:

1. Broadcast a new event `Event::Restarting` to all subscribers.
2. Stop accepting connections, let in-flight requests finish (same path as SIGTERM shutdown),
   remove the socket.
3. Close the DB. Keep the lock's pid (the pid does not change); the lock fd is close-on-exec,
   so the `exec` releases the flock and the new process re-takes it.
4. `exec` the recorded path with the original arguments and environment (`TUIDO_HOME` kept). The
   pid stays the same; the new process re-acquires the lock, writes its pid, binds the socket.

Failure handling:

- If `exec` itself fails (bad format, permissions), the old process is still alive: log the
  error, re-acquire the lock, re-bind, and keep serving the old code; remember the failed
  fingerprint and do not retry it (retry only when the file changes again). No restart loop.
- If the new binary starts and then dies, clients' existing `ensure_running` auto-start path
  reports the error, as it does today.
- A client that connects during the short gap gets the existing retry/auto-start behaviour; the
  lock prevents a second service.

### Protocol

- Add `Event::Restarting` (no payload). Additive; `PROTOCOL_VERSION` stays 2.
- Left to the builder: confirm an older TUI that receives an unknown event variant degrades to
  "reconnect" rather than a crash; if it crashes, note it in the README upgrade section (old
  panes need one manual restart regardless).

### TUI: restart when told

- On `Event::Restarting`, the TUI re-execs itself: `ratatui::restore()`, then `exec` its own
  binary path (recorded at startup, same reason as the service) with its original arguments.
  Same pid, same pane, same tty.
- It always re-execs on the event, even if only the service binary changed — cheap, and it
  avoids the TUI having to know which file changed. (The 2 s settle window covers `cargo install`
  writing `tuido` a moment after `tuido-service`.)
- *My call:* if `$EDITOR` is open or an input prompt has text in it, defer the restart until the
  user closes it, then restart immediately; the footer shows "new version installed — restarting
  after this edit".
- *My call:* no UI state is carried across the restart except the **selected todo id** (passed
  via a hidden `--select ID` argument); folds and scroll reset. The footer of the new process
  shows "restarted: new version" once.
- If the TUI's `exec` fails, stay running on the old binary and show the error in the footer.

### Docs

- README "Upgrading": `cargo install` is enough; the service and open TUIs pick it up within
  ~15 s; reconnect MCP with `/mcp`; panes started before this feature need one manual restart.
- protocol.md: the `Restarting` event. Config docs: `service.upgrade_check_secs`.

## Testing (for the plan)

- Fingerprint/settle logic as a pure unit (fake stat results): change detected, settle
  unchanged → restart; settle changed → wait; missing file → wait; failed fingerprint not retried.
- Integration: a service in a temp `TUIDO_HOME` with a 1 s interval, binary copied into the temp
  dir; replace the copy; assert a subscriber receives `Restarting`, then the same pid serves
  `Version` again on the socket.
- TUI: `Restarting` event → app returns an `Action::Restart` (deferred while editing); the exec
  itself is not unit-tested.

## Left to the builder

Exact module layout, how the original argv is captured, the shutdown plumbing reused from the
SIGTERM path, and the footer wording.
