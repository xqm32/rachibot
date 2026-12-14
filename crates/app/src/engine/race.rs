//! 90-second Memos async timeout race and best-effort archive/patch helpers.

use std::borrow::Cow;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt as _;
use rb_core::i18n::{LocaleTable, MEMO_PENDING};
use rb_core::{DomainError, ErrorKind, Reply, Result, TurnEvent};
use tokio::sync::mpsc;
use tokio_util::task::TaskTracker;
use tracing::Instrument as _;

use crate::engine::plan::ExecutionPlan;
use crate::engine::stream_ai_plan;
use crate::infra::{MemosClient, Runtime, STREAM_CHANNEL_CAPACITY};

static TIMEOUT_UNAVAILABLE: LocaleTable<&'static str> = LocaleTable {
    zh: &"请求处理超时，请稍后重试",
    en: &"Request timed out; please try again later",
};

/// Default foreground wait ceiling before detaching generation to a Memos link.
pub const DEFAULT_RACE_TIMEOUT: Duration = Duration::from_secs(90);
/// Default hard timeout ceiling across all AI provider turns (1 hour, matching `OpenCode`).
pub const DEFAULT_AI_TIMEOUT: Duration = Duration::from_secs(3600);
const MEMO_DETACH_CREATE_TIMEOUT: Duration = Duration::from_secs(10);
const MEMO_OP_TIMEOUT: Duration = Duration::from_secs(35);

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

fn detached_memo_body(reply: &Reply) -> Cow<'_, str> {
    let body = reply.plain_text();
    if body.trim().is_empty() {
        Cow::Borrowed("✅")
    } else {
        body
    }
}

/// Executes an AI plan through the unified [`stream_ai_with_race`] pipeline, collecting
/// terminal [`TurnEvent::Done`] or [`TurnEvent::Detached`] into a buffered [`Reply`].
pub(crate) async fn execute_ai_with_race(
    rt: Arc<Runtime>,
    tasks: TaskTracker,
    plan: ExecutionPlan,
    detach_timeout: Duration,
    hard_timeout: Duration,
) -> Result<Reply> {
    let loc = plan.locale();
    let (tx, mut rx) = mpsc::channel::<Result<TurnEvent>>(STREAM_CHANNEL_CAPACITY);
    let drive = stream_ai_with_race(rt, tasks, plan, detach_timeout, hard_timeout, tx);
    let collect = async {
        while let Some(item) = rx.recv().await {
            match item {
                Ok(TurnEvent::Done(reply)) => return Ok(reply),
                Ok(TurnEvent::Detached { memo_url }) => return Ok(Reply::text(memo_url)),
                Ok(TurnEvent::Delta(_) | TurnEvent::ImageUploaded(_)) => {}
                Err(err) => return Err(err),
            }
        }
        Err(
            DomainError::i18n(ErrorKind::Unavailable, |loc| *TIMEOUT_UNAVAILABLE.get(loc))
                .with_locale(loc),
        )
    };
    let (_, res) = tokio::join!(drive, collect);
    res
}

enum StreamDrainOutcome {
    Pending,
    Finished(bool),
    ClientClosed,
}

async fn drain_ready_stream_events(
    rt: &Arc<Runtime>,
    tasks: &TaskTracker,
    loc: rb_core::i18n::Locale,
    want_memo: bool,
    inner_rx: &mut mpsc::Receiver<Result<TurnEvent>>,
    abort_guard: &mut AbortOnDrop,
    tx: &mpsc::Sender<Result<TurnEvent>>,
) -> StreamDrainOutcome {
    loop {
        match inner_rx.try_recv() {
            Ok(ev) => match ev {
                Ok(TurnEvent::Done(reply)) => {
                    abort_guard.disarm();
                    match finalize_in_time(Arc::clone(rt), tasks.clone(), want_memo, Ok(reply))
                        .await
                    {
                        Ok(final_reply) => {
                            let _ = tx.send(Ok(TurnEvent::Done(final_reply))).await;
                            return StreamDrainOutcome::Finished(true);
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err)).await;
                            return StreamDrainOutcome::Finished(false);
                        }
                    }
                }
                Err(err) => {
                    abort_guard.disarm();
                    let _ = tx.send(Err(err)).await;
                    return StreamDrainOutcome::Finished(false);
                }
                other => {
                    if tx.send(other).await.is_err() {
                        return StreamDrainOutcome::ClientClosed;
                    }
                }
            },
            Err(mpsc::error::TryRecvError::Empty) => return StreamDrainOutcome::Pending,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                abort_guard.disarm();
                let _ = tx
                    .send(Err(DomainError::i18n(ErrorKind::Unavailable, |l| {
                        *TIMEOUT_UNAVAILABLE.get(l)
                    })
                    .with_locale(loc)))
                    .await;
                return StreamDrainOutcome::Finished(false);
            }
        }
    }
}

/// Streams an AI plan under `detach_timeout` / `hard_timeout` with `#memo` archival,
/// background Memos archival, and timeout detach onto a Memos link. Returns `true` if the turn completed or detached cleanly.
pub(crate) async fn stream_ai_with_race(
    rt: Arc<Runtime>,
    tasks: TaskTracker,
    plan: ExecutionPlan,
    detach_timeout: Duration,
    hard_timeout: Duration,
    tx: mpsc::Sender<Result<TurnEvent>>,
) -> bool {
    let loc = plan.locale();
    let want_memo = plan.want_memo();
    let (inner_tx, mut inner_rx) = mpsc::channel::<Result<TurnEvent>>(STREAM_CHANNEL_CAPACITY);

    let rt_bg = Arc::clone(&rt);
    let handle = tasks.spawn(
        async move {
            let tx_panic = inner_tx.clone();
            if AssertUnwindSafe(stream_ai_plan(rt_bg, plan, inner_tx))
                .catch_unwind()
                .await
                .is_err()
            {
                tracing::error!("ai execution task panicked");
                let _ = tx_panic
                    .send(Err(
                        DomainError::internal("ai execution task panicked").with_locale(loc)
                    ))
                    .await;
            }
        }
        .in_current_span(),
    );
    let mut abort_guard = AbortOnDrop(Some(handle));
    let start = tokio::time::Instant::now();
    let hard_at = start + hard_timeout;
    let detach_at = start + detach_timeout.min(hard_timeout);
    let mut detach_attempted = !rt.memos.configured() || hard_timeout <= detach_timeout;
    let detach_sleep = tokio::time::sleep_until(detach_at);
    let hard_sleep = tokio::time::sleep_until(hard_at);
    tokio::pin!(detach_sleep);
    tokio::pin!(hard_sleep);

    loop {
        tokio::select! {
            item = inner_rx.recv() => {
                match item {
                    Some(Ok(TurnEvent::Done(reply))) => {
                        abort_guard.disarm();
                        match finalize_in_time(Arc::clone(&rt), tasks.clone(), want_memo, Ok(reply)).await {
                            Ok(final_reply) => {
                                let _ = tx.send(Ok(TurnEvent::Done(final_reply))).await;
                                return true;
                            }
                            Err(err) => {
                                let _ = tx.send(Err(err)).await;
                                return false;
                            }
                        }
                    }
                    Some(Err(err)) => {
                        abort_guard.disarm();
                        let _ = tx.send(Err(err)).await;
                        return false;
                    }
                    Some(ev) => {
                        if tx.send(ev).await.is_err() {
                            drop(abort_guard);
                            return false;
                        }
                    }
                    None => {
                        abort_guard.disarm();
                        let _ = tx
                            .send(Err(
                                DomainError::i18n(ErrorKind::Unavailable, |loc| *TIMEOUT_UNAVAILABLE.get(loc))
                                    .with_locale(loc),
                            ))
                            .await;
                        return false;
                    }
                }
            }
            () = &mut detach_sleep, if !detach_attempted => {
                detach_attempted = true;
                match drain_ready_stream_events(&rt, &tasks, loc, want_memo, &mut inner_rx, &mut abort_guard, &tx).await {
                    StreamDrainOutcome::Finished(ok) => return ok,
                    StreamDrainOutcome::ClientClosed => {
                        drop(abort_guard);
                        return false;
                    }
                    StreamDrainOutcome::Pending => {}
                }
                let placeholder = *MEMO_PENDING.get(loc);
                if let Ok(Ok(memo_name)) = tokio::time::timeout(
                    MEMO_DETACH_CREATE_TIMEOUT,
                    rt.memos.create(placeholder),
                )
                .await
                {
                    let mut bg_guard = AbortOnDrop(abort_guard.0.take());
                    let bg_deadline = hard_at;
                    let memo_url = rt.memos.memo_url(&memo_name);
                    let rt_drain = Arc::clone(&rt);
                    tasks.spawn(
                        async move {
                            loop {
                                match tokio::time::timeout_at(bg_deadline, inner_rx.recv()).await {
                                    Ok(Some(Ok(TurnEvent::Done(reply)))) => {
                                        bg_guard.disarm();
                                        let body = detached_memo_body(&reply);
                                        let _ = patch_memo_with_retry(
                                            &rt_drain.memos,
                                            &memo_name,
                                            &body,
                                        )
                                        .await;
                                        break;
                                    }
                                    Ok(Some(Err(err))) => {
                                        bg_guard.disarm();
                                        let err_msg = format!("❌ {}", err.render(loc));
                                        let _ = patch_memo_with_retry(
                                            &rt_drain.memos,
                                            &memo_name,
                                            &err_msg,
                                        )
                                        .await;
                                        break;
                                    }
                                    Ok(Some(Ok(_))) => {}
                                    Ok(None) => {
                                        bg_guard.disarm();
                                        let err_msg =
                                            format!("❌ {}", *TIMEOUT_UNAVAILABLE.get(loc));
                                        let _ = patch_memo_with_retry(
                                            &rt_drain.memos,
                                            &memo_name,
                                            &err_msg,
                                        )
                                        .await;
                                        break;
                                    }
                                    Err(_) => {
                                        drop(bg_guard);
                                        let err_msg =
                                            format!("❌ {}", *TIMEOUT_UNAVAILABLE.get(loc));
                                        let _ = patch_memo_with_retry(
                                            &rt_drain.memos,
                                            &memo_name,
                                            &err_msg,
                                        )
                                        .await;
                                        break;
                                    }
                                }
                            }
                        }
                        .in_current_span(),
                    );
                    return tx.send(Ok(TurnEvent::Detached { memo_url })).await.is_ok();
                }
                if tokio::time::Instant::now() < hard_at {
                    continue;
                }
                break;
            }
            () = &mut hard_sleep, if detach_attempted => {
                break;
            }
        }
    }

    match drain_ready_stream_events(
        &rt,
        &tasks,
        loc,
        want_memo,
        &mut inner_rx,
        &mut abort_guard,
        &tx,
    )
    .await
    {
        StreamDrainOutcome::Finished(ok) => return ok,
        StreamDrainOutcome::ClientClosed | StreamDrainOutcome::Pending => {}
    }
    drop(abort_guard);
    let _ = tx
        .send(Err(DomainError::i18n(ErrorKind::Unavailable, |loc| {
            *TIMEOUT_UNAVAILABLE.get(loc)
        })
        .with_locale(loc)))
        .await;
    false
}

async fn finalize_in_time(
    rt: Arc<Runtime>,
    tasks: TaskTracker,
    want_memo: bool,
    res: Result<Reply>,
) -> Result<Reply> {
    let mut reply = res?;
    if !rt.memos.configured() {
        return Ok(reply);
    }
    let memo_body = reply.plain_text().into_owned();
    if memo_body.trim().is_empty() {
        return Ok(reply);
    }
    if want_memo {
        if let Some(memo_name) = create_memo_with_retry(&rt.memos, &memo_body).await {
            let prefix = format!("📝 {}", rt.memos.memo_url(&memo_name));
            reply = prepend_memo_prefix(reply, &prefix);
        }
    } else {
        tasks.spawn(
            async move {
                let _ = create_memo_with_retry(&rt.memos, &memo_body).await;
            }
            .in_current_span(),
        );
    }
    Ok(reply)
}

fn prepend_memo_prefix(reply: Reply, prefix: &str) -> Reply {
    match reply {
        Reply::Text { text, buttons } => {
            let next = if text.trim().is_empty() {
                prefix.to_string()
            } else {
                format!("{prefix}\n\n{text}")
            };
            Reply::Text {
                text: Cow::Owned(next),
                buttons,
            }
        }
        Reply::Images { urls, text } => {
            let next = if text.trim().is_empty() {
                prefix.to_string()
            } else {
                format!("{prefix}\n\n{text}")
            };
            Reply::Images { urls, text: next }
        }
        other @ Reply::Json(_) => other,
    }
}

async fn retry_memo_op<T, F, Fut>(mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    const DELAYS_MS: [u64; 2] = [200, 600];
    let mut delays = DELAYS_MS.iter().copied();
    loop {
        match op().await {
            Ok(val) => return Ok(val),
            Err(err) => {
                let Some(ms) = delays.next() else {
                    return Err(err);
                };
                if !err.spec().retryable {
                    return Err(err);
                }
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
        }
    }
}

async fn create_memo_with_retry(memos: &MemosClient, content: &str) -> Option<String> {
    let Ok(res) =
        tokio::time::timeout(MEMO_OP_TIMEOUT, retry_memo_op(|| memos.create(content))).await
    else {
        tracing::warn!("create archive memo timed out");
        return None;
    };
    match res {
        Ok(name) => Some(name),
        Err(err) => {
            tracing::warn!(%err, "create archive memo failed");
            None
        }
    }
}

async fn patch_memo_with_retry(memos: &MemosClient, memo_name: &str, content: &str) -> bool {
    let Ok(res) = tokio::time::timeout(
        MEMO_OP_TIMEOUT,
        retry_memo_op(|| memos.patch_content(memo_name, content)),
    )
    .await
    else {
        tracing::error!(memo = memo_name, "patch detached memo timed out");
        return false;
    };
    if let Err(err) = res {
        tracing::error!(memo = memo_name, %err, "patch detached memo failed");
        return false;
    }
    true
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::Config;
    use rb_core::i18n::Locale;
    use rb_store::Db;

    #[tokio::test]
    async fn drain_ready_stream_events_reports_disconnected_producer_as_finished_error() {
        let rt = Runtime::new(Config::default(), Db::open_in_memory().unwrap()).unwrap();
        let tasks = TaskTracker::new();
        let (inner_tx, mut inner_rx) = mpsc::channel::<Result<TurnEvent>>(4);
        drop(inner_tx);
        let (out_tx, mut out_rx) = mpsc::channel::<Result<TurnEvent>>(4);
        let mut abort_guard = AbortOnDrop(None);

        let outcome = drain_ready_stream_events(
            &rt,
            &tasks,
            Locale::En,
            false,
            &mut inner_rx,
            &mut abort_guard,
            &out_tx,
        )
        .await;
        assert!(matches!(outcome, StreamDrainOutcome::Finished(false)));
        let err = out_rx.recv().await.unwrap().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unavailable);
    }
}
