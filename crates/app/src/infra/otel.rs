//! Lightweight OpenTelemetry traces (`OTLP/HTTP` protobuf) and tracing subscriber setup.
//!
//! Automatically activates only when `OTEL_EXPORTER_OTLP_ENDPOINT` or
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is configured (unless disabled by
//! `OTEL_SDK_DISABLED=true` or `OTEL_TRACES_EXPORTER=none`). When inactive, no SDK provider,
//! queues, or background tasks are allocated.

use std::env;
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

const OTEL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const OTEL_EXPORT_TIMEOUT: Duration = Duration::from_secs(4);
const BATCH_QUEUE_SIZE: usize = 256;
const BATCH_EXPORT_SIZE: usize = 64;

static OTEL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Guard holding the optional [`SdkTracerProvider`] for graceful span flushing on exit.
#[derive(Debug, Default)]
pub struct TelemetryGuard {
    provider: Option<SdkTracerProvider>,
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        OTEL_ACTIVE.store(false, Ordering::Release);
        if let Some(provider) = self.provider.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = provider.shutdown();
                });
            } else {
                let _ = provider.shutdown();
            }
        }
    }
}

impl TelemetryGuard {
    /// Returns `true` when OpenTelemetry trace export is active.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.provider.is_some()
    }

    /// Flushes pending spans with a bounded timeout on a blocking worker so single-threaded
    /// runtimes (`TOKIO_WORKER_THREADS=0`) cannot deadlock during shutdown.
    pub async fn shutdown(mut self) {
        OTEL_ACTIVE.store(false, Ordering::Release);
        let Some(provider) = self.provider.take() else {
            return;
        };
        let _ = tokio::time::timeout(
            OTEL_SHUTDOWN_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let _ = provider.shutdown();
            }),
        )
        .await;
    }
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

fn build_resource() -> Resource {
    let mut builder = Resource::builder();
    let has_service_name = env::var("OTEL_SERVICE_NAME").is_ok_and(|v| !v.trim().is_empty());
    if !has_service_name {
        builder = builder.with_service_name("rachibot");
    }
    let version = env::var("OTEL_SERVICE_VERSION")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    builder
        .with_attribute(KeyValue::new("service.version", version))
        .build()
}

fn build_tracer_provider(
    http_client: Option<reqwest::Client>,
) -> Result<SdkTracerProvider, String> {
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());

    let mut exp_builder = SpanExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpBinary)
        .with_timeout(OTEL_EXPORT_TIMEOUT);
    if let Some(client) = http_client {
        exp_builder = exp_builder.with_http_client(client);
    }
    let exporter = exp_builder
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

    let provider = SdkTracerProvider::builder()
        .with_span_processor(processor)
        .with_resource(build_resource())
        .build();
    Ok(provider)
}

/// Initializes process-wide tracing (`tracing_subscriber`) and optional OpenTelemetry OTLP
/// trace export. Must be called inside a Tokio runtime context when `enable_otel` is `true`.
pub fn init_tracing(
    log_level: &str,
    enable_otel: bool,
    http_client: Option<reqwest::Client>,
) -> TelemetryGuard {
    let targets = log_level
        .trim()
        .parse::<Targets>()
        .unwrap_or_else(|_| Targets::new().with_default(tracing::Level::INFO));
    let mode = env::var("LOG_FORMAT").unwrap_or_default();
    let use_json = if mode.trim().eq_ignore_ascii_case("json") {
        true
    } else if mode.trim().eq_ignore_ascii_case("pretty") {
        false
    } else {
        !std::io::stderr().is_terminal()
    };

    if !enable_otel {
        OTEL_ACTIVE.store(false, Ordering::Release);
        let _ = tracing_subscriber::registry()
            .with(fmt_layer(use_json))
            .with(targets)
            .try_init();
        return TelemetryGuard::default();
    }

    match build_tracer_provider(http_client) {
        Ok(provider) => {
            let otel_targets = Targets::new()
                .with_target("rachibot", tracing::Level::TRACE)
                .with_target("rb_core", tracing::Level::TRACE)
                .with_target("rb_store", tracing::Level::TRACE);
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
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(move || {
                        let _ = provider.shutdown();
                    });
                } else {
                    let _ = provider.shutdown();
                }
                TelemetryGuard::default()
            }
        }
        Err(err) => {
            OTEL_ACTIVE.store(false, Ordering::Release);
            eprintln!(
                "WARN: OpenTelemetry traces init failed; falling back to fmt-only logs: {err}"
            );
            let _ = tracing_subscriber::registry()
                .with(fmt_layer(use_json))
                .with(targets)
                .try_init();
            TelemetryGuard::default()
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
/// of `span` when valid, and returns the extracted 32-hex `trace_id`.
pub fn set_parent_from_headers<'a, F>(span: &tracing::Span, get_header: F) -> Option<String>
where
    F: Fn(&str) -> Option<&'a str>,
{
    let extractor = HeaderFnExtractor(get_header, PhantomData);
    let parent_cx = TraceContextPropagator::new().extract(&extractor);
    let sc = parent_cx.span().span_context().clone();
    if sc.is_valid() {
        let trace_id = sc.trace_id().to_string();
        let _ = span.set_parent(parent_cx);
        Some(trace_id)
    } else {
        None
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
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

        let prop = TraceContextPropagator::new();
        let valid = HeaderFnExtractor(
            |k: &str| match k {
                "traceparent" => Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
                _ => None,
            },
            PhantomData,
        );
        let cx = prop.extract(&valid);
        assert_eq!(
            cx.span().span_context().span_id().to_string(),
            "00f067aa0ba902b7"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn otel_init_failure_on_current_thread_does_not_deadlock() {
        let _first = init_tracing("info", false, None);
        let Ok(second) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            init_tracing("info", true, None)
        })
        .await
        else {
            panic!("init_tracing must not deadlock on current_thread shutdown");
        };
        assert!(second.provider.is_none());
        tokio::task::yield_now().await;
    }
}
