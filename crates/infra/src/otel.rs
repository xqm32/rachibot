//! Lightweight OpenTelemetry traces (`OTLP/HTTP` protobuf) and tracing subscriber setup.
//!
//! Automatically activates only when `OTEL_EXPORTER_OTLP_ENDPOINT` or
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is configured (unless disabled by
//! `OTEL_SDK_DISABLED=true` or `OTEL_TRACES_EXPORTER=none`). When inactive, no SDK provider,
//! queues, or background tasks are allocated.

use std::io::IsTerminal;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use opentelemetry::KeyValue;
use opentelemetry::propagation::{Extractor, TextMapPropagator as _};
use opentelemetry::trace::TraceContextExt as _;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::{Protocol, SpanExporter, WithExportConfig as _, WithHttpConfig as _};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use opentelemetry_sdk::trace::{BatchConfigBuilder, SdkTracerProvider};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{Layer, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::config::{LogFormat, ServerConfig};
use crate::http::build_otel_client;

const OTEL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const OTEL_EXPORT_TIMEOUT: Duration = Duration::from_secs(4);
const BATCH_QUEUE_SIZE: usize = 256;
const BATCH_EXPORT_SIZE: usize = 64;

static OTEL_ACTIVE: AtomicBool = AtomicBool::new(false);

fn shutdown_provider_blocking(provider: SdkTracerProvider) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(move || {
            let _ = provider.shutdown();
        });
    } else {
        let _ = provider.shutdown();
    }
}

/// Guard holding the optional [`SdkTracerProvider`] for graceful span flushing on exit.
#[derive(Debug, Default)]
pub struct TelemetryGuard {
    provider: Option<SdkTracerProvider>,
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        OTEL_ACTIVE.store(false, Ordering::Release);
        if let Some(provider) = self.provider.take() {
            shutdown_provider_blocking(provider);
        }
    }
}

impl TelemetryGuard {
    /// Returns `true` when OpenTelemetry trace export is active.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.provider.is_some()
    }

    /// Flushes pending spans with the default bounded timeout on a blocking worker.
    pub async fn shutdown(self) {
        self.shutdown_with_timeout(OTEL_SHUTDOWN_TIMEOUT).await;
    }

    /// Flushes pending spans within `timeout` on a blocking worker so single-threaded
    /// runtimes (`TOKIO_WORKER_THREADS=0`) cannot deadlock during shutdown.
    pub async fn shutdown_with_timeout(mut self, timeout: Duration) {
        OTEL_ACTIVE.store(false, Ordering::Release);
        let Some(provider) = self.provider.take() else {
            return;
        };
        match tokio::time::timeout(
            timeout,
            tokio::task::spawn_blocking(move || provider.shutdown()),
        )
        .await
        {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(err))) => {
                tracing::warn!(error = %err, "opentelemetry tracer provider shutdown error");
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "opentelemetry shutdown worker join failed");
            }
            Err(_) => {
                tracing::warn!(
                    timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                    "opentelemetry tracer provider shutdown timed out"
                );
            }
        }
    }
}

fn install_panic_hook_once() {
    static PANIC_HOOK: std::sync::Once = std::sync::Once::new();
    PANIC_HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            let thread_name = thread.name().unwrap_or("unnamed");
            let location = info
                .location()
                .map_or_else(|| "unknown".to_string(), ToString::to_string);
            let panic = rb_core::panic_payload_message(info.payload());
            tracing::error!(thread = thread_name, location = %location, panic, "panic occurred");
            prev(info);
        }));
    });
}

fn fmt_layer<S>(use_json: bool) -> Box<dyn Layer<S> + Send + Sync>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    if use_json {
        tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(true)
            .with_writer(std::io::stderr)
            .boxed()
    } else {
        tracing_subscriber::fmt::layer()
            .compact()
            .with_ansi(false)
            .with_target(false)
            .with_writer(std::io::stderr)
            .boxed()
    }
}

fn build_resource(server: &ServerConfig) -> Resource {
    Resource::builder()
        .with_service_name(server.otel_service_name.clone())
        .with_attribute(KeyValue::new(
            "service.version",
            server.otel_service_version.clone(),
        ))
        .build()
}

fn build_tracer_provider(
    server: &ServerConfig,
    http_client: reqwest::Client,
) -> Result<SdkTracerProvider, String> {
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());

    let exporter = SpanExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpBinary)
        .with_timeout(OTEL_EXPORT_TIMEOUT)
        .with_http_client(http_client)
        .build()
        .map_err(|e| format!("build otlp span exporter: {e}"))?;

    let batch_cfg = BatchConfigBuilder::default()
        .with_max_queue_size(BATCH_QUEUE_SIZE)
        .with_max_export_batch_size(BATCH_EXPORT_SIZE)
        .with_max_export_timeout(OTEL_EXPORT_TIMEOUT)
        .build();
    let processor = BatchSpanProcessor::builder(exporter, opentelemetry_sdk::runtime::Tokio)
        .with_batch_config(batch_cfg)
        .build();

    Ok(SdkTracerProvider::builder()
        .with_span_processor(processor)
        .with_resource(build_resource(server))
        .build())
}

fn init_fmt_only(use_json: bool, targets: Targets) -> TelemetryGuard {
    OTEL_ACTIVE.store(false, Ordering::Release);
    let _ = tracing_subscriber::registry()
        .with(fmt_layer(use_json))
        .with(targets)
        .try_init();
    TelemetryGuard::default()
}

/// Initializes process-wide tracing (`tracing_subscriber`) and optional OpenTelemetry OTLP
/// trace export using centralized settings from [`ServerConfig`].
///
/// Must be called inside a Tokio runtime context when `enable_otel` is `true`.
pub fn init_tracing(server: &ServerConfig, enable_otel: bool) -> TelemetryGuard {
    install_panic_hook_once();
    let targets = server
        .log_level
        .trim()
        .parse::<Targets>()
        .unwrap_or_else(|_| Targets::new().with_default(tracing::Level::INFO));
    let use_json = match server.log_format {
        LogFormat::Json => true,
        LogFormat::Pretty => false,
        LogFormat::Auto => !std::io::stderr().is_terminal(),
    };

    if !enable_otel {
        return init_fmt_only(use_json, targets);
    }

    let client = match build_otel_client() {
        Ok(c) => c,
        Err(err) => {
            let guard = init_fmt_only(use_json, targets);
            tracing::warn!(
                error = %err,
                "OpenTelemetry HTTP client init failed; falling back to fmt-only logs"
            );
            return guard;
        }
    };

    match build_tracer_provider(server, client) {
        Ok(provider) => {
            let otel_targets = Targets::new()
                .with_target("rachibot", tracing::Level::DEBUG)
                .with_target("rb_edge", tracing::Level::DEBUG)
                .with_target("rb_engine", tracing::Level::DEBUG)
                .with_target("rb_skills", tracing::Level::DEBUG)
                .with_target("rb_infra", tracing::Level::DEBUG)
                .with_target("rb_store", tracing::Level::DEBUG)
                .with_target("rb_core", tracing::Level::DEBUG);
            let otel_layer = tracing_opentelemetry::layer()
                .with_tracer(provider.tracer("rachibot"))
                .with_filter(otel_targets);
            let init_ok = tracing_subscriber::registry()
                .with(fmt_layer(use_json).with_filter(targets))
                .with(otel_layer)
                .try_init()
                .is_ok();
            if init_ok {
                opentelemetry::global::set_tracer_provider(provider.clone());
                OTEL_ACTIVE.store(true, Ordering::Release);
                TelemetryGuard {
                    provider: Some(provider),
                }
            } else {
                shutdown_provider_blocking(provider);
                TelemetryGuard::default()
            }
        }
        Err(err) => {
            let guard = init_fmt_only(use_json, targets);
            tracing::warn!(
                error = %err,
                "OpenTelemetry traces init failed; falling back to fmt-only logs"
            );
            guard
        }
    }
}

struct HeaderFnExtractor<'a, F>(F, PhantomData<&'a ()>);

impl<'a, F> Extractor for HeaderFnExtractor<'a, F>
where
    F: Fn(&str) -> Option<&'a str>,
{
    fn get(&self, key: &str) -> Option<&str> {
        (self.0)(key)
    }

    fn keys(&self) -> Vec<&str> {
        vec!["traceparent", "tracestate"]
    }
}

/// Extracts the 32-hex `trace_id` from incoming W3C `traceparent` headers without mutating a span.
pub fn extract_trace_id_from_headers<'a, F>(get_header: F) -> Option<String>
where
    F: Fn(&str) -> Option<&'a str>,
{
    get_header("traceparent")?;
    let extractor = HeaderFnExtractor(get_header, PhantomData);
    let parent_cx = TraceContextPropagator::new().extract(&extractor);
    let sc = parent_cx.span().span_context().clone();
    sc.is_valid().then(|| sc.trace_id().to_string())
}

/// Returns the active 32-hex `trace_id` attached to `span` when an OpenTelemetry context exists.
pub fn span_trace_id(span: &tracing::Span) -> Option<String> {
    if !OTEL_ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    let sc = span.context().span().span_context().clone();
    sc.is_valid().then(|| sc.trace_id().to_string())
}

/// Returns the active 32-hex `trace_id` of the current `tracing` span, if any.
pub fn current_trace_id() -> Option<String> {
    span_trace_id(&tracing::Span::current())
}

/// Records the active OpenTelemetry `trace_id` onto `span`'s `trace_id` field when available.
pub fn record_span_trace_id(span: &tracing::Span) {
    if let Some(tid) = span_trace_id(span) {
        span.record("trace_id", tid.as_str());
    }
}

/// Extracts an incoming W3C `traceparent` / `tracestate` context, attaches it as the parent
/// of `span` when `OTel` is active and the header is valid, and returns the 32-hex `trace_id`.
pub fn set_parent_from_headers<'a, F>(span: &tracing::Span, get_header: F) -> Option<String>
where
    F: Fn(&str) -> Option<&'a str>,
{
    get_header("traceparent")?;
    let extractor = HeaderFnExtractor(get_header, PhantomData);
    let parent_cx = TraceContextPropagator::new().extract(&extractor);
    let sc = parent_cx.span().span_context().clone();
    if sc.is_valid() {
        let trace_id = sc.trace_id().to_string();
        if OTEL_ACTIVE.load(Ordering::Acquire) {
            let _ = span.set_parent(parent_cx);
        }
        Some(trace_id)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_extractor_parses_valid_traceparent_and_ignores_invalid() {
        let valid_headers = |k: &str| match k {
            "traceparent" => Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
            "tracestate" => Some("congo=t61rcWkgMzE"),
            _ => None,
        };
        assert_eq!(
            extract_trace_id_from_headers(valid_headers).as_deref(),
            Some("4bf92f3577b34da6a3ce929d0e0e4736")
        );
        assert_eq!(extract_trace_id_from_headers(|_: &str| None), None);
        assert_eq!(
            extract_trace_id_from_headers(|k: &str| match k {
                "traceparent" => Some("not-a-valid-traceparent"),
                _ => None,
            }),
            None
        );

        let valid_span = tracing::info_span!("test_valid");
        let tid = set_parent_from_headers(&valid_span, valid_headers);
        assert_eq!(tid.as_deref(), Some("4bf92f3577b34da6a3ce929d0e0e4736"));

        let missing_span = tracing::info_span!("test_missing");
        assert_eq!(set_parent_from_headers(&missing_span, |_: &str| None), None);

        let invalid_span = tracing::info_span!("test_invalid");
        assert_eq!(
            set_parent_from_headers(&invalid_span, |k: &str| match k {
                "traceparent" => Some("not-a-valid-traceparent"),
                _ => None,
            }),
            None
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn otel_init_failure_on_current_thread_does_not_deadlock() {
        let srv = ServerConfig::default();
        let _first = init_tracing(&srv, false);
        let Ok(second) =
            tokio::time::timeout(Duration::from_secs(3), async { init_tracing(&srv, true) }).await
        else {
            panic!("init_tracing must not deadlock on current_thread shutdown");
        };
        assert!(second.provider.is_none());
        tokio::task::yield_now().await;
    }
}
