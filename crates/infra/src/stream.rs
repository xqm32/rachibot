//! Zero-macro, automatically cancellable, bounded-backpressure [`Stream`] wrapper.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::Stream;
use rb_core::Result;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tracing::Instrument as _;

/// Default channel buffer capacity for streaming provider/turn events.
pub const STREAM_CHANNEL_CAPACITY: usize = 32;

/// Concrete `Unpin` stream backed by a bounded `mpsc::Receiver` with drop-abort cancellation.
///
/// Replaces `async-stream` + `Pin<Box<dyn Stream>>` while preserving deterministic backpressure
/// and immediate upstream cancellation when consumers disconnect.
pub struct ChannelStream<T> {
    rx: mpsc::Receiver<Result<T>>,
    abort: Option<AbortHandle>,
}

impl<T> std::fmt::Debug for ChannelStream<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelStream")
            .field("has_producer", &self.abort.is_some())
            .finish_non_exhaustive()
    }
}

impl<T: Send + 'static> ChannelStream<T> {
    /// Spawns `producer` feeding a bounded `mpsc` channel of size `capacity`.
    /// Dropping the returned [`ChannelStream`] aborts the producer task automatically.
    pub fn spawn_channel<F, Fut>(capacity: usize, producer: F) -> Self
    where
        F: FnOnce(mpsc::Sender<Result<T>>) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let panic_tx = tx.clone();
        let fut = producer(tx);
        let handle = tokio::spawn(
            async move {
                if let Err(msg) =
                    crate::task::catch_unwind_logged("channel stream producer", fut).await
                {
                    let _ = panic_tx
                        .send(Err(rb_core::DomainError::internal(format!(
                            "stream producer panicked: {msg}"
                        ))))
                        .await;
                }
            }
            .in_current_span(),
        );
        Self {
            rx,
            abort: Some(handle.abort_handle()),
        }
    }

    /// Creates a finite in-memory stream without spawning a Tokio task.
    pub fn from_items<I>(items: I) -> Self
    where
        I: IntoIterator<Item = Result<T>>,
        I::IntoIter: ExactSizeIterator,
    {
        let iter = items.into_iter();
        let cap = iter.len().max(1);
        let (tx, rx) = mpsc::channel(cap);
        for item in iter {
            let _ = tx.try_send(item);
        }
        Self { rx, abort: None }
    }
}

impl<T> Stream for ChannelStream<T> {
    type Item = Result<T>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

impl<T> Drop for ChannelStream<T> {
    fn drop(&mut self) {
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use rb_core::ErrorKind;

    use super::*;

    #[tokio::test]
    async fn panicking_producer_emits_internal_error_instead_of_eof() {
        let mut stream = ChannelStream::spawn_channel(4, |tx| async move {
            tx.send(Ok("partial")).await.unwrap();
            panic!("boom");
        });
        assert_eq!(stream.next().await.unwrap().unwrap(), "partial");
        let err = stream.next().await.unwrap().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Internal);
        assert!(stream.next().await.is_none());
    }
}
