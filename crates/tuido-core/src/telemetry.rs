//! OpenTelemetry export and the global `tracing` subscriber.
//!
//! Off unless `[otel] endpoint` is set: then `init` adds a span layer and a
//! log layer to the subscriber and installs the global tracer and meter
//! providers. Only `tuido*` targets reach OTLP. See docs/architecture.md.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue};
use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::tonic_types::metadata::MetadataMap;
use opentelemetry_otlp::{
    LogExporter, MetricExporter, Protocol, SpanExporter, WithExportConfig, WithHttpConfig,
    WithTonicConfig,
};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
use tracing::{Level, Metadata};
use tracing_subscriber::filter::{EnvFilter, FilterExt, FilterFn, filter_fn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Layer, Registry};

use crate::config::{Config, OtelProtocol, OtelSettings};
use crate::{Error, Result};

#[cfg(feature = "test-util")]
pub mod test_support;

/// Timeout of every OTLP export request.
pub const EXPORT_TIMEOUT: Duration = Duration::from_secs(2);

/// Directive for the OTLP log layer when there is no local log.
const OFF_DEFAULT_LEVEL: &str = "info";

/// Where the process's own log goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalLog {
    /// Human-readable lines on stderr, filtered by `TUIDO_LOG`, then
    /// `log.level`, then `default_level`.
    Stderr {
        default_level: &'static str,
        ansi: bool,
    },
    /// No local log at all (the CLI and TUI own the terminal).
    Off,
}

/// Clones of the installed providers, for `flush`.
static INSTALLED: OnceLock<(SdkTracerProvider, SdkMeterProvider, SdkLoggerProvider)> =
    OnceLock::new();

/// Install the global subscriber (and, when enabled, global tracer/meter/logger providers).
///
/// Call outside any tokio runtime and drop the `Guard` outside it too. An
/// invalid `[otel]` value is `Error::Telemetry`; an unreachable endpoint is
/// not an error. A second call keeps the first subscriber.
pub fn init(config: &Config, service_name: &'static str, local: LocalLog) -> Result<Guard> {
    let settings = config.otel.settings()?;
    let default_level = match local {
        LocalLog::Stderr { default_level, .. } => default_level,
        LocalLog::Off => OFF_DEFAULT_LEVEL,
    };
    let directive = || {
        EnvFilter::try_from_env("TUIDO_LOG").unwrap_or_else(|_| {
            EnvFilter::new(config.log.level.as_deref().unwrap_or(default_level))
        })
    };

    let mut layers: Vec<Box<dyn Layer<Registry> + Send + Sync>> = Vec::new();
    if let LocalLog::Stderr { ansi, .. } = local {
        let warn_once = WarnOnce::default();
        let sdk_once = filter_fn(move |m: &Metadata<'_>| warn_once.allow(m.target(), *m.level()));
        layers.push(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(ansi)
                .with_filter(directive().and(sdk_once))
                .boxed(),
        );
    }

    let providers = match &settings {
        Some(s) => Some(build_providers(s, service_name)?),
        None => None,
    };
    if let Some(p) = &providers {
        layers.push(
            tracing_opentelemetry::layer()
                .with_tracer(p.tracer.tracer("tuido"))
                .with_filter(span_filter())
                .boxed(),
        );
        let exported = filter_fn(|m: &Metadata<'_>| exported_target(m.target()));
        layers.push(
            OpenTelemetryTracingBridge::new(&p.logger)
                .with_filter(directive().and(exported))
                .boxed(),
        );
        opentelemetry::global::set_tracer_provider(p.tracer.clone());
        opentelemetry::global::set_meter_provider(p.meter.clone());
        let _ = INSTALLED.set((p.tracer.clone(), p.meter.clone(), p.logger.clone()));
    }
    // Fails only when a global subscriber is already set; keep that one.
    let _ = tracing_subscriber::registry().with(layers).try_init();
    Ok(Guard { providers })
}

/// Owns the providers; dropping it flushes and shuts them down.
#[must_use = "dropping the Guard shuts telemetry down"]
pub struct Guard {
    providers: Option<Providers>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(p) = self.providers.take() {
            p.shutdown();
        }
    }
}

/// force_flush every installed provider; no-op when disabled.
///
/// Call before `exec`: unlike shutdown, a failed exec keeps exporting.
pub fn flush() {
    if let Some((tracer, meter, logger)) = INSTALLED.get() {
        let _ = tracer.force_flush();
        let _ = meter.force_flush();
        let _ = logger.force_flush();
    }
}

pub(crate) struct Providers {
    tracer: SdkTracerProvider,
    meter: SdkMeterProvider,
    logger: SdkLoggerProvider,
    /// The gRPC exporters' runtime; `None` for HTTP.
    rt: Option<tokio::runtime::Runtime>,
}

impl Providers {
    /// Shut down the three providers (each flushes first), then the runtime.
    pub(crate) fn shutdown(self) {
        // Failures are already reported through the SDK's internal log.
        let _ = self.tracer.shutdown();
        let _ = self.meter.shutdown();
        let _ = self.logger.shutdown();
        if let Some(rt) = self.rt {
            rt.shutdown_background();
        }
    }
}

/// Build the exporters and providers for `s`. Endpoint, protocol, headers,
/// timeout and resource are all set in code, so the `OTEL_*` env vars can't
/// change them.
pub(crate) fn build_providers(s: &OtelSettings, service_name: &'static str) -> Result<Providers> {
    let headers = header_map(&s.headers)?;
    let (spans, metrics, logs, rt) = match s.protocol {
        OtelProtocol::HttpProtobuf => {
            let h: HashMap<String, String> = s
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let spans = SpanExporter::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .with_endpoint(signal_url(&s.endpoint, "traces"))
                .with_timeout(EXPORT_TIMEOUT)
                .with_headers(h.clone())
                .build()
                .map_err(build_error)?;
            let metrics = MetricExporter::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .with_endpoint(signal_url(&s.endpoint, "metrics"))
                .with_timeout(EXPORT_TIMEOUT)
                .with_headers(h.clone())
                .build()
                .map_err(build_error)?;
            let logs = LogExporter::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .with_endpoint(signal_url(&s.endpoint, "logs"))
                .with_timeout(EXPORT_TIMEOUT)
                .with_headers(h)
                .build()
                .map_err(build_error)?;
            (spans, metrics, logs, None)
        }
        OtelProtocol::Grpc => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("tuido-otel")
                .enable_all()
                .build()?;
            let built = {
                let _enter = rt.enter();
                let metadata = || MetadataMap::from_headers(headers.clone());
                SpanExporter::builder()
                    .with_tonic()
                    .with_protocol(Protocol::Grpc)
                    .with_endpoint(s.endpoint.clone())
                    .with_timeout(EXPORT_TIMEOUT)
                    .with_metadata(metadata())
                    .build()
                    .and_then(|spans| {
                        MetricExporter::builder()
                            .with_tonic()
                            .with_protocol(Protocol::Grpc)
                            .with_endpoint(s.endpoint.clone())
                            .with_timeout(EXPORT_TIMEOUT)
                            .with_metadata(metadata())
                            .build()
                            .map(|metrics| (spans, metrics))
                    })
                    .and_then(|(spans, metrics)| {
                        LogExporter::builder()
                            .with_tonic()
                            .with_protocol(Protocol::Grpc)
                            .with_endpoint(s.endpoint.clone())
                            .with_timeout(EXPORT_TIMEOUT)
                            .with_metadata(metadata())
                            .build()
                            .map(|logs| (spans, metrics, logs))
                    })
            };
            match built {
                Ok((spans, metrics, logs)) => (spans, metrics, logs, Some(rt)),
                Err(e) => {
                    rt.shutdown_background();
                    return Err(build_error(e));
                }
            }
        }
    };

    let res = resource(service_name);
    let tracer = SdkTracerProvider::builder()
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
            s.sample_ratio,
        ))))
        .with_batch_exporter(spans)
        .with_resource(res.clone())
        .build();
    let meter = SdkMeterProvider::builder()
        .with_periodic_exporter(metrics)
        .with_resource(res.clone())
        .build();
    let logger = SdkLoggerProvider::builder()
        .with_batch_exporter(logs)
        .with_resource(res)
        .build();
    Ok(Providers {
        tracer,
        meter,
        logger,
        rt,
    })
}

fn build_error(e: opentelemetry_otlp::ExporterBuildError) -> Error {
    Error::Telemetry(e.to_string())
}

/// Validate `[otel] headers` as HTTP header names and values. Values are
/// never echoed: they are usually credentials.
fn header_map(headers: &BTreeMap<String, String>) -> Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|_| Error::Telemetry(format!("invalid header name {k:?}")))?;
        let value = HeaderValue::from_str(v)
            .map_err(|_| Error::Telemetry(format!("invalid value for header {k:?}")))?;
        map.insert(name, value);
    }
    Ok(map)
}

/// `service.name` and `service.version`, nothing else (no env, no detectors).
fn resource(service_name: &'static str) -> Resource {
    Resource::builder_empty()
        .with_service_name(service_name)
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
        .build()
}

/// The HTTP URL of one signal. gRPC uses the base endpoint as-is.
fn signal_url(base: &str, signal: &str) -> String {
    format!("{base}/v1/{signal}")
}

/// Only events and spans of tuido's own crates reach OTLP.
fn exported_target(target: &str) -> bool {
    target.starts_with("tuido")
}

/// The span layer's filter: `tuido*` targets at INFO and above, whatever
/// `log.level` is.
pub(crate) fn span_filter() -> FilterFn {
    fn spans(m: &Metadata<'_>) -> bool {
        exported_target(m.target()) && *m.level() <= Level::INFO
    }
    FilterFn::new(spans as fn(&Metadata<'_>) -> bool)
}

/// Lets the SDK's own events (targets starting with `opentelemetry`) reach
/// the local log once, at WARN or above. Other targets pass.
#[derive(Default)]
struct WarnOnce(AtomicBool);

impl WarnOnce {
    fn allow(&self, target: &str, level: Level) -> bool {
        if !target.starts_with("opentelemetry") {
            return true;
        }
        level <= Level::WARN && !self.0.swap(true, Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry::trace::Tracer as _;
    use tracing::Level;

    use super::test_support::FakeCollector;
    use super::*;
    use crate::config::{OtelProtocol, OtelSettings};

    fn settings(
        endpoint: String,
        protocol: OtelProtocol,
        headers: &[(&str, &str)],
    ) -> OtelSettings {
        OtelSettings {
            endpoint,
            protocol,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
            sample_ratio: 1.0,
        }
    }

    fn emit(p: &Providers) {
        p.tracer.tracer("tuido-test").in_span("probe", |_| {});
        p.meter
            .meter("tuido-test")
            .u64_counter("probe.count")
            .build()
            .add(1, &[]);
    }

    #[test]
    fn signal_url_appends_v1_path() {
        assert_eq!(
            signal_url("http://h:4318", "traces"),
            "http://h:4318/v1/traces"
        );
        assert_eq!(
            signal_url("http://h/otel", "metrics"),
            "http://h/otel/v1/metrics"
        );
    }

    #[test]
    fn only_tuido_targets_are_exported() {
        for t in ["tuido", "tuido::commands", "tuido_service::server"] {
            assert!(exported_target(t), "{t}");
        }
        for t in ["rmcp::service", "opentelemetry_sdk", "hyper", "tokio"] {
            assert!(!exported_target(t), "{t}");
        }
    }

    #[test]
    fn sdk_errors_pass_once() {
        let w = WarnOnce::default();
        assert!(w.allow("opentelemetry_sdk", Level::ERROR));
        assert!(!w.allow("opentelemetry_sdk", Level::ERROR));
        assert!(!w.allow("opentelemetry-otlp", Level::WARN));
        assert!(!w.allow("opentelemetry_sdk", Level::DEBUG));
        assert!(w.allow("tuido_service", Level::WARN));
        assert!(w.allow("tuido_service", Level::WARN));
    }

    #[test]
    fn resource_names_the_service() {
        let r = resource("tuido-mcp");
        let mut kv: Vec<(String, String)> = r
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        kv.sort();
        assert_eq!(
            kv,
            vec![
                ("service.name".to_string(), "tuido-mcp".to_string()),
                (
                    "service.version".to_string(),
                    env!("CARGO_PKG_VERSION").to_string()
                ),
            ]
        );
    }

    #[test]
    fn http_export_reaches_collector_with_headers() {
        let c = FakeCollector::start();
        let s = settings(
            c.endpoint(),
            OtelProtocol::HttpProtobuf,
            &[("x-api-key", "k")],
        );
        let p = build_providers(&s, "tuido-test").unwrap();
        emit(&p);
        p.shutdown();

        let spans = c.spans();
        assert!(
            spans
                .iter()
                .any(|s| s.name == "probe" && s.service == "tuido-test"),
            "{spans:?}"
        );
        let exports = c.exports();
        let paths: Vec<&str> = exports.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"/v1/traces"), "{paths:?}");
        assert!(paths.contains(&"/v1/metrics"), "{paths:?}");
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
    fn http_providers_shut_down_quickly_with_stalled_collector() {
        let c = FakeCollector::stalled();
        let s = settings(c.endpoint(), OtelProtocol::HttpProtobuf, &[]);
        let p = build_providers(&s, "tuido-test").unwrap();
        emit(&p);
        let start = Instant::now();
        p.shutdown();
        let took = start.elapsed();
        assert!(
            took < 3 * EXPORT_TIMEOUT + Duration::from_secs(1),
            "{took:?}"
        );
    }

    #[test]
    fn grpc_providers_build_without_a_collector() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let s = settings(format!("http://127.0.0.1:{port}"), OtelProtocol::Grpc, &[]);
        let p = build_providers(&s, "tuido-test").unwrap();
        emit(&p);
        let start = Instant::now();
        p.shutdown();
        let took = start.elapsed();
        assert!(took < Duration::from_secs(8), "{took:?}");
    }

    #[test]
    fn invalid_headers_fail_build() {
        for (k, v) in [("bad name", "v"), ("x-ok", "bad\nvalue")] {
            for protocol in [OtelProtocol::HttpProtobuf, OtelProtocol::Grpc] {
                let s = settings("http://127.0.0.1:1".into(), protocol, &[(k, v)]);
                let e = build_providers(&s, "tuido-test").err();
                assert!(
                    matches!(e, Some(crate::Error::Telemetry(_))),
                    "{k:?}={v:?} {protocol:?}"
                );
            }
        }
    }
}
