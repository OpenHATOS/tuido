# Plan C: OpenTelemetry export — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** With `[otel] endpoint` set in `config.toml`, every tuido process sends spans, metrics and logs to an OTLP collector. An MCP tool call, or a CLI command, and the service request it causes form one trace. With no endpoint, nothing connects anywhere.

**Architecture:** A new `tuido_core::telemetry` module owns the whole setup. `init(&Config, service_name, LocalLog) -> Result<Guard>` installs the global `tracing` subscriber: a local fmt layer where the binary logs today, plus, when enabled, a `tracing-opentelemetry` span layer and an `opentelemetry-appender-tracing` log layer. It also installs a global meter provider. `Guard` shuts everything down on drop, and `telemetry::flush()` is called before every `exec`. `Envelope` gains an optional W3C `traceparent`. `ServiceClient::call` fills it from the current span, and the service parents its per-request span on it. Only `tuido*` targets reach OTLP, and no span field or log field carries todo text.

**Tech Stack:** Rust 2024, `tracing` 0.1, `tracing-subscriber` 0.3, `opentelemetry` / `opentelemetry_sdk` / `opentelemetry-otlp` / `opentelemetry-appender-tracing` **0.33.1**, `tracing-opentelemetry` **0.34.0**. Transports are OTLP/HTTP (reqwest blocking client) and gRPC (tonic). There is no TLS stack.

**Spec:** `docs/superpowers/specs/2026-12-09-dependency-links-design.md`, section "OpenTelemetry (plan C)", with Decisions and Delivery.

## Global Constraints

- **Off by default.** If `otel.endpoint` is unset or empty, `init` builds no exporter, opens no socket and starts no thread. The standard `OTEL_EXPORTER_OTLP_*`, `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES` env vars never turn export on and never set the endpoint or the resource. Use `Resource::builder_empty()`, and set the endpoint, headers and timeout in code.
- Config keys are exactly `otel.endpoint`, `otel.protocol` (`"http/protobuf"` default, or `"grpc"`), `otel.headers` (a table of strings) and `otel.sample_ratio` (default `1.0`, range 0..=1). The `DEFAULT_CONFIG` block is the spec's, verbatim, commented out. Plan D adds `[hc]` and `[agents]`. Don't use those names.
- `service.name` is `tuido-service`, `tuido-mcp` or `tuido` (both the CLI and the TUI). `service.version` is `env!("CARGO_PKG_VERSION")`.
- **Privacy.** Titles, notes, descriptions, URLs, search queries, notes bodies and **service error messages** (refusals name todos by title) are never span attributes, span events, log fields or metric attributes. Allowed values: ids, request types, actors, list keys (project and branch), error codes, counts and durations. Only events and spans whose target starts with `tuido` reach OTLP. `rmcp`, `tokio`, `hyper`, `tonic`, `reqwest` and `opentelemetry*` events never do.
- **Failure.** An unreachable or stalled endpoint never blocks a request and never fails or hangs a process. Exports are batched on SDK threads. The exporter timeout is `EXPORT_TIMEOUT = 2 s`. SDK errors (targets starting with `opentelemetry`) reach the local log **once**, at WARN or above, and never reach OTLP.
- An invalid `[otel]` value is a startup error, printed as `<binary>: invalid [otel] config: …` with exit 1. This is the same treatment as a malformed `config.toml`. An invalid value is a bad protocol, a ratio outside 0..=1 or NaN, a non-`http://` endpoint, or a bad header. An unreachable endpoint is never a startup error.
- **Plain `http://` only.** `https://` is refused with a message that says to run a local collector. There are no TLS features, because rustls via reqwest pulls in aws-lc.
- Call `telemetry::init` **outside any tokio runtime**, and drop the `Guard` outside it. `tuido-mcp`'s `#[tokio::main]` becomes a sync `main` that builds the runtime after `init`. For gRPC the `Guard` owns a dedicated 1-worker runtime, and the exporters are built inside `rt.enter()`, as the opentelemetry-otlp "without `#[tokio::main]`" example shows. The service builds a fresh serve runtime on every upgrade iteration, so export can't live on that runtime.
- **Before every `exec`, call `telemetry::flush()`.** That covers the service upgrade in `main.rs` and the TUI `reexec` in `tui/mod.rs`. Use flush, not shutdown, so that a failed exec keeps exporting. A clean exit flushes through `Guard`'s drop.
- Filter each layer separately (`.with_filter`), never globally. The span layer passes `tuido*` targets at INFO and above **whatever `log.level` is**. The MCP default is `warn` and must not drop spans. The local fmt layer and the OTLP log layer use the existing `TUIDO_LOG` → `log.level` → per-binary default rule.
- `tuido` (CLI and TUI) never writes logs to the terminal. Its `LocalLog::Off` has no fmt layer.
- New deps go only in root `[workspace.dependencies]` and are used with `workspace = true`. `PROTOCOL_VERSION` stays 2, because `traceparent` is additive and optional.
- Tests never mutate the test process's env and never touch `~/.tuido`. Set env and `TUIDO_HOME` on the child `Command`. Tests that start a service stop it.
- Work on `main`, one commit per task. Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Plan G is being finished concurrently: rebase onto its final `main.rs` and `tui/mod.rs`, and don't start Task 6 until G's Task 4 commit has landed.

## Review Focus

1. **Todo text reaching the collector.** It could leak through an error message (a blocked refusal names titles), through `rmcp` debug logs under `TUIDO_LOG=trace`, or through span events. Expected: no exported byte contains any todo text. Tests: Task 4 `todo_text_never_exported` and `refused_request_records_code_not_message`, Task 5 `tool_calls_are_exported`, and Task 6 `cli_command_and_service_request_share_a_trace`.
2. **The MCP default level `warn` must not silence spans.** Expected: tool-call spans export with the default config. Test: Task 5 `tool_calls_are_exported`, which runs with no `log.level` set.
3. **A stalled collector** (accepts the connection, never answers) must not slow requests, hang a SIGTERM, or hang a CLI exit. Tests: Task 2 `http_providers_shut_down_quickly_with_stalled_collector`, Task 4 `stalled_collector_does_not_block`, and Task 6 `cli_with_stalled_collector_is_silent_and_quick`.
4. **An upgrade exec must not lose the batched telemetry** of the old image. Test: Task 4 `upgrade_flushes_telemetry_before_exec`.
5. **An export failure must not flood the service log, and must not print in the TUI or CLI terminal.** Tests: Task 4 `export_errors_logged_once`, and Task 6 `cli_with_stalled_collector_is_silent_and_quick` (stderr is empty).

Not tested, for the reviewer:
- With `[otel]` on, the SDK still reads its tuning env vars (`OTEL_BSP_*`, `OTEL_METRIC_EXPORT_INTERVAL`) and **merges `OTEL_EXPORTER_OTLP_HEADERS`** into the configured endpoint's headers. tuido can't stop this without mutating the env, and `unsafe_code` is forbidden. Document it in `docs/config.md`.
- gRPC export against a real collector is covered only by the manual check in Task 6.
- No existing `tracing::` call logs a title today (checked when this plan was written). Task 4 Step 5 re-checks after rebasing onto plans G and D.

---

### Task 1: `[otel]` config and validated settings

**Files:**
- Modify: `crates/tuido-core/src/config.rs`: the types, `DEFAULT_CONFIG` and tests.
- Modify: `crates/tuido-core/src/error.rs`: add `Error::Telemetry(String)`, displayed as `invalid [otel] config: {0}`.
- Modify: `docs/config.md`: the default file, key table rows, and a "Telemetry" section.

**Interfaces:**
- Produces:
  ```rust
  // Config gains `pub otel: OtelConfig`. Config and OtelConfig derive PartialEq but not Eq (f64).
  #[derive(Debug, Clone, PartialEq, Default, Deserialize)] #[serde(default)]
  pub struct OtelConfig {
      pub endpoint: Option<String>,
      pub protocol: OtelProtocol,
      pub headers: std::collections::BTreeMap<String, String>,
      pub sample_ratio: Option<f64>,
  }
  #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
  pub enum OtelProtocol { #[default] #[serde(rename = "http/protobuf")] HttpProtobuf, #[serde(rename = "grpc")] Grpc }
  #[derive(Debug, Clone, PartialEq)]
  pub struct OtelSettings { pub endpoint: String /* trailing '/' trimmed */, pub protocol: OtelProtocol,
                            pub headers: BTreeMap<String, String>, pub sample_ratio: f64 }
  impl OtelConfig {
      /// Ok(None) when endpoint is unset or blank. Err(Error::Telemetry) for https://, a
      /// non-http scheme, a ratio outside 0..=1 or NaN, or an empty header name.
      pub fn settings(&self) -> crate::Result<Option<OtelSettings>>;
  }
  ```

- [ ] **Step 1: Write failing tests** in `config.rs`

```rust
#[test] fn default_config_parses_with_otel_off()   // toml::from_str::<Config>(DEFAULT_CONFIG) ok; DEFAULT_CONFIG contains "[otel]" and "# endpoint = \"http://localhost:4318\""; otel.settings() == Ok(None)
#[test] fn otel_full_section_parses()              // endpoint "http://c:4317/", protocol "grpc", headers {"x-api-key"="k"}, sample_ratio 0.25
                                                   // → settings Some{endpoint "http://c:4317", Grpc, headers[x-api-key]=k, 0.25}
#[test] fn otel_blank_endpoint_is_off()            // endpoint = "  " → Ok(None)
#[test] fn otel_defaults_are_http_and_ratio_one()  // only endpoint set → HttpProtobuf, 1.0, no headers
#[test] fn otel_rejects_bad_values()               // "https://x" → Err mentioning "collector"; "ftp://x" → Err; ratio 1.5, -0.1, nan → Err
#[test] fn otel_unknown_protocol_fails_load()      // load() of protocol = "udp" → Error::Config
```

- [ ] **Step 2: Run and confirm they fail**

Run `cargo test -p tuido-core otel default_config_parses`. Expected: a compile error, because `OtelConfig` doesn't exist yet.

- [ ] **Step 3: Implement**

Insert the `[otel]` block before `[tui]` in `DEFAULT_CONFIG`. Take it from the spec, with one comment line above it: `# OpenTelemetry export of spans, metrics and logs. Off unless endpoint is set.`

In `docs/config.md`:
- Update the default file.
- Add rows for `otel.endpoint`, `otel.protocol`, `otel.headers` and `otel.sample_ratio`. They are used by all three binaries.
- Add a "Telemetry" section covering:
  - The env vars that are not read.
  - Plain http only.
  - The `OTEL_EXPORTER_OTLP_HEADERS` caveat.
  - What is never exported.
  - "Seeing it locally": run any OTLP collector on :4318, for example `docker run --rm -p 4317:4317 -p 4318:4318 otel/opentelemetry-collector` (its debug exporter prints what arrives) or Jaeger all-in-one, then set `endpoint = "http://localhost:4318"`.

- [ ] **Step 4: Run and confirm they pass**

Run `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`. Expected: everything passes. If any `Eq` bound on `Config` was relied on, the compiler names it; drop the bound.

- [ ] **Step 5: Commit**

Commit message: `feat(core): [otel] config section`.

---

### Task 2: `tuido_core::telemetry`: providers, subscriber, Guard, test support

**Files:**
- Modify: `Cargo.toml` (workspace deps), `crates/tuido-core/Cargo.toml`.
- Create: `crates/tuido-core/src/telemetry.rs`, with unit tests in the same file.
- Create: `crates/tuido-core/src/telemetry/test_support.rs`, compiled only with `feature = "test-support"`.
- Modify: `crates/tuido-core/src/lib.rs` to add `pub mod telemetry;`.
- Modify: `docs/architecture.md` to add a "Telemetry" section: what each process exports, the target filter, flush before exec, and the privacy rule.

**Interfaces:**
- Workspace deps, pinned:
  ```toml
  opentelemetry = { version = "0.33.1", default-features = false, features = ["trace", "metrics", "logs"] }
  opentelemetry_sdk = { version = "0.33.1", default-features = false, features = ["trace", "metrics", "logs", "internal-logs"] }
  opentelemetry-otlp = { version = "0.33.1", default-features = false, features = ["trace", "metrics", "logs", "internal-logs", "http-proto", "reqwest-blocking-client", "grpc-tonic"] }
  opentelemetry-appender-tracing = { version = "0.33.1", default-features = false }
  tracing-opentelemetry = { version = "0.34.0", default-features = false }
  opentelemetry-proto = { version = "0.33.1", default-features = false, features = ["gen-tonic-messages", "trace", "metrics", "logs"] }
  prost = "0.14"
  ```
  This set was checked to build together with no rustls, ring, aws-lc or openssl in the tree.
- `tuido-core` deps: the first five, plus `tracing` and `tracing-subscriber` (both `workspace = true`), plus `tokio` with the `rt-multi-thread` feature added for the gRPC runtime. Add the feature `test-support = ["opentelemetry_sdk/testing", "dep:opentelemetry-proto", "dep:prost"]`, with those last two as optional deps.
- Produces in `telemetry`:
  ```rust
  pub const EXPORT_TIMEOUT: Duration = Duration::from_secs(2);
  pub enum LocalLog { Stderr { default_level: &'static str, ansi: bool }, Off }
  /// Install the global subscriber (and, when enabled, global tracer/meter/logger providers).
  pub fn init(config: &Config, service_name: &'static str, local: LocalLog) -> crate::Result<Guard>;
  pub struct Guard { /* Option<Providers> */ }   // Drop: Providers::shutdown
  /// force_flush every installed provider; no-op when disabled.
  pub fn flush();
  pub(crate) struct Providers { tracer: SdkTracerProvider, meter: SdkMeterProvider, logger: SdkLoggerProvider, rt: Option<tokio::runtime::Runtime> }
  impl Providers { pub(crate) fn shutdown(self); }  // the three shutdowns, then rt.shutdown_background()
  pub(crate) fn build_providers(s: &OtelSettings, service_name: &'static str) -> crate::Result<Providers>;
  fn resource(service_name: &'static str) -> Resource;          // builder_empty + service.name + service.version
  fn signal_url(base: &str, signal: &str) -> String;            // http only: "<base>/v1/<signal>"; gRPC uses base as-is
  fn exported_target(target: &str) -> bool;                     // target.starts_with("tuido")
  #[derive(Default)] struct WarnOnce(AtomicBool);
  impl WarnOnce { fn allow(&self, target: &str, level: Level) -> bool; }
  ```
- `init` details:
  - Local filter directive: `TUIDO_LOG` if set, else `config.log.level`, else `default_level`.
  - fmt layer: stderr, with `ansi`, filtered by that directive AND by `WarnOnce` for targets starting with `opentelemetry`.
  - When enabled, two more layers:
    - Span layer: `tracing_opentelemetry::layer().with_tracer(..)`, filtered by `exported_target(target) && level <= INFO`.
    - Log layer: `OpenTelemetryTracingBridge`, filtered by `exported_target` AND the directive.
  - Also when enabled, `opentelemetry::global::set_meter_provider` and `set_tracer_provider`.
  - `flush()` reaches the providers through a `static OnceLock` holding clones.
- `build_providers` details:
  - Tracer: sampler `ParentBased(TraceIdRatioBased(ratio))`, batch exporter.
  - Meter: periodic reader, at the SDK default 60 s.
  - Logger: batch exporter.
  - Every exporter gets `with_timeout(EXPORT_TIMEOUT)`, the endpoint, and the headers: `with_headers` for HTTP, a `MetadataMap` via `with_metadata` for gRPC.
  - gRPC: build a `new_multi_thread().worker_threads(1).thread_name("tuido-otel").enable_all()` runtime and build the exporters under `rt.enter()`.
- Produces in `test_support`, which Tasks 3–6 use:
  ```rust
  pub struct FakeCollector { .. }            // std TcpListener on 127.0.0.1:0 + thread; HTTP/1.1 keep-alive; reads Content-Length body
  pub struct Export { pub path: String, pub headers: Vec<(String, String)>, pub body: Vec<u8> }
  pub struct SpanRecord { pub service: String, pub name: String, pub trace_id: Vec<u8>, pub span_id: Vec<u8>,
                          pub parent_span_id: Vec<u8>, pub attributes: Vec<(String, String)> }
  impl FakeCollector {
      pub fn start() -> FakeCollector;       // answers every POST "200 OK", empty body
      pub fn stalled() -> FakeCollector;     // reads requests, never answers
      pub fn endpoint(&self) -> String;      // "http://127.0.0.1:<port>"
      pub fn exports(&self) -> Vec<Export>;
      pub fn spans(&self) -> Vec<SpanRecord>;  // prost-decodes ExportTraceServiceRequest from /v1/traces bodies
      pub fn any_body_contains(&self, needle: &str) -> bool;
      pub fn wait_until(&self, timeout: Duration, pred: impl Fn(&FakeCollector) -> bool) -> bool;
  }
  /// Thread-default subscriber with an in-memory span exporter and the same span-layer
  /// filter as init. Needs a current-thread runtime in async tests (#[tokio::test] default).
  pub struct SpanCapture { .. }
  impl SpanCapture { pub fn start() -> SpanCapture; pub fn finish(self) -> Vec<opentelemetry_sdk::trace::SpanData>; }
  ```
  `tuido-core`'s own `[dev-dependencies]` enable `test-support` on itself (`tuido-core = { path = ".", features = ["test-support"] }`), so a plain `cargo test --workspace` compiles and runs these tests.

- [ ] **Step 1: Write failing tests** in `telemetry.rs`

```rust
#[test] fn signal_url_appends_v1_path()   // ("http://h:4318","traces")→"http://h:4318/v1/traces"; ("http://h/otel","metrics")→"http://h/otel/v1/metrics"
#[test] fn only_tuido_targets_are_exported() // true: "tuido", "tuido::commands", "tuido_service::server"; false: "rmcp::service", "opentelemetry_sdk", "hyper", "tokio"
#[test] fn sdk_errors_pass_once()         // allow("opentelemetry_sdk", ERROR)==true, then false; allow("opentelemetry-otlp", WARN)==false after;
                                           // allow("opentelemetry_sdk", DEBUG)==false; allow("tuido_service", WARN)==true twice
#[test] fn resource_names_the_service()   // resource("tuido-mcp"): service.name=tuido-mcp, service.version=CARGO_PKG_VERSION, no other keys
#[test] fn http_export_reaches_collector_with_headers()
    // FakeCollector::start; build_providers(http, headers {"x-api-key":"k"}, "tuido-test"); tracer.in_span("probe"); counter "probe.count" add 1;
    // providers.shutdown(); spans() has name "probe", service "tuido-test"; exports() paths ⊇ {"/v1/traces","/v1/metrics"}; every export has header x-api-key: k
#[test] fn http_providers_shut_down_quickly_with_stalled_collector()
    // FakeCollector::stalled; emit a span + counter; shutdown() returns in < 3*EXPORT_TIMEOUT + 1 s
#[test] fn grpc_providers_build_without_a_collector()
    // endpoint = closed port (bind 127.0.0.1:0, read port, drop listener), Grpc; build ok; emit span; shutdown() < 8 s; no panic
```

- [ ] **Step 2: Run and confirm they fail**

Run `cargo test -p tuido-core --features test-support telemetry`. Expected: a compile error, because the module doesn't exist yet.

- [ ] **Step 3: Implement to the interfaces above, then write the architecture.md section**

- [ ] **Step 4: Run and confirm they pass**

Run `cargo test --workspace --all-features && cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo build --workspace`. Expected: all pass, with 7 new telemetry tests.

- [ ] **Step 5: Commit**

Commit message: `feat(core): telemetry module (OTLP providers, subscriber, flush)`.

---

### Task 3: Trace context across the socket

**Files:**
- Modify: `crates/tuido-core/src/protocol.rs`: `Envelope.traceparent`, `Request::kind`, `Request::list_key`, `ErrorCode::as_str`, and tests.
- Modify: `crates/tuido-core/src/telemetry.rs`: the two propagation functions and tests.
- Modify: `crates/tuido-core/src/client.rs`: `call` fills `traceparent`, with a test.
- Modify: every `Envelope { .. }` literal the compiler flags, adding `traceparent: None`.
- Modify: `docs/protocol.md`, the Framing section: the optional `traceparent` (W3C `00-<trace>-<span>-<flags>`), ignored when malformed.

**Interfaces:**
- Produces:
  ```rust
  pub struct Envelope { pub id: u64, pub actor: String, pub req: Request,
      #[serde(default, skip_serializing_if = "Option::is_none")] pub traceparent: Option<String> }
  impl Request { pub fn kind(&self) -> &'static str;            // variant name, e.g. "AddTodo"; exhaustive match, no wildcard
                 pub fn list_key(&self) -> Option<&ListKey>; }  // MoveList → Some(from); Ping/Version → None
  impl ErrorCode { pub fn as_str(self) -> &'static str; }       // the serde snake_case name
  // telemetry:
  pub fn current_traceparent() -> Option<String>;               // None when the current span has no valid OTel context
  pub fn set_remote_parent(span: &tracing::Span, traceparent: &str); // garbage → no-op
  ```
  Use `TraceContextPropagator::new()` directly, with a `HashMap` injector and extractor. Don't touch any global propagator.

- [ ] **Step 1: Write failing tests**

In `protocol.rs`:
```rust
#[test] fn envelope_traceparent_roundtrip()   // Some("00-…-01") survives to_string/from_str; the existing ping_envelope_wire stays byte-identical
#[test] fn envelope_without_traceparent_parses() // r#"{"id":1,"actor":"a","req":{"type":"Ping"}}"# → traceparent None
#[test] fn request_kind_and_list_key()        // AddTodo→"AddTodo" + its key; MoveList{from,to}→"MoveList", Some(&from); Ping→"Ping", None
#[test] fn error_code_as_str_matches_wire()   // for every ErrorCode: serde_json::to_string(&c) == format!("\"{}\"", c.as_str())
```
In `telemetry.rs`, using `SpanCapture`:
```rust
#[test] fn traceparent_none_without_otel() // no subscriber: current_traceparent() == None
#[test] fn remote_parent_joins_the_trace()
    // in span "tuido client": tp = current_traceparent().unwrap(); then span "tuido server" with set_remote_parent(&s, &tp), entered;
    // finish(): server.parent_span_id == client.span_id, same trace_id
#[test] fn set_remote_parent_ignores_garbage() // "nonsense" → server span is a root (invalid parent id), no panic
```
In `client.rs` (reuse the `fake_service_with` pattern, and read the raw envelope line):
```rust
#[tokio::test] async fn call_sends_traceparent_of_current_span()
    // SpanCapture::start(); within an entered tracing span with target "tuido_core": call Ping → envelope.traceparent Some, trace id == that span's;
    // outside any span → None
```

- [ ] **Step 2: Run and confirm they fail**

Run `cargo test -p tuido-core --features test-support traceparent request_kind error_code_as_str call_sends`. Expected: a compile error.

- [ ] **Step 3: Implement to the interfaces above, then update `docs/protocol.md`**

- [ ] **Step 4: Run and confirm they pass**

Run the Task 2 Step 4 commands. Expected: all pass.

- [ ] **Step 5: Commit**

Commit message: `feat(core): traceparent on Envelope, propagated by ServiceClient`.

---

### Task 4: Service spans, metrics, init and flush before exec

**Files:**
- Modify: `crates/tuido-service/Cargo.toml`.
  - Add `opentelemetry.workspace = true` and remove `tracing-subscriber`.
  - Dev-deps: add `tuido-core` with `features = ["test-support"]`, plus `opentelemetry_sdk`.
- Create: `crates/tuido-service/src/metrics.rs`, and register it in `lib.rs`.
- Modify: `crates/tuido-service/src/server.rs`.
  - `State` holds a `Metrics`.
  - `handle` adds the request span, the timing and the counters.
  - `connection` and `stream_events` add the up/down counters.
- Modify: `crates/tuido-service/src/main.rs`. Replace the `tracing_subscriber` block with `telemetry::init`, and call `telemetry::flush()` before exec.
- Create: `crates/tuido-service/tests/otel.rs`.

**Interfaces:**
- Consumes: `telemetry::{init, flush, LocalLog, set_remote_parent}`, `Request::{kind, list_key}`, `ErrorCode::as_str`, and `test_support::{FakeCollector, SpanCapture}`.
- Produces:
  ```rust
  // metrics.rs
  pub struct Metrics { requests: Counter<u64>, duration_ms: Histogram<f64>, todos_changed: Counter<u64>,
                       connections: UpDownCounter<i64>, subscribers: UpDownCounter<i64> }
  impl Metrics { pub fn new(meter: &opentelemetry::metrics::Meter) -> Metrics; }
  /// Decrements its counter on drop (connection or subscription ended).
  pub struct Live(UpDownCounter<i64>);
  // server.rs
  impl State { pub fn new(store: Store) -> State /* Metrics::new(&global::meter("tuido-service")) */ }
  /// "added" | "status" (UpdateTodo with status set) | "moved" | "deleted" | "linked" | "unlinked"; None otherwise.
  pub(crate) fn change_action(req: &Request) -> Option<&'static str>;
  ```
- Instrument names, with attributes:
  - `tuido.requests` and `tuido.request.duration` (unit `ms`), each by `request.type` and `outcome`.
  - `tuido.todos.changed`, by `action` and `status`. `status` is the effective status from the returned todo, left out for `deleted`.
  - `tuido.connections` and `tuido.subscribers`.
- `outcome` is `"ok"` or `ErrorCode::as_str()`.
- Request span: `info_span!("request", otel.name = kind, request.type = kind, actor, list.project, list.branch /* Empty when None */, outcome = Empty, error.code = Empty, otel.status_code = Empty)`. Before entering, call `set_remote_parent(&span, tp)` when `env.traceparent` is `Some`. The error message is never recorded.
- `Subscribe` goes through the same span and counters, even though it is handled in `connection`.
- `main.rs`:
  - Call `let _telemetry = telemetry::init(&cfg, "tuido-service", LocalLog::Stderr { default_level: "info", ansi: <stderr is a tty> })?;` **after** the `--daemon` branch and before the lock.
  - In the `Stop::Upgrade` arm, call `telemetry::flush()` right before `check_exec_format`/`exec`.
  - `_telemetry` drops when `run` returns, which flushes on SIGTERM.

- [ ] **Step 1: Write failing tests**

Unit tests in `server.rs`:
```rust
#[test] fn change_action_by_request()       // the six mappings above; UpdateTodo{title only}→None; GetList→None
#[tokio::test] async fn request_span_has_type_outcome_and_parent()
    // SpanCapture; parent tp from a capture span; handle(&state, Envelope{AddTodo title "Secret plan 7f3", traceparent: Some(tp)})
    // → one span named "AddTodo": attrs request.type=AddTodo, actor, list.project, outcome=ok; parent_span_id == tp's span; no attr value contains "Secret plan 7f3"
#[tokio::test] async fn refused_request_records_code_not_message()
    // todo A blocked by B (title "Blocker title 9c1"); UpdateTodo A status InProgress → Err invalid;
    // span outcome="invalid", error.code="invalid", otel.status_code ERROR; no attr or event contains "Blocker title 9c1"
```
Integration tests in `tests/otel.rs`. Spawn `env!("CARGO_BIN_EXE_tuido-service")` with `TUIDO_HOME=<tmp>`. Write `config.toml` with `[otel]\nendpoint = "<collector>"\nheaders = { "x-api-key" = "k" }`. Send stderr to `<tmp>/svc.log`. Stop with `kill -TERM <pid>` and wait for exit, as `autostart.rs` does. Use unique random strings for all todo text.
```rust
#[test] fn exports_spans_metrics_and_logs()
    // Ping, AddTodo, GetList, Subscribe then drop; SIGTERM; exit within 10 s
    // spans(): "AddTodo" and "GetList" with service "tuido-service"; paths include /v1/traces /v1/metrics /v1/logs;
    // any_body_contains each of tuido.requests, tuido.request.duration, tuido.todos.changed, tuido.connections, tuido.subscribers, "tuido-service listening"
    // every export has x-api-key: k
#[test] fn todo_text_never_exported()
    // child env TUIDO_LOG=trace; AddTodo(title T, note N, url U, description D); AddTodo(title B, blocks: first id); UpdateTodo first → in_progress (refused);
    // Search(query Q); SIGTERM; for s in [T,N,U,D,B,Q]: !any_body_contains(s)
#[test] fn stalled_collector_does_not_block()
    // FakeCollector::stalled; 20 Pings each answered < 200 ms; SIGTERM; exit within 10 s
#[test] fn export_errors_logged_once()
    // endpoint = closed port; 5 AddTodos; SIGTERM; svc.log lines containing "opentelemetry" == 1
#[test] fn env_vars_do_not_enable_export()
    // no [otel]; child env OTEL_EXPORTER_OTLP_ENDPOINT=<collector>, OTEL_TRACES_EXPORTER=otlp; AddTodo; SIGTERM; exports() is empty
#[test] fn upgrade_flushes_telemetry_before_exec()
    // copy the binary to <tmp>/bin (0755) as tests/upgrade.rs does; [service] upgrade_check_secs = 1 plus [otel];
    // AddTodo, then replace the binary; within 15 s a fresh connect answers Ping; spans() has "AddTodo" within 3 s of that.
    // (Exec lands at ~3 s, before the SDK's 5 s batch delay, so only the flush can deliver it.) Kill the child at the end.
```

- [ ] **Step 2: Run and confirm they fail**

Run `cargo test -p tuido-service`. Expected: a compile error on `Metrics`/`change_action`, or, if it compiles, the collector assertions fail.

- [ ] **Step 3: Implement to the interfaces above**

- [ ] **Step 4: Run and confirm they pass**

Run `cargo test --workspace --all-features` and the clippy command. Expected: all pass, including `upgrade.rs` and `autostart.rs`.

- [ ] **Step 5: Audit the existing log lines**

Run `grep -rn "tracing::\(trace\|debug\|info\|warn\|error\)!" crates/*/src`. Expected: no line passes a title, note, description, URL, query or service error message. Change any that does to an id.

- [ ] **Step 6: Commit**

Commit message: `feat(service): request spans, metrics and OTLP export`.

---

### Task 5: MCP tool-call spans and metrics

**Files:**
- Modify: `crates/tuido-mcp/Cargo.toml`. Add `opentelemetry.workspace = true` and remove `tracing-subscriber`. In dev-deps, add `tuido-core` with `test-support`.
- Modify: `crates/tuido-mcp/src/main.rs`:
  - Make `main` sync.
  - Call `telemetry::init(&cfg, "tuido-mcp", LocalLog::Stderr { default_level: "warn", ansi: false })`.
  - Then build a multi-thread runtime and `block_on` the existing body.
- Modify: `crates/tuido-mcp/src/server.rs`. Write `call_tool` by hand in the `#[tool_handler] impl ServerHandler` block; the macro skips generating a method that already exists.
- Modify: `crates/tuido-mcp/tests/stdio.rs`.

**Interfaces:**
- Consumes: `telemetry::{init, LocalLog}`, `test_support::FakeCollector`. `ServiceClient::call` already injects `traceparent` (Task 3).
- Produces:
  ```rust
  async fn call_tool(&self, request: CallToolRequestParams, context: RequestContext<RoleServer>)
      -> Result<CallToolResponse, ErrorData>;
  // body: span = info_span!("tool_call", otel.name = %name, tool = %name, outcome = Empty);
  //       ToolCallContext::new(self, request, context) → self.tool_router.call(tcc).instrument(span.clone()).await;
  //       record outcome; counter tuido.mcp.tool_calls{tool, outcome} += 1. Arguments are never recorded.
  fn tool_outcome(r: &Result<CallToolResponse, ErrorData>) -> &'static str;
  // "error" for Err or Complete(r) with is_error == Some(true); otherwise "ok"
  ```
  `tool_router` loses its `#[expect(dead_code)]` once `call_tool` reads it. The counter comes from `global::meter("tuido-mcp")`, created once in `TuidoMcp::new`.

- [ ] **Step 1: Write failing tests**

```rust
// server.rs
#[test] fn tool_outcome_classifies()  // Ok(CallToolResult::success(..).into())→"ok"; Ok(CallToolResult::error(..).into())→"error"; Err(ErrorData::internal_error(..))→"error"
// tests/stdio.rs (same harness as the existing test; service path nonexistent; config adds [otel] endpoint; NO log.level)
#[test] fn tool_calls_are_exported()
    // child env TUIDO_LOG unset; handshake; tools/call add_todo {title: "Mcp secret 41d"} (tool error: no service); close stdin; child exits within 10 s
    // collector: spans() has "add_todo" with service "tuido-mcp" and attr outcome=error; any_body_contains("tuido.mcp.tool_calls");
    // !any_body_contains("Mcp secret 41d"); stdout carried only JSON-RPC (the reader thread already asserts it)
```
Then add a second variant of the same flow with `TUIDO_LOG=trace` on the child. It asserts only that the title is absent, which covers `rmcp`'s own debug output.

- [ ] **Step 2: Run and confirm they fail**

Run `cargo test -p tuido-mcp`. Expected: a compile error on `tool_outcome`, or no `add_todo` span arrives.

- [ ] **Step 3: Implement to the interfaces above**

- [ ] **Step 4: Run and confirm they pass**

Run `cargo test --workspace --all-features` and the clippy command. Expected: all pass, and the existing tool-list test is unchanged.

- [ ] **Step 5: Commit**

Commit message: `feat(mcp): tool-call spans and metrics`.

---

### Task 6: CLI and TUI spans, flush before re-exec, manual check

**Files:**
- Modify: `crates/tuido-cli/Cargo.toml`. Add `tracing.workspace = true`, and in dev-deps add `tuido-core` with `test-support`.
- Modify: `crates/tuido-cli/src/main.rs`. Call `let _telemetry = telemetry::init(&config, "tuido", LocalLog::Off)?;` before `Runtime::new()`, so the runtime drops first. Wrap `commands::run` in the command span.
- Modify: `crates/tuido-cli/src/commands.rs` to add `command_name`.
- Modify: `crates/tuido-cli/src/tui/mod.rs`:
  - Instrument each `perform` future with the action span.
  - In `reexec`, call `telemetry::flush()` after `ratatui::restore()` and before `exec`.
- Modify: `crates/tuido-cli/src/tui/app.rs` to add `Action::name`.
- Modify: `crates/tuido-cli/tests/cli.rs`.
- Modify: `docs/cli-and-tui.md`, one line: with `[otel]` on, each command or TUI action is a span, see `docs/config.md`, and nothing is printed to the terminal.

**Interfaces:**
- Consumes: `telemetry::{init, flush, LocalLog}`, `test_support::FakeCollector`.
- Produces:
  ```rust
  pub fn command_name(c: &Command) -> &'static str;   // the clap subcommand name: "add", "ls", "move-list", …
  impl Action { pub fn name(&self) -> &'static str; } // "add", "status", "rename", "delete", "add_blocker", "set_url", …
  // spans: info_span!("command", otel.name = %format!("tuido {name}"), command = name, outcome = Empty)
  //        info_span!("tui_action", otel.name = %format!("tui {name}"), action = name)
  ```
  `outcome` is `"ok"` or `"error"`, never the error text. The TUI's background refetches (`GetList`/`GetActivity`) get no client span; they show up as root service spans.

- [ ] **Step 1: Write failing tests**

```rust
// commands.rs
#[test] fn command_names()   // Add{..}→"add", Ls→"ls", MoveList{..}→"move-list", Search{..}→"search"
// app.rs
#[test] fn action_names()    // Action::Add{..}→"add", SetStatus{..}→"status", AddBlocker{..}→"add_blocker"
// tests/cli.rs. Home::new_with(extra_config) appends "[otel]\nendpoint = …" to its config.
#[test] fn cli_command_and_service_request_share_a_trace()
    // `tuido add "Cli secret 8e2"` succeeds; stderr empty; then stop the service (SIGTERM the serve.lock pid, wait for it to exit)
    // spans(): c = "tuido add" (service "tuido"), s = "AddTodo" (service "tuido-service"); s.trace_id == c.trace_id;
    // s.parent_span_id belongs to a span of service "tuido" in that trace; !any_body_contains("Cli secret 8e2")
#[test] fn cli_with_stalled_collector_is_silent_and_quick()
    // FakeCollector::stalled; `tuido ls` exits 0 within 10 s; stderr is empty
```

- [ ] **Step 2: Run and confirm they fail**

Run `cargo test -p tuido-cli`. Expected: a compile error on `command_name` and `Action::name`.

- [ ] **Step 3: Implement to the interfaces above, then update `docs/cli-and-tui.md`**

- [ ] **Step 4: Run all four definition-of-done commands**

Run `cargo build --workspace && cargo test --workspace --all-features && cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo fmt --all --check`. Expected: all pass. Also run `cargo test --workspace` without `--all-features`, so the `test-support` gating is exercised as a normal build sees it.

- [ ] **Step 5: Manual check with a real collector** (temp `TUIDO_HOME`, never `~/.tuido`)

1. Start a collector:
   - With docker: `docker run --rm -p 4317:4317 -p 4318:4318 otel/opentelemetry-collector`.
   - Otherwise use any local OTLP collector.
2. Write `<tmp>/config.toml` with `[otel]\nendpoint = "http://localhost:4318"`.
3. Start the TUI: `hc run --bg --name c-tui -- env TUIDO_HOME=<tmp> <repo>/target/debug/tuido`.
4. Add a todo and toggle its status.
5. The collector's debug output shows:
   - `tui add` and `AddTodo` spans in one trace.
   - Metrics named `tuido.*`.
   - No todo title anywhere.
6. Switch to `protocol = "grpc"`, `endpoint = "http://localhost:4317"`. Restart the service with `kill $(cat <tmp>/serve.lock)` and run `tuido ls`. The `tuido ls` and `GetList` spans arrive over gRPC.
7. Stop the collector and use the TUI. It stays responsive and prints nothing.
8. Clean up with `hc rm c-tui` and kill the service pid in `<tmp>/serve.lock`.

- [ ] **Step 6: Commit**

Commit message: `feat(cli): command and TUI action spans, flush before re-exec`.
