//! Shared panic-containment and span-propagating task helpers for `rb-infra`, `rb-skills`,
//! `rb-engine`, and `rb-edge`.

use std::future::Future;
use std::panic::AssertUnwindSafe;

use futures_util::FutureExt as _;
use rb_core::panic_payload_message;
use tokio::task::JoinHandle;

/// Awaits `fut`, catching panics, extracting the payload message via
/// [`rb_core::panic_payload_message`], and emitting a structured `tracing::error!`.
pub async fn catch_unwind_logged<T, F>(
    label: &'static str,
    fut: F,
) -> std::result::Result<T, String>
where
    F: Future<Output = T>,
{
    AssertUnwindSafe(fut)
        .catch_unwind()
        .await
        .map_err(|payload| {
            let panic = panic_payload_message(&*payload);
            tracing::error!(task = label, panic, "task panicked");
            panic.to_string()
        })
}

/// Runs a blocking closure on Tokio's blocking pool while preserving the caller's active `tracing` span.
pub fn spawn_blocking_traced<F, R>(f: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let span = tracing::Span::current();
    tokio::task::spawn_blocking(move || span.in_scope(f))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn catch_unwind_logged_returns_panic_message() {
        let ok = catch_unwind_logged("ok-task", async { 42 }).await;
        assert_eq!(ok, Ok(42));

        let err = catch_unwind_logged("boom-task", async {
            panic!("explicit boom payload");
        })
        .await;
        assert_eq!(err, Err("explicit boom payload".to_string()));
    }
}
