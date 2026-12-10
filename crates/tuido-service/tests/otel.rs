//! OTLP export from the real service binary, against a fake collector.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tuido_core::model::{ListKey, Status};
use tuido_core::paths::Paths;
use tuido_core::protocol::{Envelope, Reply, ReplyBody, Request, Response};
use tuido_core::telemetry::test_support::FakeCollector;
use tuido_core::test_util::copy_executable;

/// On the target disk, not the tmpfs `/tmp` (the upgrade test copies the binary).
fn tempdir() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

/// A string no other test (or run) produces.
fn unique(tag: &str) -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        "{tag}-{nanos:x}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

fn otel_config(endpoint: &str) -> String {
    format!("[otel]\nendpoint = \"{endpoint}\"\nheaders = {{ \"x-api-key\" = \"k\" }}\n")
}

fn key() -> ListKey {
    ListKey {
        project: "/r/.git".into(),
        branch: Some("main".into()),
    }
}

fn add(title: &str) -> Request {
    Request::AddTodo {
        key: key(),
        parent_id: None,
        title: title.into(),
        note: None,
        url: None,
        description: None,
        blocks: None,
    }
}

/// One NDJSON connection to the service.
struct Conn {
    w: UnixStream,
    r: BufReader<UnixStream>,
    next_id: u64,
}

impl Conn {
    fn call(&mut self, req: Request) -> ReplyBody {
        self.next_id += 1;
        let env = Envelope {
            id: self.next_id,
            actor: "otel-test".into(),
            req,
            traceparent: None,
            agent: None,
        };
        let mut line = serde_json::to_string(&env).unwrap();
        line.push('\n');
        self.w.write_all(line.as_bytes()).unwrap();
        let mut reply = String::new();
        self.r.read_line(&mut reply).unwrap();
        let reply: Reply = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply.id, self.next_id);
        reply.body
    }

    fn add(&mut self, req: Request) -> String {
        match self.call(req) {
            ReplyBody::Ok(Response::Todo { todo }) => todo.id,
            other => panic!("{other:?}"),
        }
    }
}

/// A service process in a temp home, killed on drop.
struct Svc {
    tmp: tempfile::TempDir,
    paths: Paths,
    child: Child,
}

impl Svc {
    fn start(config: &str, env: &[(&str, &str)]) -> Svc {
        Svc::start_bin(
            tempdir(),
            Path::new(env!("CARGO_BIN_EXE_tuido-service")),
            config,
            env,
        )
    }

    fn start_bin(tmp: tempfile::TempDir, bin: &Path, config: &str, env: &[(&str, &str)]) -> Svc {
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        // Tests never run a real hc.
        fs::write(
            home.join("config.toml"),
            format!("{config}\n[hc]\nenabled = false\n"),
        )
        .unwrap();
        let paths = Paths::from_home(home.clone());
        let log = fs::File::create(tmp.path().join("svc.log")).unwrap();
        let mut cmd = Command::new(bin);
        cmd.env("TUIDO_HOME", &home)
            .env_remove("TUIDO_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().unwrap();
        let svc = Svc { tmp, paths, child };
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&svc.paths.socket).is_err() {
            assert!(
                Instant::now() < deadline,
                "service did not start:\n{}",
                svc.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
        svc
    }

    fn connect(&self) -> Conn {
        let w = UnixStream::connect(&self.paths.socket).unwrap();
        let r = BufReader::new(w.try_clone().unwrap());
        Conn { w, r, next_id: 0 }
    }

    fn log(&self) -> String {
        fs::read_to_string(self.tmp.path().join("svc.log")).unwrap_or_default()
    }

    /// SIGTERM, then wait for exit; panics after `within`.
    fn terminate(&mut self, within: Duration) {
        let st = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(st.success());
        let deadline = Instant::now() + within;
        loop {
            if self.child.try_wait().unwrap().is_some() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "service did not exit within {within:?}:\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Svc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const EXIT: Duration = Duration::from_secs(10);

#[test]
fn exports_spans_metrics_and_logs() {
    let c = FakeCollector::start();
    let mut svc = Svc::start(&otel_config(&c.endpoint()), &[]);
    let mut conn = svc.connect();
    assert!(matches!(
        conn.call(Request::Ping),
        ReplyBody::Ok(Response::Pong)
    ));
    conn.add(add(&unique("title")));
    assert!(matches!(
        conn.call(Request::GetList { key: key() }),
        ReplyBody::Ok(Response::List { .. })
    ));
    let mut sub = svc.connect();
    assert!(matches!(
        sub.call(Request::Subscribe { key: key() }),
        ReplyBody::Ok(Response::Subscribed)
    ));
    drop(sub);
    drop(conn);
    svc.terminate(EXIT);

    let spans = c.spans();
    for name in ["AddTodo", "GetList"] {
        assert!(
            spans
                .iter()
                .any(|s| s.name == name && s.service == "tuido-service"),
            "{name}: {spans:?}"
        );
    }
    let exports = c.exports();
    let paths: Vec<&str> = exports.iter().map(|e| e.path.as_str()).collect();
    for p in ["/v1/traces", "/v1/metrics", "/v1/logs"] {
        assert!(paths.contains(&p), "{p}: {paths:?}");
    }
    for needle in [
        "tuido.requests",
        "tuido.request.duration",
        "tuido.todos.changed",
        "tuido.connections",
        "tuido.subscribers",
        "tuido-service listening",
    ] {
        assert!(c.any_body_contains(needle), "{needle} not exported");
    }
    for e in &exports {
        assert!(
            e.headers.iter().any(|(k, v)| k == "x-api-key" && v == "k"),
            "{} {:?}",
            e.path,
            e.headers
        );
    }
}

#[test]
fn todo_text_never_exported() {
    let c = FakeCollector::start();
    let mut svc = Svc::start(&otel_config(&c.endpoint()), &[("TUIDO_LOG", "trace")]);
    let t = unique("title");
    let n = unique("note");
    let u = format!("https://example.com/{}", unique("url"));
    let d = unique("description");
    let b = unique("blocker");
    let q = unique("query");
    let notes = unique("notes");

    let mut conn = svc.connect();
    let first = conn.add(Request::AddTodo {
        key: key(),
        parent_id: None,
        title: t.clone(),
        note: Some(n.clone()),
        url: Some(u.clone()),
        description: Some(d.clone()),
        blocks: None,
    });
    conn.add(Request::AddTodo {
        key: key(),
        parent_id: None,
        title: b.clone(),
        note: None,
        url: None,
        description: None,
        blocks: Some(first.clone()),
    });
    let refused = conn.call(Request::UpdateTodo {
        key: key(),
        id: first,
        title: None,
        note: None,
        status: Some(Status::InProgress),
        url: None,
        description: None,
    });
    match refused {
        ReplyBody::Err(e) => assert!(e.message.contains(&b), "{e:?}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        conn.call(Request::Search {
            key: key(),
            query: q.clone(),
            all_lists: false,
            include_done: false,
            limit: None,
        }),
        ReplyBody::Ok(Response::SearchResults { .. })
    ));
    assert!(matches!(
        conn.call(Request::SetNotes {
            key: key(),
            body: notes.clone(),
        }),
        ReplyBody::Ok(Response::Notes { .. })
    ));
    drop(conn);
    svc.terminate(EXIT);

    // Not vacuous: the requests were exported.
    let spans = c.spans();
    assert!(spans.iter().any(|s| s.name == "UpdateTodo"), "{spans:?}");
    for s in [&t, &n, &u, &d, &b, &q, &notes] {
        assert!(!c.any_body_contains(s), "{s} was exported");
    }
}

#[test]
fn stalled_collector_does_not_block() {
    let c = FakeCollector::stalled();
    let mut svc = Svc::start(&otel_config(&c.endpoint()), &[]);
    let mut conn = svc.connect();
    for _ in 0..20 {
        let start = Instant::now();
        assert!(matches!(
            conn.call(Request::Ping),
            ReplyBody::Ok(Response::Pong)
        ));
        let took = start.elapsed();
        assert!(took < Duration::from_millis(200), "{took:?}");
    }
    drop(conn);
    svc.terminate(EXIT);
}

#[test]
fn export_errors_logged_once() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut svc = Svc::start(&otel_config(&format!("http://127.0.0.1:{port}")), &[]);
    let mut conn = svc.connect();
    for _ in 0..5 {
        conn.add(add(&unique("title")));
    }
    drop(conn);
    svc.terminate(EXIT);
    let log = svc.log();
    assert_eq!(
        log.lines().filter(|l| l.contains("opentelemetry")).count(),
        1,
        "{log}"
    );
}

#[test]
fn env_vars_do_not_enable_export() {
    let c = FakeCollector::start();
    let endpoint = c.endpoint();
    let mut svc = Svc::start(
        "",
        &[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint.as_str()),
            ("OTEL_TRACES_EXPORTER", "otlp"),
        ],
    );
    svc.connect().add(add(&unique("title")));
    svc.terminate(EXIT);
    assert!(c.exports().is_empty(), "{:?}", c.exports());
}

#[test]
fn upgrade_flushes_telemetry_before_exec() {
    let c = FakeCollector::start();
    let tmp = tempdir();
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let bin = bin_dir.join("tuido-service");
    let built = Path::new(env!("CARGO_BIN_EXE_tuido-service"));
    copy_executable(built, &bin);
    let config = format!(
        "[service]\nupgrade_check_secs = 1\n{}",
        otel_config(&c.endpoint())
    );
    let svc = Svc::start_bin(tmp, &bin, &config, &[]);

    let mut sub = svc.connect();
    assert!(matches!(
        sub.call(Request::Subscribe { key: key() }),
        ReplyBody::Ok(Response::Subscribed)
    ));
    svc.connect().add(add(&unique("title")));
    replace(&bin, built);

    // The old image announces the restart, then execs the new one.
    sub.w
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    sub.r
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    // Skip the AddTodo's TodoChanged.
    loop {
        let mut line = String::new();
        let n = sub.r.read_line(&mut line).unwrap();
        assert!(n > 0, "no Restarting event:\n{}", svc.log());
        if line.contains("Restarting") {
            break;
        }
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if pings(&svc.paths.socket) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "service did not come back:\n{}",
            svc.log()
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert!(svc.log().contains("upgrading: exec"), "{}", svc.log());
    assert!(
        c.wait_until(Duration::from_secs(3), |c| c
            .spans()
            .iter()
            .any(|s| s.name == "AddTodo")),
        "AddTodo span lost across exec: {:?}\n{}",
        c.spans(),
        svc.log()
    );
    // Drop kills the child.
}

/// Whether a fresh connection to `socket` answers `Ping` (never panics:
/// the socket may close mid-restart).
fn pings(socket: &Path) -> bool {
    let Ok(mut w) = UnixStream::connect(socket) else {
        return false;
    };
    let Ok(r) = w.try_clone() else { return false };
    let _ = w.set_read_timeout(Some(Duration::from_secs(2)));
    let env = Envelope {
        id: 1,
        actor: "otel-test".into(),
        req: Request::Ping,
        traceparent: None,
        agent: None,
    };
    let line = format!("{}\n", serde_json::to_string(&env).unwrap());
    if w.write_all(line.as_bytes()).is_err() {
        return false;
    }
    let mut reply = String::new();
    if BufReader::new(r).read_line(&mut reply).is_err() {
        return false;
    }
    matches!(
        serde_json::from_str::<Reply>(&reply),
        Ok(Reply {
            body: ReplyBody::Ok(Response::Pong),
            ..
        })
    )
}

/// Install a new binary the way an installer does: a sibling, renamed over.
fn replace(bin: &Path, from: &Path) {
    let new: PathBuf = bin.with_file_name(".new");
    copy_executable(from, &new);
    fs::rename(&new, bin).unwrap();
}

#[test]
fn daemon_with_invalid_otel_config_exits_1() {
    let tmp = tempdir();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.toml"),
        "[otel]\nendpoint = \"https://x\"\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_tuido-service"))
        .arg("--daemon")
        .env("TUIDO_HOME", &home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.starts_with("tuido-service: invalid [otel] config:"),
        "{err}"
    );
}
