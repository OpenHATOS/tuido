use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::Value;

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
