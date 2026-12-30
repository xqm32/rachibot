//! Structured `tracing_subscriber` setup and one-shot panic hook installation.

use std::io::IsTerminal;

use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{Layer, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::config::{LogFormat, ServerConfig};

/// Installs a one-shot panic hook that logs panic location and payload via `tracing::error!`.
pub fn install_panic_hook_once() {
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

/// Initializes process-wide `tracing_subscriber` logging using settings from [`ServerConfig`].
pub fn init_tracing(server: &ServerConfig) {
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
    let _ = tracing_subscriber::registry()
        .with(fmt_layer(use_json))
        .with(targets)
        .try_init();
}
