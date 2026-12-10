use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tuido_core::client::ServiceClient;
use tuido_core::model::ListKey;
use tuido_core::paths::Paths;
use tuido_core::protocol::{ErrorCode, Event, Request, Response};
use tuido_service::ServiceError;
use tuido_service::server::{ServeOptions, Stop, acquire_lock, bind, serve};
use tuido_service::store::Store;

struct Running {
    _tmp: tempfile::TempDir,
    paths: Paths,
    _stop: tokio::sync::oneshot::Sender<()>,
}

async fn start() -> Running {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let store = Store::open(&paths.db).unwrap();
    let listener = bind(&paths.socket).await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        serve(listener, store, ServeOptions::default(), async {
            let _ = rx.await;
            Stop::Shutdown
        })
        .await
        .unwrap();
    });
    Running {
        _tmp: tmp,
        paths,
        _stop: tx,
    }
}

fn key(b: &str) -> ListKey {
    ListKey {
        project: "/r/.git".into(),
        branch: Some(b.into()),
    }
}

async fn raw(paths: &Paths, lines: &[&str]) -> Vec<String> {
    let s = UnixStream::connect(&paths.socket).await.unwrap();
    let (r, mut w) = s.into_split();
    let mut rd = BufReader::new(r).lines();
    let mut out = Vec::new();
    for l in lines {
        w.write_all(format!("{l}\n").as_bytes()).await.unwrap();
        out.push(rd.next_line().await.unwrap().unwrap());
    }
    out
}

#[tokio::test]
async fn ping_roundtrip() {
    let r = start().await;
    let out = raw(&r.paths, &[r#"{"id":1,"actor":"t","req":{"type":"Ping"}}"#]).await;
    assert_eq!(out, [r#"{"id":1,"ok":{"type":"Pong"}}"#]);
}

#[tokio::test]
async fn malformed_line_keeps_connection() {
    let r = start().await;
    let out = raw(
        &r.paths,
        &["nope", r#"{"id":5,"actor":"t","req":{"type":"Ping"}}"#],
    )
    .await;
    let first: serde_json::Value = serde_json::from_str(&out[0]).unwrap();
    assert_eq!(first["id"], 0);
    assert_eq!(first["err"]["code"], "invalid");
    assert_eq!(out[1], r#"{"id":5,"ok":{"type":"Pong"}}"#);
}

#[tokio::test]
async fn crud_over_client() {
    let r = start().await;
    let mut c = ServiceClient::connect(&r.paths).await.unwrap();
    let Response::Todo { todo } = c
        .call(
            "agent:1",
            Request::AddTodo {
                key: key("main"),
                parent_id: None,
                title: "a".into(),
                note: None,
                url: None,
                description: None,
                blocks: None,
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected Todo")
    };
    assert_eq!(todo.created_by, "agent:1");
    let Response::List { list, todos } = c
        .call("u", Request::GetList { key: key("main") })
        .await
        .unwrap()
    else {
        panic!("expected List")
    };
    assert!(list.is_some());
    assert_eq!(todos.len(), 1);
    let Response::Activity { entries } = c
        .call(
            "u",
            Request::GetActivity {
                key: key("main"),
                limit: None,
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected Activity")
    };
    assert_eq!(entries.len(), 1);
}

#[tokio::test]
async fn store_errors_map_to_codes() {
    let r = start().await;
    let mut c = ServiceClient::connect(&r.paths).await.unwrap();
    let err = c
        .call(
            "u",
            Request::DeleteTodo {
                key: key("main"),
                id: "nope".into(),
            },
        )
        .await
        .unwrap_err();
    match err {
        tuido_core::Error::Service(b) => assert_eq!(b.code, ErrorCode::NotFound),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn subscribers_get_only_their_list() {
    let r = start().await;
    let sub = ServiceClient::connect(&r.paths).await.unwrap();
    let mut events = sub.subscribe("tui", key("main")).await.unwrap();
    let mut c = ServiceClient::connect(&r.paths).await.unwrap();
    let add = |b: &str, t: &str| Request::AddTodo {
        key: key(b),
        parent_id: None,
        title: t.into(),
        note: None,
        url: None,
        description: None,
        blocks: None,
    };
    c.call("u", add("other", "elsewhere")).await.unwrap();
    c.call("u", add("main", "mine")).await.unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match ev {
        Event::TodoChanged { key: k, todo } => {
            assert_eq!(k, key("main"));
            assert_eq!(todo.title, "mine");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn bind_removes_stale_socket() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("tuido.sock");
    std::fs::write(&sock, "").unwrap();
    bind(&sock).await.unwrap();
}

#[tokio::test]
async fn bind_refuses_live_socket() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("tuido.sock");
    let _l = bind(&sock).await.unwrap();
    assert!(matches!(
        bind(&sock).await,
        Err(ServiceError::AlreadyRunning)
    ));
}

#[test]
fn second_lock_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("serve.lock");
    let _held = acquire_lock(&p).unwrap();
    assert!(matches!(
        acquire_lock(&p),
        Err(ServiceError::AlreadyRunning)
    ));
}

fn new_todo(b: &str, title: &str, blocks: Option<String>) -> Request {
    Request::AddTodo {
        key: key(b),
        parent_id: None,
        title: title.into(),
        note: None,
        url: None,
        description: None,
        blocks,
    }
}

fn code(e: tuido_core::Error) -> ErrorCode {
    match e {
        tuido_core::Error::Service(b) => b.code,
        other => panic!("{other:?}"),
    }
}

async fn added(c: &mut ServiceClient, req: Request) -> tuido_core::model::Todo {
    match c.call("u", req).await.unwrap() {
        Response::Todo { todo } => todo,
        other => panic!("{other:?}"),
    }
}

async fn search(c: &mut ServiceClient, q: &str, limit: Option<u32>) -> usize {
    let req = Request::Search {
        key: key("main"),
        query: q.into(),
        all_lists: false,
        include_done: false,
        limit,
    };
    match c.call("u", req).await.unwrap() {
        Response::SearchResults { hits } => hits.len(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn links_and_search_over_the_socket() {
    let r = start().await;
    let mut c = ServiceClient::connect(&r.paths).await.unwrap();
    let a = added(&mut c, new_todo("main", "OAuth callback", None)).await;
    let b = added(&mut c, new_todo("main", "Get secret", Some(a.id.clone()))).await;
    let Response::List { todos, .. } = c
        .call("u", Request::GetList { key: key("main") })
        .await
        .unwrap()
    else {
        panic!()
    };
    let a2 = todos.iter().find(|t| t.id == a.id).unwrap();
    assert_eq!(a2.waiting_on, std::slice::from_ref(&b.id));
    assert_eq!(a2.effective_status(), tuido_core::model::Status::Blocked);
    let err = c
        .call(
            "u",
            Request::UpdateTodo {
                key: key("main"),
                id: a.id.clone(),
                title: None,
                note: None,
                status: Some(tuido_core::model::Status::InProgress),
                url: None,
                description: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(code(err), ErrorCode::Invalid);
    assert_eq!(search(&mut c, "secret", None).await, 1);
    let remove = || Request::RemoveLink {
        key: key("main"),
        id: a.id.clone(),
        blocker_id: b.id.clone(),
    };
    let a3 = added(&mut c, remove()).await;
    assert!(a3.blocked_by.is_empty());
    assert_eq!(
        code(c.call("u", remove()).await.unwrap_err()),
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn subscriber_sees_link_change() {
    let r = start().await;
    let mut c = ServiceClient::connect(&r.paths).await.unwrap();
    let a = added(&mut c, new_todo("main", "A", None)).await;
    let b = added(&mut c, new_todo("main", "B", None)).await;
    let sub = ServiceClient::connect(&r.paths).await.unwrap();
    let mut events = sub.subscribe("tui", key("main")).await.unwrap();
    c.call(
        "u",
        Request::AddLink {
            key: key("main"),
            id: a.id.clone(),
            blocker_id: b.id.clone(),
        },
    )
    .await
    .unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match ev {
        Event::TodoChanged { todo, .. } => {
            assert_eq!(todo.id, a.id);
            assert!(todo.blocked_by.contains(&b.id));
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn search_limit_is_capped() {
    let r = start().await;
    let mut c = ServiceClient::connect(&r.paths).await.unwrap();
    for i in 0..105 {
        added(&mut c, new_todo("main", &format!("item {i}"), None)).await;
    }
    assert_eq!(search(&mut c, "item", Some(1000)).await, 100);
    assert_eq!(search(&mut c, "item", None).await, 20);
}

#[tokio::test]
async fn version_reports_protocol() {
    let r = start().await;
    let mut c = ServiceClient::connect(&r.paths).await.unwrap();
    assert_eq!(
        c.call("u", Request::Version).await.unwrap(),
        Response::Version {
            protocol: tuido_core::protocol::PROTOCOL_VERSION
        }
    );
}

#[tokio::test]
async fn notes_over_the_socket() {
    let r = start().await;
    let sub_a = ServiceClient::connect(&r.paths).await.unwrap();
    let mut ev_a = sub_a.subscribe("tui", key("a")).await.unwrap();
    let sub_b = ServiceClient::connect(&r.paths).await.unwrap();
    let mut ev_b = sub_b.subscribe("tui", key("b")).await.unwrap();
    let mut c = ServiceClient::connect(&r.paths).await.unwrap();
    let resp = c
        .call(
            "user",
            Request::SetNotes {
                key: key("a"),
                body: "hi".into(),
            },
        )
        .await
        .unwrap();
    match resp {
        Response::Notes {
            body,
            updated_by,
            updated_at,
        } => {
            assert_eq!(body, "hi");
            assert_eq!(updated_by.as_deref(), Some("user"));
            assert!(updated_at.is_some());
        }
        other => panic!("{other:?}"),
    }
    let ev = tokio::time::timeout(Duration::from_secs(5), ev_a.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(ev, Event::NotesChanged { key: key("a") });
    assert!(
        tokio::time::timeout(Duration::from_millis(300), ev_b.next())
            .await
            .is_err()
    );
    match c
        .call("user", Request::GetNotes { key: key("a") })
        .await
        .unwrap()
    {
        Response::Notes { body, .. } => assert_eq!(body, "hi"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn gc_releases_agent_whose_host_exits() {
    use tuido_core::model::Status;
    use tuido_service::agents::AgentReg;
    use tuido_service::liveness::process_start;
    use tuido_service::store::{Caller, NewTodo, TodoChanges};

    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let k = key("gc");
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let host_pid = child.id();
    {
        // Register and claim straight through a store on the same file: there
        // is no wire request for registering yet.
        let mut s = Store::open(&paths.db).unwrap();
        let now = chrono::Utc::now();
        s.register_agent(
            AgentReg {
                id: "a1",
                key: &k,
                pid: std::process::id(),
                host_pid,
                host_start: process_start(host_pid).as_deref(),
                hc_terminal: None,
                idea_batch: None,
            },
            "claude",
            now,
        )
        .unwrap();
        let todo = s
            .add_todo(
                &k,
                NewTodo {
                    title: "claimed",
                    ..Default::default()
                },
                "u",
            )
            .unwrap();
        s.update_todo(
            &k,
            &todo.id,
            TodoChanges {
                status: Some(Status::InProgress),
                ..Default::default()
            },
            Caller {
                actor: "claude",
                agent: Some("a1"),
            },
        )
        .unwrap();
    }
    child.kill().unwrap();
    child.wait().unwrap();

    let store = Store::open(&paths.db).unwrap();
    let listener = bind(&paths.socket).await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let opts = ServeOptions {
        gc_tick: Duration::from_millis(100),
        timeout: Duration::from_secs(300),
        herdr: None,
    };
    let server = tokio::spawn(async move {
        serve(listener, store, opts, async {
            let _ = rx.await;
            Stop::Shutdown
        })
        .await
        .unwrap();
    });

    let mut client = ServiceClient::connect(&paths).await.unwrap();
    let released = async {
        loop {
            let r = client
                .call("t", Request::GetList { key: k.clone() })
                .await
                .unwrap();
            if let Response::List { todos, .. } = r
                && todos[0].status == Status::Pending
            {
                return todos;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let todos = tokio::time::timeout(Duration::from_secs(2), released)
        .await
        .expect("todo released within 2 s");
    assert_eq!(todos[0].status, Status::Pending);
    assert!(todos[0].claimed_by.is_none());

    tx.send(()).unwrap();
    server.await.unwrap();
}

#[cfg(target_os = "linux")]
/// Open file descriptors of this process that point at `path`.
fn open_fds_on(path: &std::path::Path) -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
        .filter(|t| t == path)
        .count()
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn serve_has_closed_the_store_when_it_returns() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let db = paths.db.canonicalize().unwrap_or(paths.db.clone());
    let store = Store::open(&paths.db).unwrap();
    let db = db.canonicalize().unwrap_or(db);
    assert!(open_fds_on(&db) > 0, "sanity: the store holds the db open");
    let listener = bind(&paths.socket).await.unwrap();
    let opts = ServeOptions {
        gc_tick: Duration::from_millis(10),
        ..ServeOptions::default()
    };
    serve(listener, store, opts, async { Stop::Shutdown })
        .await
        .unwrap();
    assert_eq!(open_fds_on(&db), 0, "the store outlived serve");
}

/// Connection tasks hold the shared state too: with clients still connected,
/// `serve` must not return until they are gone, or the store is closed later
/// on a runtime thread (during shutdown, racing the next `Store::open`).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn serve_closes_the_store_with_clients_still_connected() {
    for why in [Stop::Shutdown, Stop::Upgrade(fake_fingerprint())] {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(tmp.path().to_path_buf());
        let store = Store::open(&paths.db).unwrap();
        let db = paths.db.canonicalize().unwrap();
        let listener = bind(&paths.socket).await.unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(
            listener,
            store,
            ServeOptions::default(),
            async move {
                let _ = rx.await;
                why
            },
        ));
        let mut sub = ServiceClient::connect(&paths)
            .await
            .unwrap()
            .subscribe("t", key("main"))
            .await
            .unwrap();
        let mut idle = ServiceClient::connect(&paths).await.unwrap();
        assert_eq!(idle.call("t", Request::Ping).await.unwrap(), Response::Pong);

        tx.send(()).unwrap();
        assert_eq!(server.await.unwrap().unwrap(), why);
        assert_eq!(open_fds_on(&db), 0, "the store outlived serve ({why:?})");
        if let Stop::Upgrade(_) = why {
            assert_eq!(sub.next().await.unwrap().unwrap(), Event::Restarting);
        }
        // Their connections were closed, not left to the runtime.
        assert!(sub.next().await.is_none(), "subscriber still open");
        assert!(
            idle.call("t", Request::Ping).await.is_err(),
            "client still served"
        );
    }
}

#[cfg(target_os = "linux")]
fn fake_fingerprint() -> tuido_service::upgrade::Fingerprint {
    tuido_service::upgrade::Fingerprint {
        dev: 0,
        ino: 0,
        len: 0,
        mtime_ns: 0,
    }
}

/// Serve `store` at `paths` with `opts` until the returned sender fires.
async fn start_with(
    paths: &Paths,
    store: Store,
    opts: ServeOptions,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = bind(&paths.socket).await.unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let h = tokio::spawn(async move {
        serve(listener, store, opts, async {
            let _ = rx.await;
            Stop::Shutdown
        })
        .await
        .unwrap();
    });
    (tx, h)
}

fn agent_reg<'a>(id: &'a str, k: &'a ListKey) -> tuido_service::agents::AgentReg<'a> {
    tuido_service::agents::AgentReg {
        id,
        key: k,
        pid: 1,
        host_pid: std::process::id(),
        host_start: None,
        hc_terminal: None,
        idea_batch: None,
    }
}

#[tokio::test]
async fn notices_ride_on_next_reply() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let k = key("main");
    let mut store = Store::open(&paths.db).unwrap();
    store
        .register_agent(agent_reg("a1", &k), "claude", chrono::Utc::now())
        .unwrap();
    store
        .add_nudge(
            tuido_service::agents::NudgeTarget::Agent("a1"),
            "tuido: hello",
            chrono::Utc::now(),
        )
        .unwrap();
    let (stop, server) = start_with(&paths, store, ServeOptions::default()).await;

    let mut c = ServiceClient::connect(&paths).await.unwrap();
    let get = || Request::GetList { key: k.clone() };
    // Another caller (the user) doesn't take the agent's notices.
    let (_, n) = c.call_as("user", None, get()).await.unwrap();
    assert!(n.is_empty(), "{n:?}");
    let (_, n) = c.call_as("claude", Some("a1"), get()).await.unwrap();
    assert_eq!(n, ["tuido: hello"]);
    let (_, n) = c.call_as("claude", Some("a1"), get()).await.unwrap();
    assert!(n.is_empty(), "{n:?}");

    stop.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn register_fills_hc_where() {
    use std::sync::Arc;
    use tuido_service::herdr::{FakeHerdr, Herdr, TerminalInfo};

    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let store = Store::open(&paths.db).unwrap();
    let fake = Arc::new(FakeHerdr::new());
    fake.set(
        "t1",
        Some(TerminalInfo {
            address: "t1".into(),
            state: "live".into(),
            status: Some("working".into()),
            r#where: Some("tuido / 3".into()),
            ..Default::default()
        }),
    );
    let herdr: Arc<dyn Herdr> = fake.clone();
    let opts = ServeOptions {
        herdr: Some(herdr),
        ..ServeOptions::default()
    };
    let (stop, server) = start_with(&paths, store, opts).await;

    let k = key("main");
    let mut c = ServiceClient::connect(&paths).await.unwrap();
    let r = c
        .call_as(
            "claude",
            Some("a1"),
            Request::RegisterAgent {
                agent_id: "a1".into(),
                key: k.clone(),
                pid: 1,
                host_pid: std::process::id(),
                hc_terminal: Some("t1".into()),
                idea_batch: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(r.0, Response::Ok);
    let filled = async {
        loop {
            let r = c
                .call(
                    "user",
                    Request::ListAgents {
                        key: k.clone(),
                        all: false,
                    },
                )
                .await
                .unwrap();
            if let Response::Agents { agents } = r
                && agents.len() == 1
                && agents[0].hc_where.is_some()
            {
                return agents;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let agents = tokio::time::timeout(Duration::from_secs(2), filled)
        .await
        .expect("hc_where filled within 2 s");
    assert_eq!(agents[0].hc_where.as_deref(), Some("tuido / 3"));
    assert_eq!(agents[0].label(), "tuido / 3");
    assert_eq!(agents[0].hc_state.as_deref(), Some("working"));

    stop.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn agent_lifecycle_over_the_wire() {
    let r = start().await;
    let k = key("main");
    let mut c = ServiceClient::connect(&r.paths).await.unwrap();
    // Unknown agent: heartbeat is not_found so tuido-mcp re-registers.
    let e = c
        .call_as(
            "claude",
            Some("a1"),
            Request::Heartbeat {
                agent_id: "a1".into(),
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&e, tuido_core::Error::Service(b) if b.code == ErrorCode::NotFound),
        "{e:?}"
    );
    let reg = Request::RegisterAgent {
        agent_id: "a1".into(),
        key: k.clone(),
        pid: 1,
        host_pid: std::process::id(),
        hc_terminal: None,
        idea_batch: None,
    };
    assert_eq!(
        c.call_as("claude", Some("a1"), reg).await.unwrap().0,
        Response::Ok
    );
    let hb = Request::Heartbeat {
        agent_id: "a1".into(),
    };
    assert_eq!(
        c.call_as("claude", Some("a1"), hb).await.unwrap().0,
        Response::Ok
    );
    let list = |all| Request::ListAgents {
        key: k.clone(),
        all,
    };
    match c.call("user", list(false)).await.unwrap() {
        Response::Agents { agents } => assert_eq!(agents.len(), 1),
        other => panic!("{other:?}"),
    }
    let de = Request::DeregisterAgent {
        agent_id: "a1".into(),
    };
    assert_eq!(
        c.call_as("claude", Some("a1"), de).await.unwrap().0,
        Response::Ok
    );
    match c.call("user", list(false)).await.unwrap() {
        Response::Agents { agents } => assert!(agents.is_empty()),
        other => panic!("{other:?}"),
    }
    match c.call("user", list(true)).await.unwrap() {
        Response::Agents { agents } => {
            assert_eq!(agents.len(), 1);
            assert!(agents[0].gone_at.is_some());
        }
        other => panic!("{other:?}"),
    }
}

async fn register_agent(c: &mut ServiceClient, id: &str) {
    let reg = Request::RegisterAgent {
        agent_id: id.into(),
        key: key("main"),
        pid: 1,
        host_pid: std::process::id(),
        hc_terminal: None,
        idea_batch: None,
    };
    c.call_as("claude", Some(id), reg).await.unwrap();
}

#[tokio::test]
async fn delete_resource_by_agent_refused() {
    let r = start().await;
    let mut c = ServiceClient::connect(&r.paths).await.unwrap();
    register_agent(&mut c, "a1").await;
    let define = Request::DefineResource {
        name: "pi".into(),
        slots: None,
        description: None,
    };
    c.call_as("claude", Some("a1"), define).await.unwrap();
    let del = || Request::DeleteResource { name: "pi".into() };
    let e = c.call_as("claude", Some("a1"), del()).await.unwrap_err();
    assert_eq!(code(e), ErrorCode::Invalid);
    // The user can.
    assert_eq!(c.call("user", del()).await.unwrap(), Response::Ok);
    match c.call("user", Request::ListResources).await.unwrap() {
        Response::Resources { resources } => assert!(resources.is_empty()),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn force_release_needs_user() {
    let r = start().await;
    let mut c = ServiceClient::connect(&r.paths).await.unwrap();
    register_agent(&mut c, "a1").await;
    register_agent(&mut c, "b1").await;
    c.call(
        "user",
        Request::DefineResource {
            name: "pi".into(),
            slots: None,
            description: None,
        },
    )
    .await
    .unwrap();
    let acquire = Request::AcquireResource {
        name: "pi".into(),
        purpose: Some("smoke tests".into()),
    };
    c.call_as("claude", Some("a1"), acquire).await.unwrap();
    let force = || Request::ReleaseResource {
        name: "pi".into(),
        holder: Some("a1".into()),
    };
    // Another agent can't release a1's hold.
    let e = c.call_as("claude", Some("b1"), force()).await.unwrap_err();
    assert_eq!(code(e), ErrorCode::Invalid);
    let holders = |r: Response| match r {
        Response::Resources { resources } => resources[0].holders.len(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        holders(c.call("user", Request::ListResources).await.unwrap()),
        1
    );
    // The user can.
    assert_eq!(c.call("user", force()).await.unwrap(), Response::Ok);
    assert_eq!(
        holders(c.call("user", Request::ListResources).await.unwrap()),
        0
    );
}
