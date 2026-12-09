# tuido Workspace Scaffold Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A buildable four-crate Rust workspace (shared core lib + three separate binaries `tuido`, `tuido-service`, `tuido-mcp`) with the data model, protocol, schema, home-dir bootstrap and git-context resolution real, everything else typed stubs, plus full project documentation.

**Architecture:** `tuido-service` is the single writer of `~/.tuido/tuido.db` and listens on `~/.tuido/tuido.sock` (NDJSON). `tuido-mcp` (stdio MCP, one per agent) and `tuido` (TUI + CLI) are clients. All shared types and the client live in `tuido-core`; no binary crate depends on another.

**Tech Stack:** Rust 1.100 stable, edition 2024, tokio, serde/serde_json, toml, clap (derive), chrono (serde), uuid (v7), thiserror, anyhow (binaries), tracing + tracing-subscriber, rusqlite (bundled, service only), rmcp + schemars (mcp only), ratatui + crossterm (cli only), tempfile (dev).

**Spec:** `docs/superpowers/specs/2026-12-09-tuido-workspace-scaffold-design.md` — read it alongside this plan.

## Global Constraints

- All work happens on `main`; commit at the end of every task (user preference). End commit messages with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Edition 2024; `rust-toolchain.toml` channel `stable`. Linux and macOS only (Unix sockets).
- Binaries: `tuido` (crate `tuido-cli`), `tuido-service` (crate `tuido-service`), `tuido-mcp` (crate `tuido-mcp`). Each depends only on `tuido-core` among workspace crates.
- `rusqlite` only in `tuido-service`; `rmcp`/`schemars` only in `tuido-mcp`; `ratatui`/`crossterm` only in `tuido-cli`.
- Data dir `~/.tuido/` (mode `0700`), overridable by `TUIDO_HOME`. Files: `tuido.db`, `config.toml`, `tuido.sock`, `tuido.log`, `serve.lock`.
- Every binary calls `tuido_core::paths::bootstrap()` first thing.
- No `todo!()`, `unimplemented!()`, `unwrap()` on fallible runtime paths, or panics on any path a binary exercises; stubs return `Error::NotImplemented(&'static str)`.
- `tuido-mcp` writes nothing to stdout except MCP frames; logs go to stderr.
- Tests never mutate process env (`set_var` is `unsafe` in 2024); pass paths/values explicitly, or set env on spawned child processes.
- Done = `cargo build --workspace`, `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check` all pass.
- Dependency versions: latest at scaffold time, added via `cargo add` into `[workspace.dependencies]`, referenced with `workspace = true`.

## Review Focus

1. **Stale socket after a crash** — a leftover `tuido.sock` with no listener must be removed and rebound, not fail with "address in use". (Task 5: `bind_removes_stale_socket`.)
2. **Second service instance** — starting `tuido-service` while one runs must exit non-zero with "already running", not clobber the socket. (Task 5: `second_lock_fails`.)
3. **Malformed `config.toml`** — a user typo must produce an error naming the file path, and bootstrap must not overwrite the user's file. (Task 2: `load_malformed_reports_path`, `bootstrap_keeps_existing_config`.)
4. **Branch names with slashes, detached HEAD, unborn repo** — `feat/auth` stays intact; detached gives `detached@<sha>`; a fresh `git init` with no commits still yields its branch. (Task 3 tests.)
5. **No git / not a repo** — `resolve` never errors; falls back to `path:<cwd>`. (Task 3: `outside_repo_falls_back_to_path`, `missing_git_binary_falls_back`.)

---

### Task 1: Workspace root and core types (model, protocol, error)

**Files:**
- Create: `Cargo.toml`, `rust-toolchain.toml`, `rustfmt.toml` (empty ok), `crates/tuido-core/Cargo.toml`, `crates/tuido-core/src/{lib.rs,error.rs,model.rs,protocol.rs}`
- Create (placeholders so the workspace resolves): `crates/tuido-service/{Cargo.toml,src/main.rs}`, `crates/tuido-mcp/{Cargo.toml,src/main.rs}`, `crates/tuido-cli/{Cargo.toml,src/main.rs}` — each `main` is `fn main() {}`; `tuido-cli` has `[[bin]] name = "tuido"`.
- Modify: `.gitignore` (ensure `/target` present)

**Interfaces:**
- Produces (`tuido_core`):
  - `error::Error` (thiserror): `NotImplemented(&'static str)` ("not implemented yet: {0}"), `Io(#[from] std::io::Error)`, `Config { path: PathBuf, source: toml::de::Error }` ("invalid config {path}: {source}"), `NoHome` ("cannot determine home directory; set TUIDO_HOME"), `Protocol(String)`, `Service(protocol::ErrorBody)`. `pub type Result<T> = std::result::Result<T, Error>;`
  - `model`: `Status { Pending, InProgress, Done, Blocked }` (serde `snake_case`); `ListKey { project: String, branch: Option<String> }` (Eq, Hash, Clone); `TodoList { id: String, key: ListKey, created_at: DateTime<Utc> }`; `Todo { id, list_id: String, parent_id: Option<String>, title: String, note: Option<String>, status: Status, position: i64, created_at, updated_at: DateTime<Utc>, created_by, updated_by: String }`; `Activity { id: String, list_id: String, todo_id: Option<String>, actor: String, action: String, summary: String, at: DateTime<Utc> }`; `pub fn new_id() -> String` (UUIDv7).
  - `protocol`: `Envelope { id: u64, actor: String, req: Request }`; `Request` (`#[serde(tag = "type")]`): `Ping`, `GetList { key }`, `AddTodo { key, parent_id: Option<String>, title, note: Option<String> }`, `UpdateTodo { key, id, title: Option<String>, note: Option<String>, status: Option<Status> }`, `MoveTodo { key, id, parent_id: Option<String>, position: Option<i64> }`, `DeleteTodo { key, id }`, `GetActivity { key, limit: Option<u32> }`, `MoveList { from: ListKey, to: ListKey }`, `Subscribe { key }`; `Response` (`#[serde(tag = "type")]`): `Pong`, `List { list: Option<TodoList>, todos: Vec<Todo> }`, `Todo { todo: Todo }`, `Deleted { id: String }`, `Activity { entries: Vec<Activity> }`, `ListMoved`, `Subscribed`; `Reply { id: u64, #[serde(flatten)] body: ReplyBody }` with `ReplyBody { #[serde(rename = "ok")] Ok(Response), #[serde(rename = "err")] Err(ErrorBody) }`; `ErrorBody { code: ErrorCode, message: String }`; `ErrorCode { NotImplemented, NotFound, Invalid, AlreadyRunning, Internal }` (`snake_case`); `EventFrame { event: Event }`; `Event` (`tag = "type"`): `TodoChanged { todo }`, `TodoDeleted { key, id }`, `ListMoved { from, to }`.

- [ ] **Step 1:** Write root `Cargo.toml`: `[workspace] resolver = "3"`, `members = ["crates/*"]`, `[workspace.package] edition = "2024", license = "MIT", version = "0.1.0"`, `[workspace.lints.rust] unsafe_code = "forbid"`, `[workspace.lints.clippy] all = { level = "warn", priority = -1 }`. Every crate: `[lints] workspace = true`. Create placeholder crates. Run `cargo build --workspace` → succeeds.
- [ ] **Step 2: Write failing wire-format tests** in `crates/tuido-core/src/protocol.rs` `#[cfg(test)]`:

```rust
#[test] fn ping_envelope_wire() {
    let e = Envelope { id: 1, actor: "user".into(), req: Request::Ping };
    assert_eq!(serde_json::to_string(&e).unwrap(), r#"{"id":1,"actor":"user","req":{"type":"Ping"}}"#);
}
#[test] fn error_reply_wire() {
    let r = Reply { id: 7, body: ReplyBody::Err(ErrorBody { code: ErrorCode::NotImplemented, message: "x".into() }) };
    assert_eq!(serde_json::to_string(&r).unwrap(), r#"{"id":7,"err":{"code":"not_implemented","message":"x"}}"#);
}
#[test] fn ok_reply_roundtrip() {
    let s = r#"{"id":2,"ok":{"type":"Pong"}}"#;
    let r: Reply = serde_json::from_str(s).unwrap();
    assert!(matches!(r.body, ReplyBody::Ok(Response::Pong)));
}
#[test] fn status_snake_case() { assert_eq!(serde_json::to_string(&Status::InProgress).unwrap(), r#""in_progress""#); }
```

- [ ] **Step 3:** Run `cargo test -p tuido-core` → FAIL (types missing).
- [ ] **Step 4:** Implement `error.rs`, `model.rs`, `protocol.rs` per Interfaces; `lib.rs` re-exports modules and `Error`, `Result`.
- [ ] **Step 5:** Run `cargo test -p tuido-core` and `cargo clippy --workspace --all-targets -- -D warnings` → PASS.
- [ ] **Step 6:** Commit `feat(core): workspace skeleton with model, protocol and error types`.

### Task 2: Paths, config, bootstrap

**Files:**
- Create: `crates/tuido-core/src/{paths.rs,config.rs}`

**Interfaces:**
- Consumes: `Error`, `Result` (Task 1).
- Produces:
  - `paths::Paths { home, config, db, socket, log, lock: PathBuf }`; `Paths::from_home(home: PathBuf) -> Paths` (files `config.toml`, `tuido.db`, `tuido.sock`, `tuido.log`, `serve.lock`); `Paths::resolve() -> Result<Paths>` = `resolve_from(std::env::var_os("TUIDO_HOME"), std::env::home_dir())`; `pub fn resolve_from(tuido_home: Option<OsString>, user_home: Option<PathBuf>) -> Result<Paths>` (empty `TUIDO_HOME` treated as unset; else `<home>/.tuido`; neither → `Error::NoHome`).
  - `pub fn bootstrap(paths: &Paths) -> Result<()>`: `create_dir_all(home)`, set mode `0o700` when it creates the dir, write `config::DEFAULT_CONFIG` to `paths.config` only if absent. Does not touch the DB.
  - `config::Config { version: u32, service: ServiceConfig { path: Option<PathBuf> }, mcp: McpConfig { actor_env: Option<String> }, log: LogConfig { level: Option<String> }, tui: TuiConfig {} }`, all `#[serde(default)]`, unknown keys ignored; `pub fn load(path: &Path) -> Result<Config>` (missing file → `Config::default()`); `pub const DEFAULT_CONFIG: &str` with exactly:

```toml
# tuido configuration. Unknown keys are ignored.
version = 1

[service]
# Binary used to auto-start the service.
# Default: tuido-service next to the running executable, then PATH.
# path = "/usr/local/bin/tuido-service"

[mcp]
# Name of an env var whose value identifies the agent in the activity log.
# actor_env = "MY_AGENT_SESSION_ID"

[log]
# level = "info"

[tui]
# theme = "default"
```

- [ ] **Step 1: Write failing tests** (use `tempfile::tempdir()`):
  - `resolve_prefers_tuido_home`: `resolve_from(Some("/x".into()), Some("/h".into()))?.home == "/x"`.
  - `resolve_defaults_to_dot_tuido`: `(None, Some("/h"))` → `/h/.tuido`; `(Some(""), Some("/h"))` → `/h/.tuido`.
  - `resolve_without_home_errors`: `(None, None)` → `Err(Error::NoHome)`.
  - `bootstrap_creates_dir_and_config`: home = `tmp/a/b/.tuido` (nested, absent) → dir exists, mode `& 0o777 == 0o700`, config content `== DEFAULT_CONFIG`.
  - `bootstrap_is_idempotent` and `bootstrap_keeps_existing_config`: pre-write `"version = 1\n# mine\n"`, bootstrap twice → file unchanged.
  - `default_config_parses`: `toml::from_str::<Config>(DEFAULT_CONFIG)?.version == 1`.
  - `load_missing_is_default`, `load_ignores_unknown_keys` (`"version = 1\nfuture = true\n[tui]\nx = 1\n"` loads).
  - `load_malformed_reports_path`: write `"version = = 1"`, `load` → `Err(Error::Config { path, .. })` with `path ==` the file, and `to_string()` contains the path.
- [ ] **Step 2:** `cargo test -p tuido-core paths config` → FAIL.
- [ ] **Step 3:** Implement per Interfaces (`std::os::unix::fs::PermissionsExt` for mode).
- [ ] **Step 4:** Tests → PASS; clippy clean.
- [ ] **Step 5:** Commit `feat(core): ~/.tuido paths, config and bootstrap`.

### Task 3: Git context resolution

**Files:**
- Create: `crates/tuido-core/src/context.rs`

**Interfaces:**
- Consumes: `ListKey` (Task 1).
- Produces: `pub fn resolve(cwd: &Path) -> ListKey` (never fails) = `resolve_with(cwd, "git")`; `pub fn resolve_with(cwd: &Path, git: &str) -> ListKey`; `impl ListKey { pub fn display_name(&self) -> String }`.
- Rules: project = canonicalized output of `git -C <cwd> rev-parse --path-format=absolute --git-common-dir`; branch = `git -C <cwd> symbolic-ref --short -q HEAD`, else `detached@` + `git rev-parse --short HEAD`. Any git failure (spawn error, non-zero exit) → `ListKey { project: format!("path:{}", canonical_cwd), branch: None }`. `display_name`: for `path:` keys the last path component; for git keys the last two components of the repo dir (common dir with a trailing `.git` component stripped), e.g. `/home/u/projects/hatos/tuido/.git` → `hatos/tuido`.

- [ ] **Step 1: Write failing tests.** Helper `git(dir, args)` runs `git -c user.name=t -c user.email=t@t.invalid -c init.defaultBranch=main <args>` in `dir` with env `GIT_CEILING_DIRECTORIES=<tmp parent>` and asserts success.
  - `unborn_repo_reports_branch`: `git init` → `resolve(dir).branch == Some("main")`, project ends with `.git`.
  - `branch_with_slash`: commit `--allow-empty -m x`, `checkout -b feat/auth` → `Some("feat/auth")`.
  - `subdirectory_same_key`: `resolve(dir/sub) == resolve(dir)`.
  - `worktree_shares_project`: commit, `worktree add ../wt -b other` → same `project`, branch `Some("other")`.
  - `detached_head`: commit, `checkout --detach` → branch starts with `"detached@"`.
  - `outside_repo_falls_back_to_path`: plain tempdir → project `== format!("path:{}", canonical)`, branch `None`.
  - `missing_git_binary_falls_back`: `resolve_with(repo_dir, "definitely-not-git")` → `path:` key.
  - `display_names`: `ListKey{project:"/home/u/projects/hatos/tuido/.git".into(),..}.display_name() == "hatos/tuido"`; `path:/tmp/scratch` → `"scratch"`.
- [ ] **Step 2:** `cargo test -p tuido-core context` → FAIL.
- [ ] **Step 3:** Implement with `std::process::Command`.
- [ ] **Step 4:** Tests → PASS; clippy clean.
- [ ] **Step 5:** Commit `feat(core): resolve list key from git context`.

### Task 4: Service client stub and service-binary lookup

**Files:**
- Create: `crates/tuido-core/src/client.rs`

**Interfaces:**
- Consumes: `Paths`, `Config`, `Request`, `Response`, `Event`, `ListKey`, `Error`.
- Produces:
  - `pub struct ServiceClient` (fields private; holds a future `tokio::net::UnixStream`); `pub async fn connect(paths: &Paths) -> Result<ServiceClient>`; `pub async fn call(&mut self, actor: &str, req: Request) -> Result<Response>`; `pub async fn subscribe(self, actor: &str, key: ListKey) -> Result<EventStream>`.
  - `pub struct EventStream`; `pub async fn next(&mut self) -> Option<Result<Event>>`.
  - `pub async fn ensure_running(paths: &Paths, config: &Config) -> Result<ServiceClient>` — documented contract: connect; on failure acquire nothing, spawn `locate_service_binary(..)` with `--daemon`, retry connect with backoff (50ms doubling, ~2s total).
  - **All of the above return `Err(Error::NotImplemented("<fn name>"))` in the skeleton.**
  - `pub fn locate_service_binary(config: &Config, current_exe: Option<&Path>, path_env: Option<&OsStr>) -> Option<PathBuf>` — **implemented**: `config.service.path` if set (returned as-is) → `current_exe.parent()/tuido-service` if it is a file → first `tuido-service` file in `std::env::split_paths(path_env)` → `None`.
- [ ] **Step 1: Write failing tests:** `locate_prefers_config`, `locate_uses_sibling_of_exe` (tempdir with `bin/tuido` and `bin/tuido-service` files), `locate_falls_back_to_path` (no sibling; `path_env` = two tempdirs, second has the file), `locate_none_when_absent`, and `#[tokio::test] stubs_return_not_implemented`: `ensure_running(&Paths::from_home(tmp), &Config::default()).await` is `Err(Error::NotImplemented(_))`.
- [ ] **Step 2:** Run → FAIL. **Step 3:** Implement (add `tokio` with `net`, `io-util`, `time`, `rt`, `macros` to core). **Step 4:** Run → PASS, clippy clean.
- [ ] **Step 5:** Commit `feat(core): service client interface and binary lookup`.

### Task 5: tuido-service binary (store migration, socket server, lock)

**Files:**
- Create: `crates/tuido-service/src/{lib.rs,main.rs,store.rs,server.rs,error.rs}`, `crates/tuido-service/migrations/0001_init.sql`
- Test: `crates/tuido-service/tests/server.rs`

**Interfaces:**
- Consumes: `Paths`, `bootstrap`, `config::load`, protocol types, `ListKey`.
- Produces:
  - `error::ServiceError` (thiserror): `Core(#[from] tuido_core::Error)`, `Sqlite(#[from] rusqlite::Error)`, `Io(#[from] io::Error)`, `AlreadyRunning`.
  - `store::Store`: `pub fn open(path: &Path) -> Result<Store, ServiceError>` (sets `journal_mode=WAL`, `foreign_keys=ON`, applies migrations in order while `PRAGMA user_version` < index, inside a transaction); `pub fn schema_version(&self) -> Result<i64, ServiceError>`; stubs returning `Core(NotImplemented(..))`: `get_list(&self, key: &ListKey) -> Result<(Option<TodoList>, Vec<Todo>), _>`, `add_todo(&mut self, key, parent_id: Option<&str>, title: &str, note: Option<&str>, actor: &str) -> Result<Todo, _>`, `update_todo`, `move_todo`, `delete_todo`, `activity(&self, key, limit: u32) -> Result<Vec<Activity>, _>`, `move_list(&mut self, from, to) -> Result<(), _>`.
  - `server`: `pub fn acquire_lock(path: &Path) -> Result<std::fs::File, ServiceError>` (`File::try_lock`; `WouldBlock` → `AlreadyRunning`); `pub async fn bind(socket: &Path) -> Result<UnixListener, ServiceError>` (if path exists: `UnixStream::connect` succeeds → `AlreadyRunning`, else remove file; then bind); `pub async fn serve(listener: UnixListener, store: Store, shutdown: impl Future<Output = ()>) -> Result<(), ServiceError>`; `pub fn handle(store: &Mutex<Store>, env: Envelope) -> Reply` — `Ping` → `Pong`; everything else → `ErrorCode::NotImplemented`. Per-connection loop reads lines; an unparsable line → `Reply { id: 0, err: Invalid }` and the connection stays open. Holds a `tokio::sync::broadcast::Sender<Event>` for future `Subscribe` (unused in skeleton, `#[allow(dead_code)]` with a comment).
  - `main.rs`: clap `Args { #[arg(long)] daemon: bool }`. Order: `Paths::resolve` → `bootstrap` → `config::load` → `acquire_lock` → `Store::open(paths.db)` → `bind` → `serve` until ctrl-c, then remove the socket file. `--daemon`: re-spawn `current_exe()` without `--daemon`, `stdin` null, `stdout`/`stderr` appended to `paths.log`, `process_group(0)`, then exit 0. `AlreadyRunning` → stderr `tuido-service: already running` and exit code 1. Tracing to stderr, level from `config.log.level` (default `info`).
- Schema `0001_init.sql`:

```sql
CREATE TABLE lists (
  id TEXT PRIMARY KEY, project TEXT NOT NULL, branch TEXT,
  created_at TEXT NOT NULL, UNIQUE (project, branch));
CREATE TABLE todos (
  id TEXT PRIMARY KEY,
  list_id TEXT NOT NULL REFERENCES lists(id) ON DELETE CASCADE,
  parent_id TEXT REFERENCES todos(id) ON DELETE CASCADE,
  title TEXT NOT NULL, note TEXT,
  status TEXT NOT NULL CHECK (status IN ('pending','in_progress','done','blocked')),
  position INTEGER NOT NULL,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  created_by TEXT NOT NULL, updated_by TEXT NOT NULL);
CREATE INDEX todos_tree ON todos (list_id, parent_id, position);
CREATE TABLE activity (
  id TEXT PRIMARY KEY,
  list_id TEXT NOT NULL REFERENCES lists(id) ON DELETE CASCADE,
  todo_id TEXT, actor TEXT NOT NULL, action TEXT NOT NULL,
  summary TEXT NOT NULL, at TEXT NOT NULL);
CREATE INDEX activity_by_list ON activity (list_id, at);
```

  Note in the file header: `branch` NULL means a `path:` list; SQLite treats NULLs as distinct in UNIQUE, so the store must look up `branch IS NULL` explicitly (document in docs/data-model.md).

- [ ] **Step 1: Write failing store tests** (`store.rs` unit tests): `open_creates_schema` (`schema_version()==1`; tables `lists`, `todos`, `activity` exist via `sqlite_master`; `PRAGMA foreign_keys` = 1), `open_is_idempotent` (open, drop, reopen → still 1), `crud_is_stubbed` (`get_list` → `NotImplemented`).
- [ ] **Step 2: Write failing server tests** (`tests/server.rs`, `#[tokio::test]`, socket in tempdir): `ping_roundtrip` (send `{"id":1,"actor":"t","req":{"type":"Ping"}}\n`, read line == `{"id":1,"ok":{"type":"Pong"}}`), `unknown_request_not_implemented` (`GetList` → `err.code == "not_implemented"`, same id), `malformed_line_keeps_connection` (send `nope\n` → `id 0`, code `invalid`; then Ping on same connection → Pong), `bind_removes_stale_socket` (create a plain file at the socket path → `bind` succeeds), `bind_refuses_live_socket` (bind once, bind again → `AlreadyRunning`), `second_lock_fails` (`acquire_lock` twice on same path, first held → `AlreadyRunning`).
- [ ] **Step 3:** `cargo test -p tuido-service` → FAIL.
- [ ] **Step 4:** Implement per Interfaces (migration embedded with `include_str!`).
- [ ] **Step 5:** Tests → PASS. Manual check: `TUIDO_HOME=$(mktemp -d) cargo run -p tuido-service` starts, creates `tuido.db`, `config.toml`, `tuido.sock`; a second instance with the same `TUIDO_HOME` prints `tuido-service: already running`, exit 1; ctrl-c removes the socket.
- [ ] **Step 6:** Commit `feat(service): sqlite schema, socket server with ping, single-instance lock`.

### Task 6: tuido-mcp binary

**Files:**
- Create: `crates/tuido-mcp/src/{lib.rs,main.rs,server.rs,actor.rs}`
- Test: `crates/tuido-mcp/tests/stdio.rs`

**Interfaces:**
- Consumes: `Paths`, `bootstrap`, `config::load`, `context::resolve`, `client::ensure_running`, `Status`, `ListKey`.
- Produces:
  - `actor::resolve_actor(arg: Option<&str>, env_value: Option<String>, client_name: Option<&str>, proc_id: &str) -> String` — first non-empty of: `arg`; `env_value`; `format!("{client_name}:{proc_id}")`; `format!("agent:{proc_id}")`. `proc_id` = first 8 chars of a UUIDv7 generated at startup.
  - `server::TuidoMcp { key: ListKey, paths: Paths, config: Config, proc_id: String, client_name: OnceLock<String> }` implementing rmcp's `ServerHandler` (capture `clientInfo.name` on initialize; `get_info` instructions text: one paragraph telling agents the list is the current repo+branch, to mark items `in_progress` before starting and `done` when finished, and to call `get_activity` when picking up work).
  - Tools (rmcp `#[tool]`, args structs derive `Deserialize` + `schemars::JsonSchema`, every field documented): `list_todos { branch?: String }`, `add_todo { title: String, parent_id?: String, note?: String, branch?, actor? }`, `update_todo { id: String, title?, note?, status?: Status-as-string enum, branch?, actor? }`, `move_todo { id, parent_id?, position?: i64, branch?, actor? }`, `delete_todo { id, branch?, actor? }`, `get_activity { limit?: u32, branch? }`. Each body: call `ensure_running`; on `Err(e)` return a tool-level error result (`is_error: true`) with text `e.to_string()` — in the skeleton that is `not implemented yet: ensure_running`. Never an MCP protocol error.
  - `main.rs`: resolve paths → bootstrap → load config → `context::resolve(current_dir)` → serve on stdio. Does **not** contact the service at startup. Tracing to stderr only.
- [ ] **Step 1: Write failing tests:** `actor.rs` unit tests `arg_wins`, `env_beats_client`, `client_name_used`, `empty_strings_skipped` (`Some("")` arg and `Some("".into())` env fall through), `last_resort_agent_prefix`. `tests/stdio.rs` `lists_six_tools_without_service`: spawn `env!("CARGO_BIN_EXE_tuido-mcp")` with `TUIDO_HOME=<tempdir>` and `current_dir(tempdir)`, write the three lines below, read stdout lines (10s timeout) until the `id: 2` reply; assert its `result.tools[*].name` set == `{list_todos, add_todo, update_todo, move_todo, delete_todo, get_activity}`; then send `{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"add_todo","arguments":{"title":"x"}}}` and assert `result.isError == true` and text contains `not implemented`; assert `<tempdir>/config.toml` exists.

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
```

- [ ] **Step 2:** `cargo test -p tuido-mcp` → FAIL.
- [ ] **Step 3:** Implement per Interfaces using the current rmcp release's tool-router macros and stdio transport (check its README for the exact macro names of the version `cargo add` picks).
- [ ] **Step 4:** Tests → PASS; clippy clean.
- [ ] **Step 5:** Commit `feat(mcp): stdio MCP server with stubbed todo tools`.

### Task 7: tuido binary (CLI + TUI)

**Files:**
- Create: `crates/tuido-cli/src/{main.rs,cli.rs,commands.rs,tui/mod.rs,tui/app.rs,tui/ui.rs}`
- Test: `crates/tuido-cli/tests/cli.rs`

**Interfaces:**
- Consumes: `Paths`, `bootstrap`, `config::load`, `context::resolve`, `ListKey::display_name`, `client::ensure_running`, `Status`.
- Produces:
  - `cli::Cli { #[command(subcommand)] command: Option<Command> }`; `Command { Init, Add { title: String, #[arg(long)] parent: Option<String> }, Ls, Done { id: String }, Rm { id: String }, MoveList { from: String, to: String } }` (kebab-case → `move-list`).
  - `commands::init(paths: &Paths) -> anyhow::Result<()>` — **implemented**: bootstrap, then print `home:`, `config:`, `db:`, `socket:` lines with paths. Other commands: `ensure_running(..).await?` then (unreachable in skeleton) a stub; the error propagates.
  - `main`: `anyhow` errors printed as `tuido: <error>` to stderr, exit 1. No subcommand → TUI.
  - `tui::app::App { title: String /* display_name @ branch */, connection: Connection { Live, Offline }, rows: Vec<Row>, activity: Vec<String>, selected: usize }`, `Row { depth: u16, status: Status, title: String, folded_children: Option<usize> }`, `App::placeholder(key: &ListKey) -> App` (the mockup's rows and activity line, `Offline`).
  - `tui::ui::render(frame: &mut Frame, app: &App)` — header `tuido · {title}` with right-aligned `● live` / `○ offline`; tree (status glyphs `[ ]` pending, `[~]` in progress, `[x]` done, `[!]` blocked; `▾`/`▸` on parents; indent 2 per depth); activity strip; footer `j/k move  ⏎ fold  space status  a add  e edit  d del  q quit`.
  - `tui::run(app: App) -> anyhow::Result<()>` — ratatui terminal init/restore (restore on error too), j/k/arrow move selection, quit on `q`, `Esc`, ctrl-c. Other keys no-op.
- [ ] **Step 1: Write failing tests:**
  - `cli.rs` unit `parses_all_commands`: `Cli::try_parse_from` for `["tuido"]` (None), `["tuido","add","x","--parent","p1"]`, `["tuido","move-list","old","new"]`.
  - `ui.rs` unit `renders_placeholder` with `TestBackend::new(64, 14)`: buffer text contains `tuido · hatos/tuido @ feat/auth`, `○ offline`, `[~] Implement auth flow`, `[!] OAuth callback`, `q quit`.
  - `tests/cli.rs`: `init_creates_home` (run `CARGO_BIN_EXE_tuido init` with `TUIDO_HOME=<tmp>/h` → exit 0, `<tmp>/h/config.toml` exists, stdout contains it); `ls_fails_cleanly_without_service` (exit code 1, stderr starts with `tuido:` and contains `not implemented`, stderr does not contain `panicked`).
- [ ] **Step 2:** `cargo test -p tuido-cli` → FAIL.
- [ ] **Step 3:** Implement per Interfaces.
- [ ] **Step 4:** Tests → PASS; clippy clean. Manual: `cargo run -p tuido-cli` shows the layout; `q` exits and the terminal is restored.
- [ ] **Step 5:** Commit `feat(cli): tuido CLI and placeholder TUI`.

### Task 8: Documentation

**Files:**
- Create/replace: `README.md`, `AGENTS.md`, `CLAUDE.md`, `docs/{architecture.md,data-model.md,protocol.md,mcp-tools.md,cli-and-tui.md,config.md,roadmap.md}`

Content requirements (source of truth is the spec and the code from Tasks 1–7; docs must match the code's actual names):

- [ ] **Step 1:** `README.md` — what/why (follow along + handoff), status banner "skeleton: CRUD not implemented yet", the three binaries, quick start (`cargo install --path crates/tuido-cli` and likewise for service and mcp; `tuido init`; Claude Code MCP config `{"mcpServers":{"tuido":{"command":"tuido-mcp"}}}` / `claude mcp add tuido -- tuido-mcp`; open `tuido` in a pane), links to every doc.
- [ ] **Step 2:** `AGENTS.md` — for agents working on this repo: workspace layout + dependency rules (Global Constraints), the four done-commands, conventions (stubs return `NotImplemented`, no panics; protocol types only in `tuido-core::protocol`; schema changes = new numbered migration file, never edit applied ones; tests never mutate env; mcp stdout is sacred), how to add a request end-to-end (protocol → store → server → client → mcp tool → cli), work on `main` and commit per task. Plus a "Using tuido while you work" section: keep the list current, `in_progress` before starting, `done` after, `blocked` with a note, call `get_activity` on pickup. `CLAUDE.md` = `See [AGENTS.md](AGENTS.md).`
- [ ] **Step 3:** `docs/architecture.md` (diagram, process model, single writer, auto-start + binary lookup order, lock + stale socket handling, lazy MCP connect); `docs/data-model.md` (entities from `model.rs`, statuses, nesting + cascade, integer positions with renumber-on-move as the intended strategy, activity log, ListKey rules incl. detached/`path:`/NULL-branch lookup); `docs/protocol.md` (framing, envelope/reply/event examples copied from Task 1 tests, every request/response/event, error codes, which are implemented today: only `Ping`).
- [ ] **Step 4:** `docs/mcp-tools.md` (each tool's args/results/intended usage, actor resolution order, list resolution from cwd + `branch` override, open item: verify what session identity Claude Code exposes); `docs/cli-and-tui.md` (commands, mockup, keybindings, offline behavior); `docs/config.md` (`~/.tuido` layout, `TUIDO_HOME`, the full `DEFAULT_CONFIG` and each key's meaning/status).
- [ ] **Step 5:** `docs/roadmap.md` — ordered milestones, each one agent-task sized: (1) client `connect`/`call` + service `GetList`/`AddTodo` + store CRUD; (2) remaining CRUD + activity writes; (3) `ensure_running` auto-start; (4) `Subscribe` + broadcast events; (5) MCP tools wired to client; (6) TUI live data + subscription + editing keys; (7) CLI data commands; (8) `move-list`; (9) session identity investigation; (10) CI workflow.
- [ ] **Step 6:** Verify: every relative link resolves (`grep -o '](\S*\.md)'` and check files exist); names in docs match code (`grep -rn "tuido serve\|tuido mcp" README.md AGENTS.md docs/*.md` returns nothing).
- [ ] **Step 7:** Commit `docs: README, AGENTS and design docs for the skeleton`.

### Task 9: Final verification

- [ ] **Step 1:** Run `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace` → all pass, zero warnings.
- [ ] **Step 2:** `grep -rn "todo!\|unimplemented!" crates/` → no matches.
- [ ] **Step 3:** `cargo tree -p tuido-cli | grep -E "rusqlite|rmcp"`, `cargo tree -p tuido-mcp | grep -E "rusqlite|ratatui"`, `cargo tree -p tuido-service | grep -E "rmcp|ratatui"` → all empty.
- [ ] **Step 4:** Commit any fixes (`chore: final verification fixes`), if there were any.
