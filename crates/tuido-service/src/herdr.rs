//! The `hc` (herdr terminal multiplexer CLI) adapter, behind a trait so the
//! service can be tested with [`FakeHerdr`].
//!
//! Logging rule: failures are logged at `warn` with the terminal address and
//! the error kind only, never terminal text or titles.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tuido_core::config::HcConfig;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Every `hc` call except `events` gets this long.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// `detect` waits this long for `hc server status`.
const DETECT_TIMEOUT: Duration = Duration::from_secs(2);
/// `hc` exits with this when `--if` doesn't match the terminal's status.
const EXIT_STATUS_MISMATCH: i32 = 10;
/// `hc` exits with this when the terminal doesn't exist.
const EXIT_NOT_FOUND: i32 = 3;

/// What went wrong talking to `hc`. Carries no terminal text.
#[derive(Debug, thiserror::Error)]
pub enum HcError {
    #[error("could not run hc: {0}")]
    Spawn(String),
    #[error("hc timed out")]
    Timeout,
    #[error("hc exited with {0:?}")]
    Exit(Option<i32>),
    #[error("hc output was not understood")]
    BadOutput,
}

impl HcError {
    /// A short stable name for logs.
    pub fn kind(&self) -> &'static str {
        match self {
            HcError::Spawn(_) => "spawn",
            HcError::Timeout => "timeout",
            HcError::Exit(_) => "exit",
            HcError::BadOutput => "bad_output",
        }
    }
}

/// Facts about one terminal, from `hc get <t> --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalInfo {
    pub address: String,
    /// `live`, `finished`, ...
    pub state: String,
    /// `status.state`: `working`, `idle`, `done`, ...; `None` while unknown.
    pub status: Option<String>,
    pub space: Option<String>,
    pub tab: Option<String>,
    pub r#where: Option<String>,
}

impl TerminalInfo {
    /// What to store as the agent's `hc_state`: the status when there is one
    /// (idleness), else the state (live/finished).
    pub fn stored_state(&self) -> &str {
        self.status.as_deref().unwrap_or(&self.state)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    Sent,
    NotIdle,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunSpec {
    pub name: String,
    pub cwd: PathBuf,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub labels: Vec<(String, String)>,
}

pub trait Herdr: Send + Sync {
    /// `Ok(None)` when the terminal doesn't exist.
    fn get(&self, t: &str) -> BoxFut<'_, Result<Option<TerminalInfo>, HcError>>;
    fn send_if_idle(&self, t: &str, text: &str) -> BoxFut<'_, Result<SendOutcome, HcError>>;
    /// Starts a terminal; returns its address.
    fn run(&self, spec: RunSpec) -> BoxFut<'_, Result<String, HcError>>;
    /// Terminal addresses whose facts changed (plus every terminal of the
    /// first snapshot). The channel closes when the event stream ends.
    fn events(&self) -> BoxFut<'_, Result<mpsc::Receiver<String>, HcError>>;
}

fn terminal_from_value(v: &Value) -> Option<TerminalInfo> {
    let label = |k: &str| {
        v.get("labels")
            .and_then(|l| l.get(k))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    Some(TerminalInfo {
        address: v.get("address")?.as_str()?.to_owned(),
        state: v.get("state")?.as_str()?.to_owned(),
        status: v
            .get("status")
            .and_then(|s| s.get("state"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        space: label("herdr.space"),
        tab: label("herdr.tab"),
        r#where: label("where"),
    })
}

/// `error.kind` of an hc JSON error (`{"error":{"kind":"not_found",...}}`),
/// read from the first line that parses.
fn error_kind(out: &str) -> Option<String> {
    out.lines().find_map(|l| {
        let v: Value = serde_json::from_str(l.trim()).ok()?;
        v.get("error")?.get("kind")?.as_str().map(str::to_owned)
    })
}

/// Parse the output of `hc get <t> --json`.
pub fn parse_get_json(s: &str) -> Result<TerminalInfo, HcError> {
    let v: Value = serde_json::from_str(s).map_err(|_| HcError::BadOutput)?;
    terminal_from_value(&v).ok_or(HcError::BadOutput)
}

/// Terminal addresses named by one `hc events --json` line: every `address`
/// of a snapshot line, or the `terminal` of an event notification. Anything
/// else yields nothing.
pub fn parse_events_line(line: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    if let Some(ts) = v.get("terminals").and_then(Value::as_array) {
        return ts
            .iter()
            .filter_map(|t| t.get("address").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
    }
    if v.get("method").and_then(Value::as_str) == Some("event")
        && let Some(t) = v
            .get("params")
            .and_then(|p| p.get("terminal"))
            .and_then(Value::as_str)
    {
        return vec![t.to_owned()];
    }
    Vec::new()
}

/// The real adapter: shells out to `hc`.
#[derive(Debug, Clone)]
pub struct HcCli {
    path: PathBuf,
    call_timeout: Duration,
}

struct Finished {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl HcCli {
    /// `None` when hc is disabled by config, missing, or `server status`
    /// fails or takes over 2 s.
    pub async fn detect(cfg: &HcConfig) -> Option<HcCli> {
        if cfg.enabled == Some(false) {
            return None;
        }
        let cli = HcCli {
            path: cfg.path.clone().unwrap_or_else(|| PathBuf::from("hc")),
            call_timeout: CALL_TIMEOUT,
        };
        match cli.exec(&["server", "status"], &[], DETECT_TIMEOUT).await {
            Ok(f) if f.code == Some(0) => Some(cli),
            Ok(f) => {
                tracing::warn!(exit = ?f.code, "hc server status failed; hc disabled");
                None
            }
            Err(e) => {
                tracing::warn!(error = e.kind(), "hc not usable; hc disabled");
                None
            }
        }
    }

    async fn exec(
        &self,
        args: &[&str],
        env: &[(String, String)],
        timeout: Duration,
    ) -> Result<Finished, HcError> {
        let mut cmd = Command::new(&self.path);
        cmd.args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let out = tokio::time::timeout(timeout, cmd.output())
            .await
            .map_err(|_| HcError::Timeout)?
            .map_err(|e| HcError::Spawn(e.kind().to_string()))?;
        Ok(Finished {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    async fn get_inner(&self, t: &str) -> Result<Option<TerminalInfo>, HcError> {
        let f = self
            .exec(&["get", t, "--json"], &[], self.call_timeout)
            .await?;
        match f.code {
            Some(0) => parse_get_json(&f.stdout).map(Some),
            Some(EXIT_NOT_FOUND) => Ok(None),
            // Only hc's own JSON error saying so; any other failure is not
            // evidence the terminal is gone.
            _ if error_kind(&f.stderr) == Some("not_found".into())
                || error_kind(&f.stdout) == Some("not_found".into()) =>
            {
                Ok(None)
            }
            c => Err(HcError::Exit(c)),
        }
    }

    /// Idle means status `idle` or `done`, but `hc send --if` only accepts
    /// `idle|working`. So read the status first: `idle` sends with
    /// `--if idle` (hc re-checks atomically); `done` sends without `--if`.
    /// Race: a `done` terminal can start a turn between our `get` and the
    /// send. hc send still waits for a person's unfinished draft and won't
    /// type into a blocked terminal without `--force`, which narrows it.
    /// A send that times out may already have typed the text.
    async fn send_inner(&self, t: &str, text: &str) -> Result<SendOutcome, HcError> {
        let args: &[&str] = match self.get_inner(t).await?.and_then(|i| i.status).as_deref() {
            Some("idle") => &["send", "--if", "idle", t, "--", text],
            Some("done") => &["send", t, "--", text],
            _ => return Ok(SendOutcome::NotIdle),
        };
        let f = self.exec(args, &[], self.call_timeout).await?;
        match f.code {
            Some(0) => Ok(SendOutcome::Sent),
            Some(EXIT_STATUS_MISMATCH) => Ok(SendOutcome::NotIdle),
            _ if f.stdout.contains("status_mismatch") || f.stderr.contains("status_mismatch") => {
                Ok(SendOutcome::NotIdle)
            }
            c => Err(HcError::Exit(c)),
        }
    }

    async fn run_inner(&self, spec: RunSpec) -> Result<String, HcError> {
        let cwd = spec.cwd.to_string_lossy().into_owned();
        let labels: Vec<String> = spec
            .labels
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let mut args: Vec<&str> = vec![
            "run",
            "--bg",
            "--json",
            "--name",
            &spec.name,
            "--cwd",
            &cwd,
            "--no-parent",
            "--outlive-parent",
        ];
        for l in &labels {
            args.push("--label");
            args.push(l);
        }
        args.push("--");
        args.extend(spec.argv.iter().map(String::as_str));
        let f = self.exec(&args, &spec.env, self.call_timeout).await?;
        if f.code != Some(0) {
            return Err(HcError::Exit(f.code));
        }
        let v: Value = serde_json::from_str(&f.stdout).map_err(|_| HcError::BadOutput)?;
        v.get("address")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(HcError::BadOutput)
    }

    async fn events_inner(&self) -> Result<mpsc::Receiver<String>, HcError> {
        let mut child = Command::new(&self.path)
            .args(["events", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| HcError::Spawn(e.kind().to_string()))?;
        let stdout = child.stdout.take().ok_or(HcError::BadOutput)?;
        let (tx, rx) = mpsc::channel(256);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let n = tokio::select! {
                    // Receiver gone: return, and dropping `child` kills hc.
                    _ = tx.closed() => return,
                    n = reader.read_until(b'\n', &mut buf) => n,
                };
                if !matches!(n, Ok(n) if n > 0) {
                    break;
                }
                // A non-UTF-8 line is skipped, not fatal.
                let Ok(line) = std::str::from_utf8(&buf) else {
                    continue;
                };
                for addr in parse_events_line(line) {
                    if tx.send(addr).await.is_err() {
                        return;
                    }
                }
            }
            // Stream over: close the channel, then reap the child.
            drop(tx);
            let _ = child.wait().await;
        });
        Ok(rx)
    }
}

fn logged<T>(t: &str, what: &str, r: Result<T, HcError>) -> Result<T, HcError> {
    if let Err(e) = &r {
        tracing::warn!(terminal = t, op = what, error = e.kind(), "hc call failed");
    }
    r
}

impl Herdr for HcCli {
    fn get(&self, t: &str) -> BoxFut<'_, Result<Option<TerminalInfo>, HcError>> {
        let t = t.to_owned();
        Box::pin(async move { logged(&t, "get", self.get_inner(&t).await) })
    }

    fn send_if_idle(&self, t: &str, text: &str) -> BoxFut<'_, Result<SendOutcome, HcError>> {
        let (t, text) = (t.to_owned(), text.to_owned());
        Box::pin(async move { logged(&t, "send", self.send_inner(&t, &text).await) })
    }

    fn run(&self, spec: RunSpec) -> BoxFut<'_, Result<String, HcError>> {
        Box::pin(async move { logged("-", "run", self.run_inner(spec).await) })
    }

    fn events(&self) -> BoxFut<'_, Result<mpsc::Receiver<String>, HcError>> {
        Box::pin(async move { logged("-", "events", self.events_inner().await) })
    }
}

#[derive(Default)]
struct FakeState {
    terminals: HashMap<String, TerminalInfo>,
    fail_get: bool,
    not_idle: bool,
    hang: bool,
    timeout_sends: bool,
    fail_run: bool,
    hang_gets: bool,
    hang_runs: bool,
    sends: Vec<(String, String)>,
    runs: Vec<RunSpec>,
    subscribers: Vec<mpsc::Sender<String>>,
}

/// An in-memory [`Herdr`] for tests.
#[derive(Default)]
pub struct FakeHerdr {
    state: Mutex<FakeState>,
}

impl FakeHerdr {
    pub fn new() -> Self {
        Self::default()
    }

    fn st(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Set (or with `None`, remove) a terminal.
    pub fn set(&self, addr: &str, info: Option<TerminalInfo>) {
        let mut s = self.st();
        match info {
            Some(i) => s.terminals.insert(addr.to_owned(), i),
            None => s.terminals.remove(addr),
        };
    }

    pub fn fail_get(&self, fail: bool) {
        self.st().fail_get = fail;
    }

    /// While set, `send_if_idle` answers `NotIdle` (and still logs the call).
    pub fn set_not_idle(&self, not_idle: bool) {
        self.st().not_idle = not_idle;
    }

    /// While set, `send_if_idle` records the call and then never completes.
    pub fn hang_sends(&self, hang: bool) {
        self.st().hang = hang;
    }

    /// While set, `send_if_idle` records the call and then fails with
    /// `HcError::Timeout` (the text may or may not have been typed).
    pub fn timeout_sends(&self, timeout: bool) {
        self.st().timeout_sends = timeout;
    }

    /// While set, `run` records the call and then fails with
    /// `HcError::Timeout` (hc may have created the terminal anyway).
    pub fn fail_run(&self, fail: bool) {
        self.st().fail_run = fail;
    }

    /// While set, `get` waits (polling) until it is cleared again.
    pub fn hang_gets(&self, hang: bool) {
        self.st().hang_gets = hang;
    }

    /// While set, `run` records the call and then waits (polling) until it is
    /// cleared again; it then succeeds.
    pub fn hang_runs(&self, hang: bool) {
        self.st().hang_runs = hang;
    }

    /// Every `send_if_idle` call so far: (terminal, text).
    pub fn sends(&self) -> Vec<(String, String)> {
        self.st().sends.clone()
    }

    pub fn runs(&self) -> Vec<RunSpec> {
        self.st().runs.clone()
    }

    /// Push an event for `addr` to every `events()` receiver.
    pub fn emit(&self, addr: &str) {
        let mut s = self.st();
        s.subscribers
            .retain(|tx| tx.try_send(addr.to_owned()).is_ok() || !tx.is_closed());
    }
}

impl Herdr for FakeHerdr {
    fn get(&self, t: &str) -> BoxFut<'_, Result<Option<TerminalInfo>, HcError>> {
        let t = t.to_owned();
        Box::pin(async move {
            while self.st().hang_gets {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let s = self.st();
            if s.fail_get {
                Err(HcError::Exit(Some(1)))
            } else {
                Ok(s.terminals.get(&t).cloned())
            }
        })
    }

    /// Like [`HcCli`]: `Sent` only when the terminal's status is `idle` or
    /// `done` (and `set_not_idle` is off).
    fn send_if_idle(&self, t: &str, text: &str) -> BoxFut<'_, Result<SendOutcome, HcError>> {
        let mut s = self.st();
        s.sends.push((t.to_owned(), text.to_owned()));
        let idle = s
            .terminals
            .get(t)
            .and_then(|i| i.status.as_deref())
            .is_some_and(|st| matches!(st, "idle" | "done"));
        let r = if s.not_idle || !idle {
            SendOutcome::NotIdle
        } else {
            SendOutcome::Sent
        };
        let (hang, timeout) = (s.hang, s.timeout_sends);
        Box::pin(async move {
            if hang {
                std::future::pending::<()>().await;
            }
            if timeout {
                return Err(HcError::Timeout);
            }
            Ok(r)
        })
    }

    fn run(&self, spec: RunSpec) -> BoxFut<'_, Result<String, HcError>> {
        let mut s = self.st();
        s.runs.push(spec);
        if s.fail_run {
            return Box::pin(async { Err(HcError::Timeout) });
        }
        let addr = format!("t{}", s.runs.len());
        let info = TerminalInfo {
            address: addr.clone(),
            state: "live".into(),
            ..Default::default()
        };
        s.terminals.insert(addr.clone(), info);
        drop(s);
        Box::pin(async move {
            while self.st().hang_runs {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            Ok(addr)
        })
    }

    fn events(&self) -> BoxFut<'_, Result<mpsc::Receiver<String>, HcError>> {
        let (tx, rx) = mpsc::channel(64);
        self.st().subscribers.push(tx);
        Box::pin(async move { Ok(rx) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GET: &str = r#"{"address":"t1r","argv":["claude"],"labels":{"herdr.space":"sp1","herdr.tab":"tb1","where":"tuido / 4"},"name":null,"state":"live","status":{"state":"working"},"title":"x"}"#;

    #[test]
    fn parse_get_json_reads_labels_and_status() {
        let t = parse_get_json(GET).unwrap();
        assert_eq!(t.address, "t1r");
        assert_eq!(t.state, "live");
        assert_eq!(t.status.as_deref(), Some("working"));
        assert_eq!(t.space.as_deref(), Some("sp1"));
        assert_eq!(t.tab.as_deref(), Some("tb1"));
        assert_eq!(t.r#where.as_deref(), Some("tuido / 4"));
        assert_eq!(t.stored_state(), "working");
    }

    #[test]
    fn parse_get_json_null_status() {
        let t = parse_get_json(r#"{"address":"t2","labels":{},"state":"finished","status":null}"#)
            .unwrap();
        assert_eq!(t.status, None);
        assert_eq!(t.space, None);
        assert_eq!(t.stored_state(), "finished");
        assert!(parse_get_json("nope").is_err());
        assert!(parse_get_json(r#"{"labels":{}}"#).is_err());
    }

    #[test]
    fn parse_events_snapshot_line() {
        let l =
            r#"{"channel":null,"seq":1,"terminals":[{"address":"t1"},{"address":"t2r"},{"x":1}]}"#;
        assert_eq!(parse_events_line(l), ["t1", "t2r"]);
    }

    #[test]
    fn parse_events_event_line() {
        let l = r#"{"jsonrpc":"2.0","method":"event","params":{"seq":3,"terminal":"t29","type":"foreground"}}"#;
        assert_eq!(parse_events_line(l), ["t29"]);
    }

    #[test]
    fn parse_events_ignores_garbage() {
        assert!(parse_events_line("").is_empty());
        assert!(parse_events_line("not json").is_empty());
        assert!(parse_events_line(r#"{"method":"other","params":{"terminal":"t1"}}"#).is_empty());
        assert!(parse_events_line(r#"{"method":"event","params":{}}"#).is_empty());
    }

    #[tokio::test]
    async fn detect_disabled_by_config() {
        let cfg = HcConfig {
            enabled: Some(false),
            path: None,
        };
        assert!(HcCli::detect(&cfg).await.is_none());
    }

    #[tokio::test]
    async fn detect_none_for_missing_binary() {
        let cfg = HcConfig {
            enabled: None,
            path: Some("/nonexistent/hc".into()),
        };
        assert!(HcCli::detect(&cfg).await.is_none());
    }

    fn fake_hc(dir: &std::path::Path, body: &str) -> PathBuf {
        let p = dir.join("hc");
        tuido_core::test_util::write_executable(&p, format!("#!/bin/sh\n{body}\n"));
        p
    }

    #[tokio::test]
    async fn cli_maps_exit_codes_with_a_fake_binary() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_hc(
            d.path(),
            r#"case "$1" in
server) exit 0;;
get) if [ "$2" = gone ]; then echo '{"error":{"kind":"not_found"}}' >&2; exit 3; fi
     echo '{"address":"t9","state":"live","status":{"state":"idle"},"labels":{}}';;
send) if [ "$4" = busy ]; then exit 10; fi; exit 0;;
run) echo '{"address":"t7"}';;
esac"#,
        );
        let cfg = HcConfig {
            enabled: None,
            path: Some(p),
        };
        let cli = HcCli::detect(&cfg).await.unwrap();
        assert_eq!(cli.get("t9").await.unwrap().unwrap().address, "t9");
        assert!(cli.get("gone").await.unwrap().is_none());
        assert_eq!(
            cli.send_if_idle("ok", "tuido: x").await.unwrap(),
            SendOutcome::Sent
        );
        assert_eq!(
            cli.send_if_idle("busy", "tuido: x").await.unwrap(),
            SendOutcome::NotIdle
        );
        let a = cli
            .run(RunSpec {
                name: "n".into(),
                cwd: "/".into(),
                argv: vec!["x".into()],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(a, "t7");
    }

    #[tokio::test]
    async fn get_missing_only_on_exit_3_or_not_found_kind() {
        let d = tempfile::tempdir().unwrap();
        let p = fake_hc(
            d.path(),
            r#"case "$1" in
server) exit 0;;
get) case "$2" in
     kind) echo '{"error":{"kind":"not_found","message":"no such terminal"}}' >&2; exit 1;;
     text) echo 'error: server not_found_socket unreachable' >&2; exit 1;;
     other) echo '{"error":{"kind":"io","message":"not_found"}}' >&2; exit 1;;
     esac;;
esac"#,
        );
        let cli = HcCli::detect(&HcConfig {
            enabled: None,
            path: Some(p),
        })
        .await
        .unwrap();
        assert!(cli.get("kind").await.unwrap().is_none());
        assert!(matches!(cli.get("text").await, Err(HcError::Exit(Some(1)))));
        assert!(matches!(
            cli.get("other").await,
            Err(HcError::Exit(Some(1)))
        ));
    }

    #[tokio::test]
    async fn send_if_idle_checks_status_first() {
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("log");
        let p = fake_hc(
            d.path(),
            &format!(
                r#"case "$1" in
server) exit 0;;
get) echo "{{\"address\":\"$2\",\"state\":\"live\",\"status\":{{\"state\":\"$2\"}},\"labels\":{{}}}}";;
send) echo "$*" >> {log:?}; exit 0;;
esac"#
            ),
        );
        let cfg = HcConfig {
            enabled: None,
            path: Some(p),
        };
        let cli = HcCli::detect(&cfg).await.unwrap();
        for (t, want) in [
            ("idle", SendOutcome::Sent),
            ("done", SendOutcome::Sent),
            ("working", SendOutcome::NotIdle),
            ("blocked", SendOutcome::NotIdle),
        ] {
            assert_eq!(cli.send_if_idle(t, "tuido: x").await.unwrap(), want, "{t}");
        }
        let sent = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            sent.lines().collect::<Vec<_>>(),
            ["send --if idle idle -- tuido: x", "send done -- tuido: x"]
        );
    }

    #[tokio::test]
    async fn fake_send_follows_status() {
        let f = FakeHerdr::new();
        for (t, st) in [("i", "idle"), ("d", "done"), ("w", "working")] {
            f.set(
                t,
                Some(TerminalInfo {
                    address: t.into(),
                    state: "live".into(),
                    status: Some(st.into()),
                    ..Default::default()
                }),
            );
        }
        assert_eq!(f.send_if_idle("i", "x").await.unwrap(), SendOutcome::Sent);
        assert_eq!(f.send_if_idle("d", "x").await.unwrap(), SendOutcome::Sent);
        assert_eq!(
            f.send_if_idle("w", "x").await.unwrap(),
            SendOutcome::NotIdle
        );
        assert_eq!(
            f.send_if_idle("nope", "x").await.unwrap(),
            SendOutcome::NotIdle
        );
        assert_eq!(f.sends().len(), 4);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn events_child_is_killed_when_receiver_dropped() {
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("pid");
        let p = fake_hc(
            d.path(),
            &format!(
                r#"case "$1" in
server) exit 0;;
events) echo $$ > {pf}; echo '{{"terminals":[{{"address":"t1"}}]}}'; exec sleep 60;;
esac"#,
                pf = pidfile.display()
            ),
        );
        let cli = HcCli::detect(&HcConfig {
            enabled: None,
            path: Some(p),
        })
        .await
        .unwrap();
        let mut rx = cli.events().await.unwrap();
        assert_eq!(rx.recv().await.as_deref(), Some("t1"));
        let pid = std::fs::read_to_string(&pidfile).unwrap().trim().to_owned();
        assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
        drop(rx);
        let proc = format!("/proc/{pid}");
        let mut gone = false;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if !std::path::Path::new(&proc).exists() {
                gone = true;
                break;
            }
        }
        assert!(gone, "hc events child outlived its receiver");
    }

    #[tokio::test]
    async fn call_timeout_errors_and_kills_the_child() {
        let d = tempfile::tempdir().unwrap();
        let pidfile = d.path().join("pid");
        let p = fake_hc(
            d.path(),
            &format!(
                r#"case "$1" in
server) exit 0;;
get) echo $$ > {pf}; exec sleep 60;;
esac"#,
                pf = pidfile.display()
            ),
        );
        let mut cli = HcCli::detect(&HcConfig {
            enabled: None,
            path: Some(p),
        })
        .await
        .unwrap();
        cli.call_timeout = Duration::from_millis(300);
        let e = cli.get("t1").await.unwrap_err();
        assert!(matches!(e, HcError::Timeout));
        #[cfg(target_os = "linux")]
        {
            // Under load the shell may write the pidfile late; wait for it.
            // Never written at all means the child was killed before it got
            // there, which is no leak.
            let mut pid = None;
            for _ in 0..100 {
                if let Ok(s) = std::fs::read_to_string(&pidfile)
                    && !s.trim().is_empty()
                {
                    pid = Some(s.trim().to_owned());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let Some(pid) = pid else { return };
            let proc = format!("/proc/{pid}");
            let mut gone = false;
            for _ in 0..20 {
                if !std::path::Path::new(&proc).exists() {
                    gone = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(gone, "timed-out hc child leaked");
        }
    }

    #[tokio::test]
    async fn fake_run_registers_a_live_terminal() {
        let f = FakeHerdr::new();
        let a = f
            .run(RunSpec {
                name: "n".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(f.get(&a).await.unwrap().unwrap().state, "live");
    }

    #[tokio::test]
    async fn fake_herdr_records_and_emits() {
        let f = FakeHerdr::new();
        let mut rx = f.events().await.unwrap();
        f.emit("t1");
        assert_eq!(rx.recv().await.as_deref(), Some("t1"));
        f.set_not_idle(true);
        assert_eq!(
            f.send_if_idle("t1", "tuido: a").await.unwrap(),
            SendOutcome::NotIdle
        );
        assert_eq!(f.sends().len(), 1);
        f.fail_get(true);
        assert!(f.get("t1").await.is_err());
    }
}
