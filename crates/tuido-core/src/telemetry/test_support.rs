//! Test helpers for telemetry (feature `test-util`): a fake OTLP/HTTP
//! collector and an in-memory span capture.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use prost::Message as _;
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt as _;

/// One request received by a `FakeCollector`.
#[derive(Debug, Clone)]
pub struct Export {
    pub path: String,
    /// Header names are lowercased.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// A span decoded from a `/v1/traces` export.
#[derive(Debug, Clone, PartialEq)]
pub struct SpanRecord {
    /// The resource's `service.name`.
    pub service: String,
    pub name: String,
    pub trace_id: Vec<u8>,
    pub span_id: Vec<u8>,
    /// Empty for a root span.
    pub parent_span_id: Vec<u8>,
    /// Values rendered as strings.
    pub attributes: Vec<(String, String)>,
}

/// An OTLP/HTTP collector on `127.0.0.1:<port>` that records every request.
/// HTTP/1.1 with keep-alive; bodies must carry `Content-Length`.
pub struct FakeCollector {
    addr: SocketAddr,
    exports: Arc<Mutex<Vec<Export>>>,
    stop: Arc<AtomicBool>,
}

impl FakeCollector {
    /// Answers every request `200 OK` with an empty body.
    pub fn start() -> FakeCollector {
        Self::spawn(true)
    }

    /// Reads requests but never answers them.
    pub fn stalled() -> FakeCollector {
        Self::spawn(false)
    }

    fn spawn(answer: bool) -> FakeCollector {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake collector");
        let addr = listener.local_addr().expect("fake collector addr");
        let exports = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (ex, st) = (exports.clone(), stop.clone());
        thread::spawn(move || {
            for conn in listener.incoming() {
                if st.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let ex = ex.clone();
                thread::spawn(move || serve(conn, answer, &ex));
            }
        });
        FakeCollector {
            addr,
            exports,
            stop,
        }
    }

    /// `http://127.0.0.1:<port>`.
    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn exports(&self) -> Vec<Export> {
        self.exports.lock().expect("exports lock").clone()
    }

    /// Every span in the `/v1/traces` exports received so far.
    pub fn spans(&self) -> Vec<SpanRecord> {
        let mut out = Vec::new();
        for e in self.exports().iter().filter(|e| e.path == "/v1/traces") {
            let Ok(req) = ExportTraceServiceRequest::decode(e.body.as_slice()) else {
                continue;
            };
            for rs in req.resource_spans {
                let service = rs
                    .resource
                    .iter()
                    .flat_map(|r| r.attributes.iter())
                    .find(|kv| kv.key == "service.name")
                    .map(|kv| render(kv.value.as_ref()))
                    .unwrap_or_default();
                for span in rs.scope_spans.into_iter().flat_map(|ss| ss.spans) {
                    out.push(SpanRecord {
                        service: service.clone(),
                        name: span.name,
                        trace_id: span.trace_id,
                        span_id: span.span_id,
                        parent_span_id: span.parent_span_id,
                        attributes: span.attributes.iter().map(pair).collect(),
                    });
                }
            }
        }
        out
    }

    /// Whether any request body contains `needle` as raw bytes.
    pub fn any_body_contains(&self, needle: &str) -> bool {
        let needle = needle.as_bytes();
        self.exports()
            .iter()
            .any(|e| needle.is_empty() || e.body.windows(needle.len()).any(|w| w == needle))
    }

    /// Poll `pred` until it holds or `timeout` passes; returns the last result.
    pub fn wait_until(&self, timeout: Duration, pred: impl Fn(&FakeCollector) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if pred(self) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for FakeCollector {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop so it sees `stop`.
        let _ = TcpStream::connect(self.addr);
    }
}

/// Read requests off one connection until it closes.
fn serve(conn: TcpStream, answer: bool, exports: &Mutex<Vec<Export>>) {
    let Ok(mut out) = conn.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(conn);
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
        let mut headers = Vec::new();
        let mut len = 0usize;
        loop {
            let mut h = String::new();
            match reader.read_line(&mut h) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_string());
                if k == "content-length" {
                    len = v.parse().unwrap_or(0);
                }
                headers.push((k, v));
            }
        }
        let mut body = vec![0; len];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        exports.lock().expect("exports lock").push(Export {
            path,
            headers,
            body,
        });
        if answer
            && out
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .is_err()
        {
            return;
        }
    }
}

fn pair(kv: &KeyValue) -> (String, String) {
    (kv.key.clone(), render(kv.value.as_ref()))
}

fn render(v: Option<&AnyValue>) -> String {
    match v.and_then(|v| v.value.as_ref()) {
        Some(any_value::Value::StringValue(s)) => s.clone(),
        Some(any_value::Value::BoolValue(b)) => b.to_string(),
        Some(any_value::Value::IntValue(i)) => i.to_string(),
        Some(any_value::Value::DoubleValue(d)) => d.to_string(),
        Some(other) => format!("{other:?}"),
        None => String::new(),
    }
}

/// Thread-default subscriber with an in-memory span exporter and the same span-layer
/// filter as init. Needs a current-thread runtime in async tests (#[tokio::test] default).
pub struct SpanCapture {
    exporter: InMemorySpanExporter,
    provider: SdkTracerProvider,
    _default: tracing::subscriber::DefaultGuard,
}

impl SpanCapture {
    pub fn start() -> SpanCapture {
        // With a single live dispatcher tracing-core computes a callsite's interest from
        // the registering thread's default alone, so a test thread with no capture could
        // cache `Interest::never` for a shared span callsite. A second, process-lifetime
        // dispatcher forces the merged-interest path.
        static PIN: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
        PIN.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let layer = super::span_layer(provider.tracer("tuido")).with_filter(super::span_filter());
        let subscriber = tracing_subscriber::registry().with(layer);
        let default = tracing::subscriber::set_default(subscriber);
        SpanCapture {
            exporter,
            provider,
            _default: default,
        }
    }

    /// Restore the previous default subscriber and return the finished spans.
    pub fn finish(self) -> Vec<SpanData> {
        let SpanCapture {
            exporter,
            provider,
            _default,
        } = self;
        drop(_default);
        let _ = provider.force_flush();
        exporter.get_finished_spans().unwrap_or_default()
    }
}
