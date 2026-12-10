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
