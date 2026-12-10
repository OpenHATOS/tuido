use std::process::Command;

fn tuido() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tuido"))
}

#[test]
fn init_creates_home() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    let out = tuido()
        .arg("init")
        .env("TUIDO_HOME", &home)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let config = home.join("config.toml");
    assert!(config.exists());
    assert!(String::from_utf8_lossy(&out.stdout).contains(&config.display().to_string()));
}

#[test]
fn ls_fails_cleanly_without_service() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[service]\npath = \"/nonexistent/tuido-service\"\n",
    )
    .unwrap();
    let out = tuido()
        .arg("ls")
        .env("TUIDO_HOME", &home)
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("tuido:"), "{err}");
    assert!(err.contains("service unavailable"), "{err}");
    assert!(!err.contains("panicked"), "{err}");
}

/// The real `tuido-service`, next to the `tuido` binary. `cargo test -p
/// tuido-cli` doesn't build other packages' binaries, so build it if needed.
fn service_bin() -> std::path::PathBuf {
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_tuido")).with_file_name("tuido-service");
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

/// Stops the auto-started service even if the test fails.
struct Home {
    tmp: tempfile::TempDir,
}

impl Home {
    fn new() -> Home {
        Home::new_with("")
    }

    /// `extra_config` is appended to the config (e.g. an `[otel]` table).
    fn new_with(extra_config: &str) -> Home {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("h");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "[service]\npath = {:?}\n[hc]\nenabled = false\n{extra_config}",
                service_bin().display().to_string()
            ),
        )
        .unwrap();
        Home { tmp }
    }

    fn run(&self, args: &[&str], stdin: Option<&str>) -> std::process::Output {
        self.run_env(args, stdin, &[])
    }

    fn run_env(
        &self,
        args: &[&str],
        stdin: Option<&str>,
        env: &[(&str, &std::path::Path)],
    ) -> std::process::Output {
        use std::io::Write;
        let mut child = tuido()
            .args(args)
            .envs(env.iter().copied())
            .env("TUIDO_HOME", self.tmp.path().join("h"))
            .current_dir(self.tmp.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut pipe = child.stdin.take().unwrap();
        if let Some(text) = stdin {
            pipe.write_all(text.as_bytes()).unwrap();
        }
        drop(pipe);
        child.wait_with_output().unwrap()
    }

    fn ok(&self, args: &[&str], stdin: Option<&str>) -> String {
        let out = self.run(args, stdin);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

impl Home {
    /// SIGTERM the auto-started service and wait for it to exit (so it
    /// flushes its telemetry).
    fn stop_service(&self) {
        let lock = self.tmp.path().join("h").join("serve.lock");
        let Ok(pid) = std::fs::read_to_string(lock) else {
            return;
        };
        let pid = pid.trim();
        if pid.is_empty() {
            return;
        }
        let _ = Command::new("kill").args(["-TERM", pid]).status();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::path::Path::new("/proc").join(pid).exists() {
            assert!(std::time::Instant::now() < deadline, "service did not exit");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let lock = self.tmp.path().join("h").join("serve.lock");
        if let Ok(pid) = std::fs::read_to_string(lock)
            && !pid.trim().is_empty()
        {
            let _ = Command::new("kill").args(["-TERM", pid.trim()]).status();
        }
    }
}

/// `added <short id>  <title>` → short id.
fn added_id(out: &str) -> String {
    out.split_whitespace().nth(1).unwrap().to_string()
}

#[test]
fn block_search_describe_end_to_end() {
    let h = Home::new();
    let oauth = added_id(&h.ok(&["add", "OAuth callback"], None));
    let secret = added_id(&h.ok(&["add", "Get secret", "--blocks", &oauth], None));
    let ls = h.ok(&["ls"], None);
    assert!(ls.contains("[!] OAuth callback"), "{ls}");
    assert!(ls.contains("waiting on: Get secret"), "{ls}");
    let done = h.run(&["done", &oauth], None);
    assert!(!done.status.success());
    assert!(String::from_utf8_lossy(&done.stderr).contains("blocked by:"));
    h.ok(&["describe", &secret], Some("rotate keys"));
    let found = h.ok(&["search", "rotate"], None);
    assert!(found.contains("Get secret"), "{found}");
    let show = h.ok(&["show", &secret], None);
    assert!(show.contains("rotate keys"), "{show}");
    assert!(show.contains("blocks:"), "{show}");
}

#[test]
fn notes_edit_then_print() {
    let h = Home::new();
    let script = h.tmp.path().join("editor.sh");
    tuido_core::test_util::write_executable(&script, b"#!/bin/sh\nprintf 'idea one\\n' > \"$1\"\n");
    let out = h.run_env(&["notes", "edit"], None, &[("EDITOR", &script)]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("notes saved"));
    assert_eq!(h.ok(&["notes"], None), "idea one\n");
}

#[test]
fn describe_that_cannot_be_saved_keeps_the_text_in_a_private_file() {
    use std::os::unix::fs::PermissionsExt;
    let h = Home::new();
    let id = added_id(&h.ok(&["add", "Write docs"], None));
    // Too long for a description, so the service refuses it.
    let text = "x".repeat(64 * 1024 + 1);
    let tmpdir = h.tmp.path().join("tmp");
    std::fs::create_dir_all(&tmpdir).unwrap();
    let out = h.run_env(
        &["describe", &id],
        Some(&text),
        &[("TMPDIR", tmpdir.as_path())],
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    let path = err
        .split("your text is saved in ")
        .nth(1)
        .unwrap_or_else(|| panic!("no path in {err}"))
        .trim();
    assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    let mode = std::fs::metadata(path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

fn otel_config(endpoint: &str) -> String {
    format!("[otel]\nendpoint = \"{endpoint}\"\n")
}

#[test]
fn cli_command_and_service_request_share_a_trace() {
    use tuido_core::telemetry::test_support::FakeCollector;
    let c = FakeCollector::start();
    let h = Home::new_with(&otel_config(&c.endpoint()));
    let out = h.run(&["add", "Cli secret 8e2"], None);
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    h.stop_service();

    let spans = c.spans();
    let cmd = spans
        .iter()
        .find(|s| s.name == "tuido add" && s.service == "tuido")
        .unwrap_or_else(|| panic!("{spans:?}"));
    let svc = spans
        .iter()
        .find(|s| s.name == "AddTodo" && s.service == "tuido-service")
        .unwrap_or_else(|| panic!("{spans:?}"));
    assert_eq!(svc.trace_id, cmd.trace_id);
    assert!(
        spans.iter().any(|s| s.service == "tuido"
            && s.trace_id == cmd.trace_id
            && s.span_id == svc.parent_span_id),
        "{spans:?}"
    );
    assert!(
        cmd.attributes
            .iter()
            .any(|(k, v)| k == "command" && v == "add"),
        "{cmd:?}"
    );
    assert!(!c.any_body_contains("Cli secret 8e2"));
}

#[test]
fn cli_with_stalled_collector_is_silent_and_quick() {
    use tuido_core::telemetry::test_support::FakeCollector;
    let c = FakeCollector::stalled();
    let h = Home::new_with(&otel_config(&c.endpoint()));
    let start = std::time::Instant::now();
    let out = h.run(&["ls"], None);
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
}

/// The list key the CLI resolves for a process run in `h`'s temp dir.
fn cli_key(h: &Home) -> tuido_core::model::ListKey {
    tuido_core::context::resolve(h.tmp.path())
}

fn register(h: &Home, agent_id: &str, terminal: Option<&str>) {
    use tuido_core::client::ServiceClient;
    use tuido_core::protocol::Request;
    let paths = tuido_core::paths::Paths::from_home(h.tmp.path().join("h"));
    let key = cli_key(h);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let mut c = ServiceClient::connect(&paths).await.unwrap();
        c.call_as(
            "agent:test",
            Some(agent_id),
            Request::RegisterAgent {
                agent_id: agent_id.into(),
                key,
                pid: std::process::id(),
                host_pid: std::process::id(),
                hc_terminal: terminal.map(Into::into),
                idea_batch: None,
            },
        )
        .await
        .unwrap();
    });
}

#[test]
fn agents_lists_none_then_one() {
    let h = Home::new();
    assert_eq!(h.ok(&["agents"], None).trim(), "no agents");
    register(&h, "agent-one", None);
    let out = h.ok(&["agents"], None);
    assert!(out.contains("agent:test"), "{out}");
    assert!(out.contains("seen "), "{out}");
    assert!(out.contains(" ago"), "{out}");
}

#[test]
fn unclaim_by_short_id() {
    use tuido_core::client::ServiceClient;
    use tuido_core::protocol::{Request, Response};
    let h = Home::new();
    let id = added_id(&h.ok(&["add", "Claimed thing"], None));
    register(&h, "agent-one", None);
    let paths = tuido_core::paths::Paths::from_home(h.tmp.path().join("h"));
    let key = cli_key(&h);
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let mut c = ServiceClient::connect(&paths).await.unwrap();
        let list = match c
            .call("user", Request::GetList { key: key.clone() })
            .await
            .unwrap()
        {
            Response::List { todos, .. } => todos,
            other => panic!("{other:?}"),
        };
        let full = list
            .iter()
            .find(|t| t.id.ends_with(&id))
            .unwrap()
            .id
            .clone();
        c.call_as(
            "agent:test",
            Some("agent-one"),
            Request::UpdateTodo {
                key,
                id: full,
                title: None,
                note: None,
                status: Some(tuido_core::model::Status::InProgress),
                url: None,
                description: None,
            },
        )
        .await
        .unwrap();
    });
    let ls = h.ok(&["ls"], None);
    assert!(ls.contains("⚑ agent:test"), "{ls}");
    let out = h.ok(&["unclaim", &id], None);
    assert!(out.contains("unclaimed"), "{out}");
    assert!(!h.ok(&["ls"], None).contains('⚑'));
    let out = h.ok(&["unclaim", &id], None);
    assert_eq!(out.trim(), format!("not claimed: {id}"), "{out}");
}

#[test]
fn resources_define_acquire_release() {
    use tuido_core::client::ServiceClient;
    use tuido_core::protocol::{Request, Response};
    let h = Home::new();
    assert_eq!(h.ok(&["resources"], None).trim(), "no resources");
    let out = h.ok(
        &["resources", "define", "pi", "--description", "the Pi"],
        None,
    );
    assert!(out.contains("defined pi"), "{out}");
    let out = h.ok(
        &["resources", "acquire", "pi", "--purpose", "manual test"],
        None,
    );
    assert_eq!(out.trim(), "acquired pi", "{out}");
    // An agent queues behind the user.
    register(&h, "agent-one", None);
    let paths = tuido_core::paths::Paths::from_home(h.tmp.path().join("h"));
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let mut c = ServiceClient::connect(&paths).await.unwrap();
        let r = c
            .call_as(
                "agent:test",
                Some("agent-one"),
                Request::AcquireResource {
                    name: "pi".into(),
                    purpose: None,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(r.0, Response::Acquired { held: false, .. }),
            "{r:?}"
        );
    });
    let table = h.ok(&["resources"], None);
    assert!(table.contains("pi"), "{table}");
    assert!(table.contains("you: manual test"), "{table}");
    assert!(table.contains("1 queued"), "{table}");
    let out = h.ok(&["resources", "release", "pi"], None);
    assert_eq!(out.trim(), "released pi", "{out}");
    let table = h.ok(&["resources"], None);
    assert!(table.contains("agent:test"), "{table}");
    // Force-release the agent's hold by its label.
    let out = h.ok(
        &["resources", "release", "pi", "--holder", "agent:test"],
        None,
    );
    assert_eq!(out.trim(), "released pi from agent:test", "{out}");
    let bad = h.run(&["resources", "release", "pi", "--holder", "nobody"], None);
    assert!(!bad.status.success());
    let log = h.ok(&["resources", "log"], None);
    assert!(log.contains("was granted \"pi\""), "{log}");
    assert_eq!(h.ok(&["resources", "rm", "pi"], None).trim(), "deleted pi");
    assert_eq!(h.ok(&["resources"], None).trim(), "no resources");
}

#[test]
fn ideas_send_without_hc_errors() {
    let h = Home::new();
    let script = h.tmp.path().join("editor.sh");
    tuido_core::test_util::write_executable(&script, b"#!/bin/sh\nprintf 'idea one\\n' > \"$1\"\n");
    let out = h.run_env(&["ideas", "edit"], None, &[("EDITOR", &script)]);
    assert!(out.status.success());
    let out = h.run(&["ideas", "send"], None);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("tuido:"), "{err}");
    assert!(err.contains("sending ideas needs hc"), "{err}");
    // The draft is untouched, and `notes` is an alias.
    assert_eq!(h.ok(&["ideas"], None), "idea one\n");
    assert_eq!(h.ok(&["notes"], None), "idea one\n");
}

#[test]
fn ideas_history_empty() {
    let h = Home::new();
    assert_eq!(h.ok(&["ideas", "history"], None).trim(), "no past ideas");
    assert_eq!(
        h.ok(&["ideas", "history", "-n", "3"], None).trim(),
        "no past ideas"
    );
    let out = h.run(&["ideas", "cancel"], None);
    assert_eq!(out.status.code(), Some(1));
}
