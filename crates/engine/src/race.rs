//! 90-second Memos async timeout race and best-effort archive/patch helpers.

use std::borrow::Cow;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt as _;
use rb_core::i18n::MEMO_PENDING;
use rb_core::{DomainError, ErrorKind, Reply, Result, TurnEvent, locale_text};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::Instrument as _;

use crate::plan::ExecutionPlan;
use crate::stream_ai_plan;
use rb_infra::{MemosClient, Runtime, STREAM_CHANNEL_CAPACITY};

locale_text!(TIMEOUT_TEXT (TimeoutText) => {
    unavailable: {
        zh: "请求处理超时，请稍后重试",
        en: "Request timed out; please try again later",
    },
    interrupted: {
        zh: "服务重启中断了当前任务，请稍后重试",
        en: "Task interrupted by server restart; please try again later",
    },
});

/// Default foreground wait ceiling before detaching generation to a Memos link.
pub const DEFAULT_RACE_TIMEOUT: Duration = Duration::from_secs(90);
/// Default hard timeout ceiling across all AI provider turns (1 hour, matching `OpenCode`).
pub const DEFAULT_AI_TIMEOUT: Duration = Duration::from_secs(3600);
const MEMO_DETACH_CREATE_TIMEOUT: Duration = Duration::from_secs(10);
const MEMO_OP_TIMEOUT: Duration = Duration::from_secs(35);
const SHUTDOWN_PATCH_TIMEOUT: Duration = Duration::from_millis(1500);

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

fn timeout_err(loc: rb_core::i18n::Locale) -> DomainError {
    DomainError::i18n(ErrorKind::Unavailable, |l| TIMEOUT_TEXT.get(l).unavailable).with_locale(loc)
}

fn interrupted_err(loc: rb_core::i18n::Locale) -> DomainError {
    DomainError::i18n(ErrorKind::Unavailable, |l| TIMEOUT_TEXT.get(l).interrupted).with_locale(loc)
}

/// Effective foreground, detach, and detached-background execution ceilings for an AI turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnDeadlines {
    pub detach_timeout: Duration,
    pub foreground_hard: Duration,
    pub background_hard: Duration,
}

/// Executes an AI plan through the unified [`stream_ai_with_race`] pipeline, collecting
/// terminal [`TurnEvent::Done`] or [`TurnEvent::Detached`] into a buffered [`Reply`].
pub(crate) async fn execute_ai_with_race(
    rt: Arc<Runtime>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
    plan: ExecutionPlan,
    deadlines: TurnDeadlines,
) -> Result<Reply> {
    let loc = plan.locale();
    let (tx, mut rx) = mpsc::channel::<Result<TurnEvent>>(STREAM_CHANNEL_CAPACITY);
    let drive = stream_ai_with_race(rt, tasks, shutdown, plan, deadlines, tx);
    let collect = async {
        while let Some(item) = rx.recv().await {
            match item {
                Ok(TurnEvent::Done(reply)) => return Ok(*reply),
                Ok(TurnEvent::Detached { memo_url }) => return Ok(Reply::text(memo_url)),
                Ok(TurnEvent::Delta(_) | TurnEvent::ImageUploaded(_)) => {}
                Err(err) => return Err(err),
            }
        }
        Err(timeout_err(loc))
    };
    let (_, res) = tokio::join!(drive, collect);
    res
}

enum StreamDrainOutcome {
    Pending,
    Finished(bool),
    ClientClosed,
}

#[allow(clippy::too_many_arguments)]
async fn handle_inner_event(
    rt: &Arc<Runtime>,
    tasks: &TaskTracker,
    loc: rb_core::i18n::Locale,
    want_memo: bool,
    item: Option<Result<TurnEvent>>,
    abort_guard: &mut AbortOnDrop,
    tx: &mpsc::Sender<Result<TurnEvent>>,
    pending_ev: Option<&mut Option<Result<TurnEvent>>>,
) -> StreamDrainOutcome {
    match item {
        Some(Ok(TurnEvent::Done(reply))) => {
            abort_guard.disarm();
            match finalize_in_time(Arc::clone(rt), tasks.clone(), want_memo, Ok(*reply)).await {
                Ok(final_reply) => {
                    let _ = tx.send(Ok(TurnEvent::done(final_reply))).await;
                    StreamDrainOutcome::Finished(true)
                }
                Err(err) => {
                    let _ = tx.send(Err(err)).await;
                    StreamDrainOutcome::Finished(false)
                }
            }
        }
        Some(Err(err)) => {
            abort_guard.disarm();
            let _ = tx.send(Err(err)).await;
            StreamDrainOutcome::Finished(false)
        }
        Some(other) => {
            let Some(slot) = pending_ev else {
                // During timeout/detach drain, discard non-terminal deltas so slow clients cannot stall transition.
                return StreamDrainOutcome::Pending;
            };
            match tx.try_send(other) {
                Ok(()) => StreamDrainOutcome::Pending,
                Err(mpsc::error::TrySendError::Closed(_)) => StreamDrainOutcome::ClientClosed,
                Err(mpsc::error::TrySendError::Full(ev)) => {
                    *slot = Some(ev);
                    StreamDrainOutcome::Pending
                }
            }
        }
        None => {
            abort_guard.disarm();
            let _ = tx.send(Err(timeout_err(loc))).await;
            StreamDrainOutcome::Finished(false)
        }
    }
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
        let item = match inner_rx.try_recv() {
            Ok(ev) => Some(ev),
            Err(mpsc::error::TryRecvError::Empty) => return StreamDrainOutcome::Pending,
            Err(mpsc::error::TryRecvError::Disconnected) => None,
        };
        match handle_inner_event(rt, tasks, loc, want_memo, item, abort_guard, tx, None).await {
            StreamDrainOutcome::Pending => {}
            terminal => return terminal,
        }
    }
}

/// Streams an AI plan under [`TurnDeadlines`] with `#memo` archival, background Memos
/// archival, and timeout detach onto a Memos link. Returns `true` if completed or detached cleanly.
pub(crate) async fn stream_ai_with_race(
    rt: Arc<Runtime>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
    plan: ExecutionPlan,
    deadlines: TurnDeadlines,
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
    let fg_hard_at = start + deadlines.foreground_hard;
    let bg_hard_at = start + deadlines.background_hard;
    let detach_at = start + deadlines.detach_timeout.min(deadlines.foreground_hard);
    let mut detach_attempted =
        !rt.memos.configured() || deadlines.foreground_hard <= deadlines.detach_timeout;
    let detach_sleep = tokio::time::sleep_until(detach_at);
    let fg_hard_sleep = tokio::time::sleep_until(fg_hard_at);
    tokio::pin!(detach_sleep);
    tokio::pin!(fg_hard_sleep);
    let mut pending_ev: Option<Result<TurnEvent>> = None;

    loop {
        tokio::select! {
            biased;
            () = tx.closed() => {
                drop(abort_guard);
                return false;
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
                if !shutdown.is_cancelled()
                    && let Some(memo_guard) = rt.active_memo_jobs.acquire()
                {
                    let placeholder = *MEMO_PENDING.get(loc);
                    let create_res = tokio::select! {
                        biased;
                        () = tx.closed() => {
                            drop(memo_guard);
                            drop(abort_guard);
                            return false;
                        }
                        () = shutdown.cancelled() => {
                            drop(memo_guard);
                            drop(abort_guard);
                            let _ = tx.try_send(Err(interrupted_err(loc)));
                            return false;
                        }
                        res = tokio::time::timeout(
                            MEMO_DETACH_CREATE_TIMEOUT,
                            rt.memos.create(placeholder),
                        ) => res,
                    };
                    if let Ok(Ok(memo_name)) = create_res {
                        rt.record_bot_memo(&memo_name);
                        if tx.is_closed() {
                            drop(memo_guard);
                            drop(abort_guard);
                            return false;
                        }
                        let mut bg_guard = AbortOnDrop(abort_guard.0.take());
                        let memo_url = rt.memos.memo_url(&memo_name);
                        let rt_drain = Arc::clone(&rt);
                        let shutdown_bg = shutdown.clone();
                        tasks.spawn(
                            AssertUnwindSafe(async move {
                                let _memo_guard = memo_guard;
                                let bg_hard_sleep = tokio::time::sleep_until(bg_hard_at);
                                tokio::pin!(bg_hard_sleep);
                                loop {
                                    tokio::select! {
                                        biased;
                                        () = shutdown_bg.cancelled() => {
                                            drop(bg_guard);
                                            let err_msg = format!("❌ {}", TIMEOUT_TEXT.get(loc).interrupted);
                                            let _ = tokio::time::timeout(
                                                SHUTDOWN_PATCH_TIMEOUT,
                                                rt_drain.memos.patch_content(&memo_name, &err_msg),
                                            )
                                            .await;
                                            break;
                                        }
                                        () = &mut bg_hard_sleep => {
                                            drop(bg_guard);
                                            let err_msg = format!("❌ {}", TIMEOUT_TEXT.get(loc).unavailable);
                                            let _ = patch_memo_with_retry(&rt_drain.memos, &memo_name, &err_msg).await;
                                            break;
                                        }
                                        item = inner_rx.recv() => {
                                            match item {
                                                Some(Ok(TurnEvent::Done(reply))) => {
                                                    bg_guard.disarm();
                                                    let body = detached_memo_body(&reply);
                                                    let _ = patch_memo_with_retry(&rt_drain.memos, &memo_name, &body).await;
                                                    break;
                                                }
                                                Some(Err(err)) => {
                                                    bg_guard.disarm();
                                                    let err_msg = format!("❌ {}", err.render(loc));
                                                    let _ = patch_memo_with_retry(&rt_drain.memos, &memo_name, &err_msg).await;
                                                    break;
                                                }
                                                Some(Ok(_)) => {}
                                                None => {
                                                    bg_guard.disarm();
                                                    let err_msg = format!("❌ {}", TIMEOUT_TEXT.get(loc).unavailable);
                                                    let _ = patch_memo_with_retry(&rt_drain.memos, &memo_name, &err_msg).await;
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            })
                            .catch_unwind()
                            .map(|res| {
                                if res.is_err() {
                                    tracing::error!("detached memo background task panicked");
                                }
                            })
                            .in_current_span(),
                        );
                        return tx.send(Ok(TurnEvent::Detached { memo_url })).await.is_ok();
                    }
                    drop(memo_guard);
                }
                if tokio::time::Instant::now() < fg_hard_at {
                    continue;
                }
                break;
            }
            () = &mut fg_hard_sleep, if detach_attempted => {
                break;
            }
            permit = tx.reserve(), if pending_ev.is_some() => {
                let Ok(permit) = permit else {
                    drop(abort_guard);
                    return false;
                };
                if let Some(ev) = pending_ev.take() {
                    permit.send(ev);
                }
            }
            item = inner_rx.recv(), if pending_ev.is_none() => {
                match handle_inner_event(
                    &rt,
                    &tasks,
                    loc,
                    want_memo,
                    item,
                    &mut abort_guard,
                    &tx,
                    Some(&mut pending_ev),
                ).await {
                    StreamDrainOutcome::Pending => {}
                    StreamDrainOutcome::Finished(ok) => return ok,
                    StreamDrainOutcome::ClientClosed => {
                        drop(abort_guard);
                        return false;
                    }
                }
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
    let _ = tx.send(Err(timeout_err(loc))).await;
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
        if let Some(memo_name) = create_memo_once(&rt, &memo_body).await {
            let prefix = format!("📝 {}", rt.memos.memo_url(&memo_name));
            reply = prepend_memo_prefix(reply, &prefix);
        }
    } else if let Some(memo_guard) = rt.active_memo_jobs.acquire() {
        tasks.spawn(
            AssertUnwindSafe(async move {
                let _memo_guard = memo_guard;
                let _ = create_memo_once(&rt, &memo_body).await;
            })
            .catch_unwind()
            .map(|res| {
                if res.is_err() {
                    tracing::error!("archive memo background task panicked");
                }
            })
            .in_current_span(),
        );
    }
    Ok(reply)
}

fn prepend_memo_prefix(reply: Reply, prefix: &str) -> Reply {
    match reply {
        Reply::Text {
            text,
            buttons,
            format,
        } => {
            let next = if text.trim().is_empty() {
                prefix.to_string()
            } else {
                format!("{prefix}\n\n{text}")
            };
            Reply::Text {
                text: Cow::Owned(next),
                buttons,
                format,
            }
        }
        Reply::Images { urls, text, format } => {
            let next = if text.trim().is_empty() {
                prefix.to_string()
            } else {
                format!("{prefix}\n\n{text}")
            };
            Reply::Images {
                urls,
                text: next,
                format,
            }
        }
        other @ Reply::Json(_) => other,
    }
}

async fn retry_memo_patch<F, Fut>(mut op: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    const MAX_RETRIES: u32 = 2;
    let mut attempt = 0u32;
    loop {
        match op().await {
            Ok(()) => return Ok(()),
            Err(err) => {
                if attempt >= MAX_RETRIES || !err.spec().retryable {
                    return Err(err);
                }
                let delay = rb_infra::http::retry_backoff_with_jitter(
                    Duration::from_millis(200),
                    attempt,
                    Duration::from_secs(2),
                );
                attempt += 1;
                tokio::time::sleep(delay).await;
            }
        }
    }
}

async fn create_memo_once(rt: &Runtime, content: &str) -> Option<String> {
    let Ok(res) = tokio::time::timeout(MEMO_OP_TIMEOUT, rt.memos.create(content)).await else {
        tracing::warn!("create archive memo timed out");
        return None;
    };
    match res {
        Ok(name) => {
            rt.record_bot_memo(&name);
            Some(name)
        }
        Err(err) => {
            tracing::warn!(%err, "create archive memo failed");
            None
        }
    }
}

async fn patch_memo_with_retry(memos: &MemosClient, memo_name: &str, content: &str) -> bool {
    let Ok(res) = tokio::time::timeout(
        MEMO_OP_TIMEOUT,
        retry_memo_patch(|| memos.patch_content(memo_name, content)),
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
    use rb_core::i18n::Locale;
    use rb_infra::config::Config;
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

    #[tokio::test]
    async fn race_skips_detach_when_active_memo_jobs_is_draining() {
        let mut cfg = Config::default();
        cfg.memos.url = "http://127.0.0.1:9".to_string();
        cfg.memos.token = rb_infra::config::Secret::from("tok");
        let rt = Runtime::new(cfg, Db::open_in_memory().unwrap()).unwrap();
        rt.active_memo_jobs.begin_drain();
        assert!(rt.active_memo_jobs.acquire().is_none());
    }
}
