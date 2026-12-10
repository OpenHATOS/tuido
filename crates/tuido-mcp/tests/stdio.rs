use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::Value;
use tuido_core::telemetry::test_support::FakeCollector;

/// Drive `tuido-mcp` over stdio: handshake, list tools, call one tool. The
/// service binary is configured to a path that does not exist, so the tool
/// call must fail as a tool-level error rather than breaking the session.
#[test]
fn lists_tools_without_service() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[service]\npath = \"/nonexistent/tuido-service\"\n",
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_tuido-mcp"))
        .env("TUIDO_HOME", &home)
        .current_dir(tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let v: Value = serde_json::from_str(&line).expect("stdout must carry only JSON-RPC");
            if tx.send(v).is_err() {
                break;
            }
        }
    });
    let mut send = |v: &str| {
        stdin.write_all(v.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    };
    let wait_for = |id: u64| loop {
        let v = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for reply");
        if v["id"] == id {
            return v;
        }
    };

    send(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
    );
    let init = wait_for(1);
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("in_progress")
    );
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("blocks")
    );
    assert!(
        init["result"]["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("acquire_resource it")
    );
    send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    let list = wait_for(2);
    let mut names: Vec<String> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "acquire_resource",
            "add_blocker",
            "add_todo",
            "define_resource",
            "delete_todo",
            "get_activity",
            "get_notes",
            "get_todo",
            "list_agents",
            "list_resources",
            "list_todos",
            "move_todo",
            "release_resource",
            "remove_blocker",
            "search_todos",
            "update_todo"
        ]
    );

    send(
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"add_todo","arguments":{"title":"x"}}}"#,
    );
    let call = wait_for(3);
    assert_eq!(call["result"]["isError"], true, "{call}");
    let text = call["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("service unavailable"), "{text}");

    assert!(home.join("config.toml").exists());
    drop(send);
    let _ = child.kill();
    let _ = child.wait();
}

/// Run one failing `add_todo` through `tuido-mcp` with OTLP export on, then
/// close stdin and wait for a clean exit. `TUIDO_LOG` is set only when given.
fn export_run(c: &FakeCollector, title: &str, log: Option<&str>) {
    export_call(c, "add_todo", title, log);
}

fn export_run_tool(c: &FakeCollector, tool: &str, log: Option<&str>) {
    export_call(c, tool, "x", log);
}

fn export_call(c: &FakeCollector, tool: &str, title: &str, log: Option<&str>) {
    export_call_as(c, tool, title, log, None);
}

fn export_call_as(
    c: &FakeCollector,
    tool: &str,
    title: &str,
    log: Option<&str>,
    batch: Option<&str>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[service]\npath = \"/nonexistent/tuido-service\"\n[otel]\nendpoint = \"{}\"\n",
            c.endpoint()
        ),
    )
    .unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuido-mcp"));
    cmd.env("TUIDO_HOME", &home)
        .env_remove("TUIDO_LOG")
        .current_dir(tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(l) = log {
        cmd.env("TUIDO_LOG", l);
    }
    if let Some(b) = batch {
        cmd.env("TUIDO_IDEA_BATCH", b);
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let v: Value = serde_json::from_str(&line).expect("stdout must carry only JSON-RPC");
            if tx.send(v).is_err() {
                break;
            }
        }
    });
    let mut send = |v: &str| {
        stdin.write_all(v.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    };
    let wait_for = |id: u64| loop {
        let v = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for reply");
        if v["id"] == id {
            return v;
        }
    };
    send(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
    );
    wait_for(1);
    send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let call = serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": tool, "arguments": {"title": title}}
    });
    send(&call.to_string());
    let reply = wait_for(2);
    assert!(
        reply["result"]["isError"] == true || reply.get("error").is_some(),
        "{reply}"
    );

    drop(send);
    drop(stdin);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            assert!(st.success(), "{st:?}");
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("tuido-mcp did not exit after stdin closed");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn tool_calls_are_exported() {
    let c = FakeCollector::start();
    export_run(&c, "Mcp secret 41d", None);
    assert!(
        c.wait_until(Duration::from_secs(5), |c| c
            .spans()
            .iter()
            .any(|s| s.name == "add_todo")),
        "{:?}",
        c.spans()
    );
    let spans = c.spans();
    let span = spans.iter().find(|s| s.name == "add_todo").unwrap();
    assert_eq!(span.service, "tuido-mcp");
    assert!(
        span.attributes
            .iter()
            .any(|(k, v)| k == "outcome" && v == "error"),
        "{span:?}"
    );
    assert!(c.any_body_contains("tuido.mcp.tool_calls"));
    assert!(!c.any_body_contains("Mcp secret 41d"));
}

#[test]
fn trace_logging_never_exports_arguments() {
    let c = FakeCollector::start();
    export_run(&c, "Mcp secret 7be", Some("trace"));
    assert!(
        c.wait_until(Duration::from_secs(5), |c| c
            .spans()
            .iter()
            .any(|s| s.name == "add_todo")),
        "{:?}",
        c.spans()
    );
    assert!(!c.any_body_contains("Mcp secret 7be"));
}

#[test]
fn invalid_otel_config_is_a_prefixed_startup_error() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[otel]\nendpoint = \"https://x\"\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_tuido-mcp"))
        .env("TUIDO_HOME", &home)
        .current_dir(tmp.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.starts_with("tuido-mcp: invalid [otel] config:"),
        "{err}"
    );
}

#[test]
fn unknown_tool_names_are_not_exported() {
    let c = FakeCollector::start();
    export_run_tool(&c, "zz_unknown_tool_9f3", None);
    assert!(
        c.wait_until(Duration::from_secs(5), |c| c
            .spans()
            .iter()
            .any(|s| s.name == "unknown")),
        "{:?}",
        c.spans()
    );
    assert!(!c.any_body_contains("zz_unknown_tool_9f3"));
}

// ---- real service + real tuido-mcp processes ----

use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::Instant;
use tuido_core::client::ServiceClient;
use tuido_core::model::{Agent, ListKey};
use tuido_core::paths::Paths;
use tuido_core::protocol::{Request, Response};

/// The real `tuido-service`, next to `tuido-mcp`; built on demand because
/// `cargo test -p tuido-mcp` doesn't build other packages' binaries.
fn service_bin() -> PathBuf {
    let bin = Path::new(env!("CARGO_BIN_EXE_tuido-mcp")).with_file_name("tuido-service");
    if !bin.exists() {
        let ok = Command::new(env!("CARGO"))
            .args(["build", "-p", "tuido-service"])
            .status()
            .unwrap()
            .success();
        assert!(ok, "building tuido-service failed");
    }
    bin
}

/// A temp home with a config that never runs a real hc. Stops any service
/// started in it on drop.
struct Home {
    tmp: tempfile::TempDir,
    paths: Paths,
}

impl Home {
    fn new() -> Home {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(tmp.path().join("home"));
        std::fs::create_dir_all(&paths.home).unwrap();
        std::fs::write(
            &paths.config,
            format!(
                "[service]\npath = {:?}\n[hc]\nenabled = false\n",
                service_bin().display().to_string()
            ),
        )
        .unwrap();
        Home { tmp, paths }
    }

    fn workdir(&self) -> PathBuf {
        let d = self.tmp.path().join("work");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn start_service(&self) {
        let st = Command::new(service_bin())
            .arg("--daemon")
            .env("TUIDO_HOME", &self.paths.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "{st:?}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.paths.socket.metadata().is_err() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop_service(&self) {
        let pid = std::fs::read_to_string(&self.paths.lock).unwrap_or_default();
        let pid = pid.trim();
        if pid.parse::<u32>().is_ok() {
            let _ = Command::new("kill").args(["-TERM", pid]).status();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.paths.socket.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `ListAgents` for `key` over a fresh connection; empty if unreachable.
    fn agents(&self, key: &ListKey) -> Vec<Agent> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let Ok(mut c) = ServiceClient::connect(&self.paths).await else {
                return Vec::new();
            };
            match c
                .call(
                    "test",
                    Request::ListAgents {
                        key: key.clone(),
                        all: false,
                    },
                )
                .await
            {
                Ok(Response::Agents { agents }) => agents,
                _ => Vec::new(),
            }
        })
    }

    fn wait_agents(
        &self,
        key: &ListKey,
        within: Duration,
        want: impl Fn(&[Agent]) -> bool,
    ) -> bool {
        let deadline = Instant::now() + within;
        loop {
            if want(&self.agents(key)) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        self.stop_service();
    }
}

/// One live `tuido-mcp` child with its JSON-RPC pipes.
struct Mcp {
    init: Value,
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    rx: mpsc::Receiver<Value>,
    next_id: u64,
}

impl Mcp {
    fn spawn(home: &Home, terminal: &str, heartbeat_ms: Option<&str>) -> Mcp {
        Mcp::spawn_batch(home, terminal, heartbeat_ms, None)
    }

    /// Like `spawn`, with `TUIDO_IDEA_BATCH` set on the child (a helper).
    fn spawn_batch(
        home: &Home,
        terminal: &str,
        heartbeat_ms: Option<&str>,
        batch: Option<&str>,
    ) -> Mcp {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuido-mcp"));
        cmd.env("TUIDO_HOME", &home.paths.home)
            .env("HC_TERMINAL_ID", terminal)
            .env_remove("TUIDO_IDEA_BATCH")
            .env_remove("TUIDO_LOG")
            .current_dir(home.workdir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(ms) = heartbeat_ms {
            cmd.env("TUIDO_HEARTBEAT_MS", ms);
        }
        if let Some(b) = batch {
            cmd.env("TUIDO_IDEA_BATCH", b);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel::<Value>();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let v: Value =
                    serde_json::from_str(&line).expect("stdout must carry only JSON-RPC");
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        let mut m = Mcp {
            init: Value::Null,
            child,
            stdin,
            rx,
            next_id: 1,
        };
        m.raw(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#);
        m.init = m.wait_for(1);
        m.raw(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        m.next_id = 2;
        m
    }

    fn tool_names(&mut self) -> Vec<String> {
        let id = self.next_id;
        self.next_id += 1;
        self.raw(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/list"}}"#
        ));
        let list = self.wait_for(id);
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn instructions(&self) -> String {
        self.init["result"]["instructions"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    fn raw(&mut self, v: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(v.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn wait_for(&self, id: u64) -> Value {
        loop {
            let v = self
                .rx
                .recv_timeout(Duration::from_secs(10))
                .expect("timed out waiting for reply");
            if v["id"] == id {
                return v;
            }
        }
    }

    fn tool(&mut self, name: &str, args: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let call = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": args}
        });
        self.raw(&call.to_string());
        self.wait_for(id)
    }

    /// Close stdin and wait (bounded) for the process to exit.
    fn close(&mut self) {
        self.stdin = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.child.try_wait().unwrap().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!("tuido-mcp did not exit after stdin closed");
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn text_of(reply: &Value) -> String {
    reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The list key a child started in `home.workdir()` resolves to.
fn work_key(home: &Home) -> ListKey {
    tuido_core::context::resolve(&home.workdir())
}

#[test]
fn registers_and_deregisters_with_real_service() {
    let home = Home::new();
    let key = work_key(&home);
    let mut mcp = Mcp::spawn(&home, "t99", None);
    // The first tool call also starts the service.
    let reply = mcp.tool("list_agents", serde_json::json!({}));
    assert!(reply["result"]["isError"] != true, "{reply}");
    assert!(
        home.wait_agents(&key, Duration::from_secs(3), |a| a.len() == 1),
        "agent never registered"
    );
    let reply = mcp.tool("list_agents", serde_json::json!({}));
    let rows: Value = serde_json::from_str(&text_of(&reply)).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows[0]["you"], true, "{rows}");
    assert!(rows[0]["agent"].as_str().unwrap().contains("t99"), "{rows}");

    mcp.close();
    assert!(
        home.wait_agents(&key, Duration::from_secs(2), |a| a.is_empty()),
        "agent still listed after exit"
    );
}

#[test]
fn heartbeat_reregisters_when_unknown() {
    let home = Home::new();
    let key = work_key(&home);
    home.start_service();
    let mut mcp = Mcp::spawn(&home, "t98", Some("200"));
    assert!(
        home.wait_agents(&key, Duration::from_secs(3), |a| a.len() == 1),
        "agent never registered"
    );

    home.stop_service();
    for f in ["tuido.db", "tuido.db-wal", "tuido.db-shm"] {
        let _ = std::fs::remove_file(home.paths.home.join(f));
    }
    assert!(!home.paths.db.exists());
    home.start_service();
    assert!(
        home.wait_agents(&key, Duration::from_secs(1), |a| a.len() == 1),
        "agent did not re-register"
    );
    mcp.close();
}

#[test]
fn claim_conflict_between_two_mcp_processes() {
    let home = Home::new();
    let mut a = Mcp::spawn(&home, "ta", None);
    let mut b = Mcp::spawn(&home, "tb", None);
    let added = a.tool("add_todo", serde_json::json!({"title": "shared work"}));
    assert!(added["result"]["isError"] != true, "{added}");
    let v: Value = serde_json::from_str(&text_of(&added)).unwrap();
    let id = v["todo"]["id"].as_str().unwrap().to_string();
    let started = a.tool(
        "update_todo",
        serde_json::json!({"id": id, "status": "in_progress"}),
    );
    assert!(started["result"]["isError"] != true, "{started}");

    let refused = b.tool(
        "update_todo",
        serde_json::json!({"id": id, "status": "done"}),
    );
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(text_of(&refused).contains("claimed by"), "{refused}");
    a.close();
    b.close();
}

#[test]
fn heartbeat_keeps_the_actor_from_tool_calls() {
    let home = Home::new();
    let key = work_key(&home);
    let mut mcp = Mcp::spawn(&home, "t97", Some("100"));
    let reply = mcp.tool("list_agents", serde_json::json!({}));
    assert!(reply["result"]["isError"] != true, "{reply}");
    assert!(home.wait_agents(&key, Duration::from_secs(3), |a| a.len() == 1));
    // Let several heartbeats pass.
    std::thread::sleep(Duration::from_millis(600));
    let agents = home.agents(&key);
    assert_eq!(agents.len(), 1);
    assert!(agents[0].actor.starts_with("test:"), "{}", agents[0].actor);
    mcp.close();
}

#[test]
fn tool_call_recovers_when_the_service_forgot_the_agent() {
    let home = Home::new();
    let mut mcp = Mcp::spawn(&home, "t96", None);
    let first = mcp.tool("add_todo", serde_json::json!({"title": "one"}));
    assert!(first["result"]["isError"] != true, "{first}");
    home.stop_service();
    for f in ["tuido.db", "tuido.db-wal", "tuido.db-shm"] {
        let _ = std::fs::remove_file(home.paths.home.join(f));
    }
    home.start_service();
    let added = mcp.tool("add_todo", serde_json::json!({"title": "two"}));
    assert!(added["result"]["isError"] != true, "{added}");
    let v: Value = serde_json::from_str(&text_of(&added)).unwrap();
    let id = v["todo"]["id"].as_str().unwrap().to_string();
    let started = mcp.tool(
        "update_todo",
        serde_json::json!({"id": id, "status": "in_progress"}),
    );
    assert!(started["result"]["isError"] != true, "{started}");
    mcp.close();
}

fn last_text(reply: &Value) -> String {
    reply["result"]["content"]
        .as_array()
        .and_then(|c| c.last())
        .and_then(|c| c["text"].as_str())
        .unwrap_or_default()
        .to_string()
}

#[test]
fn acquire_queue_and_grant_between_two_mcp() {
    let home = Home::new();
    let mut a = Mcp::spawn(&home, "ta", None);
    let mut b = Mcp::spawn(&home, "tb", None);
    let defined = a.tool(
        "define_resource",
        serde_json::json!({"name": "pi", "description": "the Pi"}),
    );
    assert!(defined["result"]["isError"] != true, "{defined}");
    let got = a.tool(
        "acquire_resource",
        serde_json::json!({"name": "pi", "purpose": "running smoke tests"}),
    );
    assert!(got["result"]["isError"] != true, "{got}");
    let v: Value = serde_json::from_str(&text_of(&got)).unwrap();
    assert_eq!(v, serde_json::json!({"held": true}), "{got}");

    let queued = b.tool("acquire_resource", serde_json::json!({"name": "pi"}));
    assert!(queued["result"]["isError"] != true, "{queued}");
    let v: Value = serde_json::from_str(&text_of(&queued)).unwrap();
    assert_eq!(v["queued"], 1, "{queued}");
    let held_by = v["held_by"][0].as_str().unwrap();
    assert!(held_by.contains("ta"), "{held_by}");
    assert!(held_by.contains(": running smoke tests ("), "{held_by}");
    assert!(
        last_text(&queued).contains("you'll get a 'tuido:' notice when it's yours"),
        "{queued}"
    );

    let listed = b.tool("list_resources", serde_json::json!({}));
    let v: Value = serde_json::from_str(&text_of(&listed)).unwrap();
    assert_eq!(v["resources"][0]["name"], "pi", "{listed}");
    assert_eq!(v["resources"][0]["queue"].as_array().unwrap().len(), 1);

    let released = a.tool("release_resource", serde_json::json!({"name": "pi"}));
    assert!(released["result"]["isError"] != true, "{released}");
    // B's next successful reply carries the grant.
    let next = b.tool("list_resources", serde_json::json!({}));
    assert!(
        last_text(&next).ends_with("resource \"pi\" is yours now"),
        "{next}"
    );
    let v: Value = serde_json::from_str(&text_of(&next)).unwrap();
    assert!(
        v["resources"][0]["held_by"][0]
            .as_str()
            .unwrap()
            .contains("tb"),
        "{next}"
    );
    a.close();
    b.close();
}

#[test]
fn finish_ideas_listed_only_for_helper() {
    let home = Home::new();
    let mut plain = Mcp::spawn(&home, "ta", None);
    let mut helper = Mcp::spawn_batch(&home, "tb", None, Some("B-1"));
    assert!(!plain.tool_names().iter().any(|n| n == "finish_ideas"));
    let notes = "The user's draft ideas live in get_notes (read-only for you); a brainstorming agent turns them into tasks, so don't act on them directly unless the user asks.";
    let plain_text = plain.instructions();
    assert!(!plain_text.contains("You were started to brainstorm"));
    assert!(plain_text.contains(notes), "{plain_text}");
    for kept in ["in_progress", "claims it for you", "acquire_resource"] {
        assert!(plain_text.contains(kept), "{kept}");
    }
    // The helper plans: no start/finish, claim or resource guidance.
    let helper_text = helper.instructions();
    assert!(helper_text.contains(notes), "{helper_text}");
    assert!(helper_text.contains("get_activity and list_todos"));
    for dropped in [
        "in_progress",
        "claims it for you",
        "acquire_resource",
        "as soon as it is finished",
    ] {
        assert!(!helper_text.contains(dropped), "{dropped}: {helper_text}");
    }
    assert!(helper.tool_names().iter().any(|n| n == "finish_ideas"));
    assert!(
        helper
            .instructions()
            .contains("You were started to brainstorm the user's ideas")
    );
    // Still has every other tool.
    assert!(helper.tool_names().iter().any(|n| n == "add_todo"));
    // A non-helper can't call it at all.
    let r = plain.tool("finish_ideas", serde_json::json!({"summary": "x"}));
    assert!(
        r["result"]["isError"] == true || r.get("error").is_some(),
        "{r}"
    );
    // The batch is unknown to the service, so the helper's call is refused
    // as a tool error, not a protocol error.
    let r = helper.tool("finish_ideas", serde_json::json!({"summary": "x"}));
    assert_eq!(r["result"]["isError"], true, "{r}");
    plain.close();
    helper.close();
}

#[test]
fn finish_ideas_is_exported_by_name_only_for_a_helper() {
    let c = FakeCollector::start();
    export_call_as(&c, "finish_ideas", "Mcp secret 8aa", None, Some("B-1"));
    assert!(
        c.wait_until(Duration::from_secs(5), |c| c
            .spans()
            .iter()
            .any(|s| s.name == "finish_ideas")),
        "{:?}",
        c.spans()
    );
    assert!(!c.any_body_contains("Mcp secret 8aa"));
    // Without the batch the name is not a route: it collapses to `unknown`.
    let c = FakeCollector::start();
    export_call_as(&c, "finish_ideas", "x", None, None);
    assert!(
        c.wait_until(Duration::from_secs(5), |c| c
            .spans()
            .iter()
            .any(|s| s.name == "unknown")),
        "{:?}",
        c.spans()
    );
    assert!(!c.spans().iter().any(|s| s.name == "finish_ideas"));
}

#[test]
fn registration_uses_the_client_name_without_any_tool_call() {
    let home = Home::new();
    let key = work_key(&home);
    // The service is already up, so the first heartbeat tick registers at
    // once: the actor must still come from clientInfo, not `agent:`.
    home.start_service();
    let mut mcp = Mcp::spawn(&home, "t95", None);
    assert!(
        home.wait_agents(&key, Duration::from_secs(3), |a| {
            a.len() == 1 && a[0].actor.starts_with("test:")
        }),
        "actor was {:?}",
        home.agents(&key).first().map(|a| a.actor.clone())
    );
    mcp.close();
}

/// Item already fixed by plan D (`compact_todo`); this pins it end to end.
#[test]
fn write_tools_reply_with_the_compact_todo_only() {
    let home = Home::new();
    let mut mcp = Mcp::spawn(&home, "t94", None);
    let added = mcp.tool("add_todo", serde_json::json!({"title": "one", "note": "n"}));
    let v: Value = serde_json::from_str(&text_of(&added)).unwrap();
    let id = v["todo"]["id"].as_str().unwrap().to_string();
    let moved = mcp.tool("move_todo", serde_json::json!({"id": id}));
    let updated = mcp.tool(
        "update_todo",
        serde_json::json!({"id": id, "status": "in_progress"}),
    );
    for reply in [&added, &moved, &updated] {
        let v: Value = serde_json::from_str(&text_of(reply)).unwrap();
        for gone in ["list_id", "created_at", "updated_at", "created_by"] {
            assert!(v["todo"].get(gone).is_none(), "{gone} in {v}");
        }
        assert_eq!(v["todo"]["id"], id.as_str());
        assert!(v["todo"]["title"].is_string() && v["todo"]["status"].is_string());
    }
    mcp.close();
}

#[test]
fn get_todo_accepts_a_short_id() {
    let home = Home::new();
    let mut mcp = Mcp::spawn(&home, "t93", None);
    let added = mcp.tool("add_todo", serde_json::json!({"title": "findme"}));
    let v: Value = serde_json::from_str(&text_of(&added)).unwrap();
    let id = v["todo"]["id"].as_str().unwrap().to_string();
    let short = &id[id.len() - 8..];
    let got = mcp.tool("get_todo", serde_json::json!({"id": short}));
    assert!(got["result"]["isError"] != true, "{got}");
    let v: Value = serde_json::from_str(&text_of(&got)).unwrap();
    assert_eq!(v["todo"]["id"], id.as_str());
    let missing = mcp.tool("get_todo", serde_json::json!({"id": "zzzzzzzz"}));
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    mcp.close();
}
