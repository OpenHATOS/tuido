# Plan G: Self-restart on upgrade — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** After `cargo install`, the running `tuido-service` replaces itself with the new binary within ~15 s, and tells every open TUI to replace itself too, in the same pane.

**Architecture:** The service records its binary path and a metadata fingerprint at startup and checks it every `service.upgrade_check_secs` (default 15). On a change that is stable for 2 s it broadcasts `Event::Restarting`, shuts its server down like SIGTERM does (but keeps the lock), and `exec`s the recorded path with its original arguments. Same pid. A failed exec reopens and keeps serving. The TUI turns `Restarting` into a re-exec of its own recorded path, deferred while the user has text in a prompt, carrying the selected todo id.

**Tech Stack:** Rust 2024, tokio, std (`std::os::unix::fs::MetadataExt`, `std::os::unix::process::CommandExt`), clap, ratatui. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-09-self-restart-on-upgrade-design.md`

## Global Constraints

- Default check interval **15 s**; config key `service.upgrade_check_secs`; `0` disables.
- Settle window **2 s**: restart only if the fingerprint is the same 2 s after the change was seen.
- Fingerprint = device, inode, size, mtime (ns). A missing or non-executable file is "not yet", never a restart.
- Record `current_exe()` and `args_os()` at startup, before anything can replace the file.
- The pid stays the same across a service restart. The lock is **not** cleared on an upgrade: exec releases the flock (close-on-exec) and the new process rewrites the same pid.
- A failed exec: log `upgrade failed: <err>`, keep serving the old code, never retry that fingerprint.
- `Event::Restarting` is additive. `PROTOCOL_VERSION` stays 2. It is delivered to **every** subscriber, whatever list it watches.
- Out of scope: tuido-mcp, the one-shot CLI, Windows.
- Work on `main`, one commit per task, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Tests never touch the real `~/.tuido` (use `TUIDO_HOME` temp dirs, set on the child `Command`), and never mutate the test process's env.

## Review Focus

1. **A subscriber on a different list from any change must still get `Restarting`**, or that pane never restarts. Test: Task 3 `restarting_reaches_every_list`.
2. **A partly written or replaced-twice binary must not be exec'd.** Expected: wait until it's stable. Test: Task 2 `settle_waits_for_a_stable_file`.
3. **A broken new binary must not take the service down or loop.** Test: Task 3 `failed_exec_keeps_serving`.
4. **Text the user is typing must survive the restart notice.** Expected: the restart waits, the typed action is sent before exec. Tests: Task 4 `restart_deferred_while_typing`, `deferred_restart_fires_after_enter`.
5. **An uninstalled binary (file missing) must never trigger a restart.** Test: Task 2 `missing_or_non_executable_is_not_a_change`.

Not tested, for the reviewer:
- An **old TUI** (pre-plan) that receives the unknown `{"type":"Restarting"}` event gets `Error::Protocol` from `EventStream::next`. Its sync loop goes offline and reconnects after 1 s; it does not crash.
- The real `cargo install` ordering of the three binaries. This is covered by the 2 s settle; check it manually in Task 4.

---

### Task 1: `Event::Restarting` and the config key

**Files:**
- Modify: `crates/tuido-core/src/protocol.rs`. Add the variant and a wire test.
- Modify: `crates/tuido-core/src/config.rs`. Add the field, an accessor, a `DEFAULT_CONFIG` comment, and tests.
- Modify: `crates/tuido-service/src/server.rs`. Add the `concerns` arm so the code compiles; Task 3 tests that arm.
- Modify: `docs/protocol.md`, `docs/config.md`.

**Interfaces:**
- Produces: `Event::Restarting` (unit variant; wire `{"type":"Restarting"}` inside the `EventFrame`).
- Produces: `ServiceConfig.upgrade_check_secs: Option<u64>`.
- Produces: `impl ServiceConfig { pub fn upgrade_check(&self) -> Option<std::time::Duration> }`. It returns `Some(15 s)` when the key is unset, `None` when it is 0, and `Some(n s)` otherwise.

- [ ] **Step 1: Write failing tests**

In `protocol.rs` tests:
```rust
#[test]
fn restarting_event_wire() {
    let f = EventFrame { event: Event::Restarting };
    let s = serde_json::to_string(&f).unwrap();
    assert_eq!(s, r#"{"event":{"type":"Restarting"}}"#);
    assert_eq!(serde_json::from_str::<EventFrame>(&s).unwrap(), f);
}
```
In `config.rs` tests:
```rust
#[test]
fn upgrade_check_defaults_and_disables() {
    use std::time::Duration;
    assert_eq!(Config::default().service.upgrade_check(), Some(Duration::from_secs(15)));
    let c: Config = toml::from_str("[service]\nupgrade_check_secs = 0\n").unwrap();
    assert_eq!(c.service.upgrade_check(), None);
    let c: Config = toml::from_str("[service]\nupgrade_check_secs = 1\n").unwrap();
    assert_eq!(c.service.upgrade_check(), Some(Duration::from_secs(1)));
}
```

- [ ] **Step 2: Run and confirm they fail**

Run `cargo test -p tuido-core restarting_event_wire upgrade_check`. Expected: a compile error, because the `Restarting` variant and `upgrade_check` don't exist.

- [ ] **Step 3: Implement**

- Add the variant.
- Add the field and the accessor.
- In `DEFAULT_CONFIG` under `[service]`, add:
  ```
  # Seconds between checks for a newly installed tuido-service binary; 0 turns it off.
  # upgrade_check_secs = 15
  ```
- In `server.rs`, `concerns` returns `true` for `Event::Restarting`.
- Docs: add the `Restarting` event to `docs/protocol.md` (a new binary was installed; the service is about to restart; clients reconnect, and the TUI re-execs). Add `upgrade_check_secs` to `docs/config.md`.

- [ ] **Step 4: Run and confirm they pass**

Run `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`. Expected: everything passes with no warnings.

- [ ] **Step 5: Commit**

Commit message: `feat(core): Restarting event and service.upgrade_check_secs`.

---

### Task 2: Binary fingerprint and the upgrade watcher

**Files:**
- Create: `crates/tuido-service/src/upgrade.rs`, with its unit tests in the same file.
- Modify: `crates/tuido-service/src/lib.rs` to add `pub mod upgrade;`.

**Interfaces:**
- Produces:
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub struct Fingerprint { pub dev: u64, pub ino: u64, pub len: u64, pub mtime_ns: i128 }
  /// None if `path` is missing or has no execute bit (mode & 0o111 == 0).
  pub fn fingerprint(path: &Path) -> Option<Fingerprint>;
  pub const SETTLE: Duration = Duration::from_secs(2);
  pub struct Watcher { /* baseline: Fingerprint, rejected: Option<Fingerprint> */ }
  impl Watcher {
      pub fn new(baseline: Fingerprint) -> Watcher;
      /// Some(now) when `now` is present, differs from the baseline, and is not rejected.
      pub fn changed(&self, now: Option<Fingerprint>) -> Option<Fingerprint>;
      /// Never report `fp` again (its exec failed).
      pub fn reject(&mut self, fp: Fingerprint);
  }
  /// Tick every `interval`. On a change, sleep `settle` and return the
  /// fingerprint only if it is unchanged; otherwise keep ticking.
  pub async fn wait_for_upgrade(path: &Path, w: &Watcher, interval: Duration, settle: Duration) -> Fingerprint;
  ```
- Use `std::fs::metadata` (follows symlinks) with `MetadataExt` for `dev`, `ino`, `size`, `mtime`/`mtime_nsec` and `mode`.

- [ ] **Step 1: Write failing tests** (these use temp files; "replace" means write a sibling file, then `rename` it over the target, as installers do)

```rust
#[test] fn replaced_file_is_a_change()            // baseline from file; replace; changed(fingerprint) == Some(new) and new.ino != old.ino
#[test] fn same_file_is_not_a_change()            // changed(Some(baseline)) == None
#[test] fn missing_or_non_executable_is_not_a_change() // fingerprint(missing) == None; replace with mode 0o644 → fingerprint None → changed None
#[test] fn rejected_fingerprint_is_not_reported_again() // reject(new); changed(Some(new)) == None; another replace → Some
#[tokio::test] async fn settle_waits_for_a_stable_file()
    // interval 50ms, settle 300ms. Spawn a task: replace at t=100ms, replace again at t=250ms.
    // wait_for_upgrade returns the fingerprint of the SECOND replacement (equal to fingerprint(path) after it).
#[tokio::test] async fn wait_returns_after_a_change()
    // interval 50ms, settle 100ms; replace once; result == fingerprint(path) within 2 s (tokio::time::timeout).
```
Write executable files with `std::fs::set_permissions(p, Permissions::from_mode(0o755))`.

- [ ] **Step 2: Run and confirm they fail**

Run `cargo test -p tuido-service --lib upgrade`. Expected: a compile error, because the module doesn't exist yet.

- [ ] **Step 3: Implement the module to the interfaces above**

- [ ] **Step 4: Run and confirm they pass**

Run `cargo test -p tuido-service --lib upgrade`. Expected: 6 tests pass. Then run the clippy command from Task 1.

- [ ] **Step 5: Commit**

Commit message: `feat(service): binary fingerprint and upgrade watcher`.

---

### Task 3: The service restarts itself in place

**Files:**
- Modify: `crates/tuido-service/src/server.rs`. Change `serve` so its stop future yields a `Stop`.
- Modify: `crates/tuido-service/src/main.rs`. Add the serve loop, the exec and the fallback.
- Modify: `crates/tuido-service/tests/server.rs`. Adapt `start()` to the new `serve` signature.
- Create: `crates/tuido-service/tests/upgrade.rs`.

**Interfaces:**
- Consumes: `Event::Restarting`, `ServiceConfig::upgrade_check()` (Task 1); `upgrade::{fingerprint, Watcher, wait_for_upgrade, SETTLE}` (Task 2).
- Produces:
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum Stop { Shutdown, Upgrade(upgrade::Fingerprint) }
  /// Accept until `stop` resolves. On Stop::Upgrade, first broadcast
  /// Event::Restarting, then wait 200 ms so subscriber tasks can write it.
  pub async fn serve(listener: UnixListener, store: Store, stop: impl Future<Output = Stop>) -> Result<Stop, ServiceError>;
  ```
- `main.rs::run`, the non-daemon path:
  1. Capture `exe = current_exe()?` and `args = args_os().skip(1).collect()` before anything else.
  2. Build `Watcher::new(fingerprint(&exe))`. If the fingerprint is `None`, never watch.
  3. Acquire the lock once and hold it across iterations.
  4. Loop:
     - Open the store, create a tokio runtime, and inside `block_on`: bind, then run `serve` with a stop future that selects ctrl-c/SIGTERM (`Stop::Shutdown`) against `wait_for_upgrade(...)` (`Stop::Upgrade`). Use only the signal arm when `upgrade_check()` is `None`.
     - Remove the socket. Call `rt.shutdown_timeout(Duration::from_secs(2))` so in-flight requests finish and the store drops.
     - On `Shutdown`: `lock.set_len(0)`, log `tuido-service stopped`, return.
     - On `Upgrade(fp)`: log `upgrading: exec <exe>`, then `let err = Command::new(&exe).args(&args).exec();`. Exec only returns on failure. Then `tracing::error!("upgrade failed: {err}")`, `watcher.reject(fp)`, and continue the loop. The lock is still held and the pid unchanged.

- [ ] **Step 1: Write failing integration tests** in `tests/upgrade.rs`

Helper `Svc`:
- Copy `env!("CARGO_BIN_EXE_tuido-service")` to `<tmp>/bin/tuido-service` with mode 0755.
- Write `<tmp>/home/config.toml` as `[service]\nupgrade_check_secs = 1\n`.
- Spawn the copy (no args) with `.env("TUIDO_HOME", <tmp>/home)` and stderr to `<tmp>/svc.log`.
- Wait up to 5 s for the socket.
- `Drop` kills the child.
- `replace_with(bytes, mode)` writes `<tmp>/bin/.new` and renames it over the copy.

```rust
#[tokio::test] async fn restarts_in_place_on_new_binary() {
    // subscribe to key "main"; svc.replace_with(the real binary's bytes, 0o755);
    // within 15 s the subscription yields Ok(Event::Restarting);
    // then within 10 s connect + Request::Version → Response::Version { protocol: PROTOCOL_VERSION };
    // lock file pid == child.id(); child.try_wait() is Ok(None) (same process, still running).
}
#[tokio::test] async fn restarting_reaches_every_list() {
    // two subscribers on keys "main" and "other"; replace; both receive Event::Restarting within 15 s.
}
#[tokio::test] async fn failed_exec_keeps_serving() {
    // replace_with(b"not a binary\n", 0o755)  (execve fails with ENOEXEC);
    // within 15 s a fresh connect answers Ping with Pong; svc.log contains "upgrade failed";
    // wait 4 more seconds: log contains "upgrade failed" exactly once (no retry of the same file);
    // lock pid == child.id().
}
```

- [ ] **Step 2: Run and confirm they fail**

Run `cargo test -p tuido-service --test upgrade`. Expected: a compile error on `Stop`/`serve`, or, if it compiles, timeouts waiting for `Restarting`.

- [ ] **Step 3: Implement `Stop`, the new `serve`, and the `main.rs` loop**

Also update `tests/server.rs::start()` to pass a stop future that yields `Stop::Shutdown`.

- [ ] **Step 4: Run and confirm they pass**

Run `cargo test --workspace` and the clippy command. Expected: all tests pass, including `autostart.rs`, which shows SIGTERM still clears the pid.

- [ ] **Step 5: Commit**

Commit message: `feat(service): exec the new binary in place when it is installed`.

---

### Task 4: The TUI re-execs itself on `Restarting`

**Files:**
- Modify: `crates/tuido-cli/src/cli.rs`. Add hidden `--select ID` and `--restarted` on `Cli`.
- Modify: `crates/tuido-cli/src/main.rs`. Pass them to `tui::run`.
- Modify: `crates/tuido-cli/src/tui/app.rs`. Add restart state, deferral and the selection on load.
- Modify: `crates/tuido-cli/src/tui/ui.rs`. Show the pending-restart notice in the footer.
- Modify: `crates/tuido-cli/src/tui/mod.rs`. Add `Msg::Restart`, the exec, and `restart_args`.
- Modify: `README.md` ("Upgrading" section) and `docs/cli-and-tui.md`.

**Interfaces:**
- Consumes: `Event::Restarting` (Task 1).
- Produces, in `app.rs`:
  ```rust
  pub enum Action { /* existing */ Restart }
  impl App {
      /// The service is restarting. Some(Action::Restart) now, unless the user is
      /// typing (Mode::Input with a non-empty buffer): then remember it and return None.
      pub fn restart_requested(&mut self) -> Option<Action>;
      /// True once a deferred restart may run (the prompt closed); clears it.
      pub fn take_due_restart(&mut self) -> bool;
      /// Select this todo when it first appears in a snapshot.
      pub fn select_on_load(&mut self, id: String);
      pub restart_pending: bool,
  }
  ```
- `ui.rs`: while `restart_pending`, the footer shows `new version installed — restarting after this edit`. This replaces the `message`, which `on_key` clears on every key.
- `mod.rs`:
  ```rust
  /// Original args minus any --select <v> / --restarted, plus `--restarted` and `--select <id>` if given.
  fn restart_args(original: &[OsString], select: Option<&str>) -> Vec<OsString>;
  pub async fn run(paths, config, key, restore: Restore) -> Result<()>
  pub struct Restore { pub select: Option<String>, pub restarted: bool }
  ```
- `sync`: when `events.next()` yields `Ok(Event::Restarting)`, send `Msg::Restart` and keep looping. The connection then drops, and the normal reconnect follows if the restart is deferred.
- Main loop:
  - **On `Msg::Restart`:** if `app.restart_requested()` returns `Some(Restart)`, re-exec.
  - **After each key:** if `app.take_due_restart()` is true, `await` that key's action through `perform` (not `tokio::spawn`), then re-exec.
  - **Re-exec:** `ratatui::restore()`, then `Command::new(&exe).args(restart_args(&args, selected_id)).exec()`, where `exe` and `args` were recorded at the start of `run`. On failure: `terminal = ratatui::init()` and `app.message = Some(format!("restart failed: {err}"))`.
  - **Editor already covered:** while `$EDITOR` is open the loop is blocked, so `Msg::Restart` waits in the channel. No extra code is needed for that.
- `restore.restarted` sets `app.message = Some("restarted: new version".into())` once at startup. `restore.select` goes to `select_on_load`. `set_snapshot` uses the pending id when it has no current selection to keep.

- [ ] **Step 1: Write failing tests**

In `app.rs` tests (using the existing fixture):
```rust
#[test] fn restart_now_when_idle()            // restart_requested() == Some(Action::Restart)
#[test] fn restart_deferred_while_typing()    // press 'a', type "x"; restart_requested() == None; restart_pending
#[test] fn deferred_restart_fires_after_enter() // ...then Enter returns Some(Action::Add{..title:"x"}) and take_due_restart() == true, then false
#[test] fn empty_prompt_does_not_defer()      // press 'a' (empty buffer); restart_requested() == Some(Restart)
#[test] fn select_on_load_selects_after_snapshot() // App::new; select_on_load("d"); set_snapshot(fixture); selected_node().todo.id == "d"
```
In `mod.rs` tests:
```rust
#[test] fn restart_args_replaces_old_flags() {
    let orig: Vec<OsString> = ["-b", "main", "--select", "old", "--restarted"].map(Into::into).into();
    assert_eq!(restart_args(&orig, Some("new")),
        ["-b", "main", "--restarted", "--select", "new"].map(OsString::from).to_vec());
    assert_eq!(restart_args(&orig, None), ["-b", "main", "--restarted"].map(OsString::from).to_vec());
}
```
In `cli.rs` tests: `tuido --select abc --restarted` parses, with `command` set to `None`.

- [ ] **Step 2: Run and confirm they fail**

Run `cargo test -p tuido-cli`. Expected: a compile error, because the new items don't exist.

- [ ] **Step 3: Implement to the interfaces above**

- Update the README "Upgrading" section:
  - `cargo install` is enough: the service and open TUI panes pick up the new version within about 15 s.
  - Run `/mcp` in Claude Code to reconnect tuido-mcp.
  - Panes started before this feature need one manual restart.
- Mention the self-restart in `docs/cli-and-tui.md`.

- [ ] **Step 4: Run and confirm they pass**

Run `cargo test --workspace` and the clippy command. Expected: all tests pass with no warnings.

- [ ] **Step 5: Manual check with hc** (a temp `TUIDO_HOME`, never `~/.tuido`)

1. Build in release mode and copy `tuido` and `tuido-service` into `<tmp>/bin`.
2. Write `<tmp>/home/config.toml` with `upgrade_check_secs = 1`.
3. Start the TUI with `hc run --bg --name g-tui --cwd <repo> -- env TUIDO_HOME=<tmp>/home <tmp>/bin/tuido`. Add a todo with `a` and move the selection onto it.
4. Replace both binaries in `<tmp>/bin` by copying to a temp name and then `mv` over the original.
5. Within about 5 s, `hc read g-tui` shows the footer `restarted: new version` with the same todo selected. The TUI pid is unchanged (`pgrep -f <tmp>/bin/tuido`), and so is the service pid in `<tmp>/home/serve.lock`.
6. Repeat with the `a` prompt open and text typed. The footer shows the pending notice. Press Enter: the todo is added, then the TUI restarts.
7. Clean up: `hc rm g-tui`, then kill the service pid from `<tmp>/home/serve.lock`.

- [ ] **Step 6: Commit**

Commit message: `feat(tui): re-exec on Restarting, keep the selection, defer while typing`.
