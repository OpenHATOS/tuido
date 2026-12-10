//! Client side of the service protocol, used by `tuido` and `tuido-mcp`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use crate::config::Config;
use crate::model::ListKey;
use crate::paths::Paths;
use crate::protocol::{
    Envelope, Event, EventFrame, PROTOCOL_VERSION, Reply, ReplyBody, Request, Response,
};
use crate::{Error, Result};

/// Name of the service executable looked up for auto-start.
pub const SERVICE_BIN: &str = "tuido-service";

/// One connection to `tuido-service`. Requests are answered in order.
pub struct ServiceClient {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl ServiceClient {
    /// Connect to a running service; fails if none is listening.
    pub async fn connect(paths: &Paths) -> Result<ServiceClient> {
        let stream = UnixStream::connect(&paths.socket).await?;
        let (r, w) = stream.into_split();
        Ok(ServiceClient {
            lines: BufReader::new(r).lines(),
            writer: w,
            next_id: 1,
        })
    }

    /// Send one request and wait for its reply. Service-side errors come back
    /// as [`Error::Service`].
    pub async fn call(&mut self, actor: &str, req: Request) -> Result<Response> {
        Ok(self.call_as(actor, None, req).await?.0)
    }

    /// Like [`call`](Self::call), but identifies the calling `agent` and
    /// returns the reply's notices too.
    pub async fn call_as(
        &mut self,
        actor: &str,
        agent: Option<&str>,
        req: Request,
    ) -> Result<(Response, Vec<String>)> {
        let id = self.next_id;
        self.next_id += 1;
        let env = Envelope {
            id,
            actor: actor.to_string(),
            req,
            traceparent: crate::telemetry::current_traceparent(),
            agent: agent.map(str::to_string),
        };
        let mut line = serde_json::to_string(&env).map_err(|e| Error::Protocol(e.to_string()))?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await?;
        let Some(text) = self.lines.next_line().await? else {
            return Err(Error::Protocol("service closed the connection".into()));
        };
        let reply: Reply =
            serde_json::from_str(&text).map_err(|e| Error::Protocol(e.to_string()))?;
        if reply.id != id {
            return Err(Error::Protocol(format!(
                "reply id {} for request {id}",
                reply.id
            )));
        }
        match reply.body {
            ReplyBody::Ok(r) => Ok((r, reply.notices)),
            ReplyBody::Err(e) => Err(Error::Service(e)),
        }
    }

    /// Turn this connection into a stream of change events for `key`.
    pub async fn subscribe(mut self, actor: &str, key: ListKey) -> Result<EventStream> {
        match self.call(actor, Request::Subscribe { key }).await? {
            Response::Subscribed => Ok(EventStream {
                lines: self.lines,
                _writer: self.writer,
            }),
            other => Err(Error::Protocol(format!(
                "unexpected reply to Subscribe: {other:?}"
            ))),
        }
    }
}

/// Change events pushed by the service after [`ServiceClient::subscribe`].
pub struct EventStream {
    lines: Lines<BufReader<OwnedReadHalf>>,
    // Kept so the service does not see the connection close.
    _writer: OwnedWriteHalf,
}

impl EventStream {
    /// The next event, or `None` once the service closes the connection.
    pub async fn next(&mut self) -> Option<Result<Event>> {
        match self.lines.next_line().await {
            Ok(Some(text)) => Some(
                serde_json::from_str::<EventFrame>(&text)
                    .map(|f| f.event)
                    .map_err(|e| Error::Protocol(e.to_string())),
            ),
            Ok(None) => None,
            Err(e) => Some(Err(e.into())),
        }
    }
}

/// Refuse a service older than this client: it would silently drop fields it
/// doesn't know. Upgrading the binaries doesn't restart a running service.
async fn checked(mut c: ServiceClient, paths: &Paths) -> Result<ServiceClient> {
    let protocol = match c.call("client", Request::Version).await {
        Ok(Response::Version { protocol }) => protocol,
        // A pre-protocol-2 service can't parse `Version`; it answers like a
        // malformed line (id 0), which `call` reports as a protocol error.
        Ok(_) | Err(Error::Service(_) | Error::Protocol(_)) => 1,
        Err(e) => return Err(e),
    };
    if protocol < PROTOCOL_VERSION {
        return Err(Error::ServiceUnavailable(format!(
            "the running {SERVICE_BIN} is older (protocol {protocol}, need {PROTOCOL_VERSION}); \
             restart it: kill $(cat {})",
            paths.lock.display()
        )));
    }
    Ok(c)
}

/// How long a client waits for the socket after starting the service. A fresh
/// `Store::open` can take 20 s under writeback load.
pub const START_WAIT: Duration = Duration::from_secs(30);

/// After this long without a socket, `ensure_running_notify` tells its caller.
pub const SLOW_START: Duration = Duration::from_secs(3);

/// Connect to the service, starting it first if nothing is listening.
///
/// Spawns `<service binary> --daemon` with `TUIDO_HOME` set to `paths.home`,
/// then retries connecting with exponential backoff for up to [`START_WAIT`].
pub async fn ensure_running(paths: &Paths, config: &Config) -> Result<ServiceClient> {
    ensure_running_notify(paths, config, || {}).await
}

/// [`ensure_running`], calling `on_slow` once if the socket takes longer than
/// [`SLOW_START`] to appear.
pub async fn ensure_running_notify(
    paths: &Paths,
    config: &Config,
    on_slow: impl FnMut(),
) -> Result<ServiceClient> {
    if let Ok(c) = ServiceClient::connect(paths).await {
        return checked(c, paths).await;
    }
    let exe = std::env::current_exe().ok();
    let path_env = std::env::var_os("PATH");
    let bin = locate_service_binary(config, exe.as_deref(), path_env.as_deref()).ok_or_else(|| {
        Error::ServiceUnavailable(format!(
            "{SERVICE_BIN} not found next to this executable or on PATH; set service.path in {}",
            paths.config.display()
        ))
    })?;
    let status = tokio::process::Command::new(&bin)
        .arg("--daemon")
        .env("TUIDO_HOME", &paths.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map_err(|e| Error::ServiceUnavailable(format!("cannot start {}: {e}", bin.display())))?;
    // A non-zero exit usually means a concurrent start won the lock (already
    // running); the connect loop below decides either way.
    let _ = status;
    match connect_within(paths, START_WAIT, SLOW_START, on_slow).await {
        Some(c) => checked(c, paths).await,
        None => Err(Error::ServiceUnavailable(format!(
            "started {} but could not connect to {}; see {}",
            bin.display(),
            paths.socket.display(),
            paths.log.display()
        ))),
    }
}

/// Poll for the socket (backoff up to 400 ms) until `limit` has passed,
/// calling `on_slow` once when `slow_after` has.
async fn connect_within(
    paths: &Paths,
    limit: Duration,
    slow_after: Duration,
    mut on_slow: impl FnMut(),
) -> Option<ServiceClient> {
    let start = tokio::time::Instant::now();
    let mut told = false;
    let mut delay = Duration::from_millis(25);
    loop {
        if let Ok(c) = ServiceClient::connect(paths).await {
            return Some(c);
        }
        let waited = start.elapsed();
        if waited >= limit {
            return None;
        }
        if !told && waited >= slow_after {
            told = true;
            on_slow();
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_millis(400));
    }
}

/// Where to find the service binary: `config.service.path` if set, else a
/// `tuido-service` next to `current_exe`, else the first one on `path_env`.
pub fn locate_service_binary(
    config: &Config,
    current_exe: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(p) = &config.service.path {
        return Some(p.clone());
    }
    if let Some(sibling) = current_exe
        .and_then(Path::parent)
        .map(|d| d.join(SERVICE_BIN))
        .filter(|p| p.is_file())
    {
        return Some(sibling);
    }
    std::env::split_paths(path_env?)
        .map(|d| d.join(SERVICE_BIN))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ListKey;
    use crate::protocol::*;
    use std::fs;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    fn touch(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "").unwrap();
    }

    fn key() -> ListKey {
        ListKey {
            project: "/p/.git".into(),
            branch: Some("main".into()),
        }
    }

    #[test]
    fn locate_prefers_config() {
        let mut c = Config::default();
        c.service.path = Some("/opt/x/tuido-service".into());
        assert_eq!(
            locate_service_binary(&c, None, None),
            Some(PathBuf::from("/opt/x/tuido-service"))
        );
    }

    #[test]
    fn locate_uses_sibling_of_exe() {
        let t = tempfile::tempdir().unwrap();
        touch(&t.path().join("bin/tuido"));
        touch(&t.path().join("bin/tuido-service"));
        let got =
            locate_service_binary(&Config::default(), Some(&t.path().join("bin/tuido")), None);
        assert_eq!(got, Some(t.path().join("bin/tuido-service")));
    }

    #[test]
    fn locate_falls_back_to_path() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        fs::create_dir_all(&a).unwrap();
        touch(&b.join("tuido-service"));
        touch(&t.path().join("exe/tuido"));
        let path_env = std::env::join_paths([&a, &b]).unwrap();
        let got = locate_service_binary(
            &Config::default(),
            Some(&t.path().join("exe/tuido")),
            Some(&path_env),
        );
        assert_eq!(got, Some(b.join("tuido-service")));
    }

    #[test]
    fn locate_none_when_absent() {
        let t = tempfile::tempdir().unwrap();
        let path_env = std::env::join_paths([t.path()]).unwrap();
        assert_eq!(
            locate_service_binary(&Config::default(), None, Some(&path_env)),
            None
        );
    }

    /// A one-connection fake service: answers Ping with Pong, Subscribe with
    /// Subscribed followed by one event, anything else with NotFound.
    async fn fake_service(paths: &Paths) -> tokio::task::JoinHandle<()> {
        fake_service_with(paths, true).await
    }

    /// `knows_version: false` behaves like a service from before `Version`
    /// existed: it answers the request with an error.
    async fn fake_service_with(paths: &Paths, knows_version: bool) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&paths.socket).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let env: Envelope = serde_json::from_str(&line).unwrap();
                let old_version_call = matches!(env.req, Request::Version) && !knows_version;
                let (body, then) = match env.req {
                    Request::Ping => (ReplyBody::Ok(Response::Pong), None),
                    Request::Version if knows_version => (
                        ReplyBody::Ok(Response::Version {
                            protocol: PROTOCOL_VERSION,
                        }),
                        None,
                    ),
                    Request::Subscribe { key } => (
                        ReplyBody::Ok(Response::Subscribed),
                        Some(EventFrame {
                            event: Event::TodoDeleted {
                                key,
                                id: "t1".into(),
                            },
                        }),
                    ),
                    _ => (
                        ReplyBody::Err(ErrorBody {
                            code: ErrorCode::NotFound,
                            message: "nope".into(),
                        }),
                        None,
                    ),
                };
                // A real pre-protocol-2 service can't parse `Version` at all and
                // answers like any malformed line: id 0, `invalid`.
                let id = if old_version_call { 0 } else { env.id };
                let mut out = serde_json::to_string(&Reply {
                    id,
                    body,
                    notices: vec![],
                })
                .unwrap();
                out.push('\n');
                w.write_all(out.as_bytes()).await.unwrap();
                if let Some(ev) = then {
                    let mut out = serde_json::to_string(&ev).unwrap();
                    out.push('\n');
                    w.write_all(out.as_bytes()).await.unwrap();
                }
            }
        })
    }

    #[tokio::test]
    async fn autostart_waits_up_to_thirty_seconds() {
        assert_eq!(START_WAIT, Duration::from_secs(30));
        assert_eq!(SLOW_START, Duration::from_secs(3));
    }

    #[tokio::test]
    async fn connect_within_gives_up_and_says_slow_once() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(t.path().into());
        let mut slow = 0;
        let got = connect_within(
            &paths,
            Duration::from_millis(500),
            Duration::from_millis(100),
            || slow += 1,
        )
        .await;
        assert!(got.is_none());
        assert_eq!(slow, 1);
    }

    #[tokio::test]
    async fn connect_within_is_quiet_when_quick_and_waits_for_a_late_socket() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(t.path().into());
        fs::create_dir_all(&paths.home).unwrap();
        let socket = paths.socket.clone();
        let late = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let l = UnixListener::bind(&socket).unwrap();
            let _ = l.accept().await;
        });
        let mut slow = 0;
        let got = connect_within(
            &paths,
            Duration::from_secs(5),
            Duration::from_secs(4),
            || slow += 1,
        )
        .await;
        assert!(got.is_some());
        assert_eq!(slow, 0, "nothing extra unless it takes long");
        late.abort();
    }

    #[tokio::test]
    async fn connect_fails_without_socket() {
        let t = tempfile::tempdir().unwrap();
        assert!(
            ServiceClient::connect(&Paths::from_home(t.path().into()))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn call_roundtrip() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(t.path().into());
        let _srv = fake_service(&paths).await;
        let mut c = ServiceClient::connect(&paths).await.unwrap();
        assert_eq!(c.call("t", Request::Ping).await.unwrap(), Response::Pong);
        assert_eq!(c.call("t", Request::Ping).await.unwrap(), Response::Pong);
    }

    #[tokio::test]
    async fn call_maps_service_error() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(t.path().into());
        let _srv = fake_service(&paths).await;
        let mut c = ServiceClient::connect(&paths).await.unwrap();
        match c.call("t", Request::GetList { key: key() }).await {
            Err(Error::Service(b)) => assert_eq!(b.code, ErrorCode::NotFound),
            other => panic!("expected service error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn subscribe_yields_events() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(t.path().into());
        let _srv = fake_service(&paths).await;
        let c = ServiceClient::connect(&paths).await.unwrap();
        let mut events = c.subscribe("t", key()).await.unwrap();
        let ev = events.next().await.unwrap().unwrap();
        assert_eq!(
            ev,
            Event::TodoDeleted {
                key: key(),
                id: "t1".into()
            }
        );
    }

    #[tokio::test]
    async fn ensure_running_reports_unstartable_service() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(t.path().into());
        let mut cfg = Config::default();
        cfg.service.path = Some(t.path().join("no-such-binary"));
        match ensure_running(&paths, &cfg).await {
            Err(Error::ServiceUnavailable(msg)) => assert!(msg.contains("no-such-binary"), "{msg}"),
            other => panic!("expected ServiceUnavailable, got {:?}", other.err()),
        }
    }

    #[tokio::test]
    async fn ensure_running_uses_live_service() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(t.path().into());
        let _srv = fake_service(&paths).await;
        let mut c = ensure_running(&paths, &Config::default()).await.unwrap();
        assert_eq!(c.call("t", Request::Ping).await.unwrap(), Response::Pong);
    }

    #[tokio::test]
    async fn ensure_running_refuses_older_service() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(t.path().into());
        let _srv = fake_service_with(&paths, false).await;
        match ensure_running(&paths, &Config::default()).await {
            Err(Error::ServiceUnavailable(msg)) => {
                assert!(msg.contains("older"), "{msg}");
                assert!(msg.contains("serve.lock"), "{msg}");
            }
            other => panic!("expected ServiceUnavailable, got {:?}", other.err()),
        }
    }

    #[tokio::test]
    async fn call_sends_traceparent_of_current_span() {
        use crate::telemetry::test_support::SpanCapture;
        use tracing::Instrument as _;

        let t = tempfile::tempdir().unwrap();
        let paths = Paths::from_home(t.path().into());
        let listener = UnixListener::bind(&paths.socket).unwrap();
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();
            let mut seen = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let env: Envelope = serde_json::from_str(&line).unwrap();
                seen.push(env.traceparent.clone());
                let mut out = serde_json::to_string(&Reply {
                    id: env.id,
                    body: ReplyBody::Ok(Response::Pong),
                    notices: vec![],
                })
                .unwrap();
                out.push('\n');
                w.write_all(out.as_bytes()).await.unwrap();
                if seen.len() == 2 {
                    break;
                }
            }
            seen
        });
        let cap = SpanCapture::start();
        let mut c = ServiceClient::connect(&paths).await.unwrap();
        let span = tracing::info_span!(target: "tuido_core", "caller");
        c.call("t", Request::Ping).instrument(span).await.unwrap();
        c.call("t", Request::Ping).await.unwrap();
        let spans = cap.finish();
        let seen = srv.await.unwrap();
        let caller = spans.iter().find(|s| s.name == "caller").unwrap();
        let tp = seen[0].as_deref().expect("traceparent inside a span");
        assert!(
            tp.contains(&caller.span_context.trace_id().to_string()),
            "{tp}"
        );
        assert_eq!(seen[1], None);
    }
}
