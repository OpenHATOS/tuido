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
            "add_blocker",
            "add_todo",
            "delete_todo",
            "get_activity",
            "get_notes",
            "get_todo",
            "list_todos",
            "move_todo",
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
