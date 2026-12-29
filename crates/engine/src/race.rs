//! 90-second Memos async timeout race and best-effort archive/patch helpers.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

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

#[allow(
    clippy::too_many_arguments,
    reason = "internal event drain helper threads race state without extra heap indirection"
)]
async fn handle_inner_event(
    rt: &Arc<Runtime>,
    tasks: &TaskTracker,
    shutdown: &CancellationToken,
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
            match finalize_in_time(
                Arc::clone(rt),
                tasks.clone(),
                shutdown.clone(),
                want_memo,
                Ok(*reply),
            )
            .await
            {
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

#[allow(
    clippy::too_many_arguments,
    reason = "internal event drain helper threads race state without extra heap indirection"
)]
async fn drain_ready_stream_events(
    rt: &Arc<Runtime>,
    tasks: &TaskTracker,
    shutdown: &CancellationToken,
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
        match handle_inner_event(
            rt,
            tasks,
            shutdown,
            loc,
            want_memo,
            item,
            abort_guard,
            tx,
            None,
        )
        .await
        {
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
            if let Err(msg) = rb_infra::task::catch_unwind_logged(
                "ai execution task",
                stream_ai_plan(rt_bg, plan, inner_tx),
            )
            .await
            {
                let _ = tx_panic
                    .send(Err(DomainError::internal(format!(
                        "ai execution task panicked: {msg}"
                    ))
                    .with_locale(loc)))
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
            () = shutdown.cancelled() => {
                drop(abort_guard);
                let _ = tx.try_send(Err(interrupted_err(loc)));
                return false;
            }
            () = &mut detach_sleep, if !detach_attempted => {
                detach_attempted = true;
                match drain_ready_stream_events(&rt, &tasks, &shutdown, loc, want_memo, &mut inner_rx, &mut abort_guard, &tx).await {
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
                        let shutdown_patch_timeout = rt_drain.cfg.server.shutdown_budget().memo_patch;
                        tasks.spawn(
                            async move {
                                let _ = rb_infra::task::catch_unwind_logged(
                                    "detached memo background task",
                                    async move {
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
                                                        shutdown_patch_timeout,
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
                                                            if err.kind() == ErrorKind::Internal || err.has_diagnostic() {
                                                                tracing::error!(memo = memo_name, error = %err, "detached memo turn failed");
                                                            }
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
                                    },
                                )
                                .await;
                            }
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
                    &shutdown,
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
        &shutdown,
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
    shutdown: CancellationToken,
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
        let created = tokio::select! {
            biased;
            () = shutdown.cancelled() => None,
            res = create_memo_once(&rt, &memo_body) => res,
        };
        if let Some(memo_name) = created {
            let prefix = format!("📝 {}", rt.memos.memo_url(&memo_name));
            reply = prepend_memo_prefix(reply, &prefix);
        }
    } else if !shutdown.is_cancelled()
        && let Some(memo_guard) = rt.active_memo_jobs.acquire()
    {
        tasks.spawn(
            async move {
                let _ = rb_infra::task::catch_unwind_logged(
                    "archive memo background task",
                    async move {
                        let _memo_guard = memo_guard;
                        tokio::select! {
                            biased;
                            () = shutdown.cancelled() => {}
                            _ = create_memo_once(&rt, &memo_body) => {}
                        }
                    },
                )
                .await;
            }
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
            tracing::warn!(error = %err, "create archive memo failed");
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
        tracing::error!(memo = memo_name, error = %err, "patch detached memo failed");
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_core::i18n::Locale;
    use rb_core::{Target, TextFormat};
    use rb_infra::config::{Config, Secret};
    use rb_infra::test_support::{MockHttpServer, MockResponse, runtime_with_config};

    fn slow_openrouter_plan(prompt: &str, loc: Locale) -> ExecutionPlan {
        let user_msg = rb_core::Message {
            role: rb_core::Role::User,
            parts: smallvec::smallvec![rb_core::Part::text(prompt)],
        };
        ExecutionPlan::Standard(Box::new(crate::plan::StandardPlan {
            qq: "u1".to_string(),
            group: String::new(),
            locale: loc,
            target: Target::parse("openrouter/openai/gpt-5").unwrap(),
            image_opts: None,
            jev_rule_yaml: None,
            versus: Vec::new(),
            judge: None,
            effective_tags: rb_core::dsl::TagSet::new(),
            instructions: Arc::from([]),
            all_messages: Arc::from([user_msg.clone()]),
            turn_messages: vec![user_msg],
            raw_msg: prompt.to_string(),
            raw_ref: String::new(),
            judge_question: prompt.to_string(),
            want_memo: false,
            skip_context: true,
            explicit_len: None,
            clear_epoch: 0,
            post_process: None,
        }))
    }

    #[tokio::test]
    async fn drain_ready_stream_events_reports_disconnected_producer_as_finished_error() {
        let rt = runtime_with_config(Config::default()).unwrap();
        let tasks = TaskTracker::new();
        let (inner_tx, mut inner_rx) = mpsc::channel::<Result<TurnEvent>>(4);
        drop(inner_tx);
        let (out_tx, mut out_rx) = mpsc::channel::<Result<TurnEvent>>(4);
        let mut abort_guard = AbortOnDrop(None);

        let outcome = drain_ready_stream_events(
            &rt,
            &tasks,
            &CancellationToken::new(),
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
        cfg.memos.token = Secret::from("tok");
        let rt = runtime_with_config(cfg).unwrap();
        rt.active_memo_jobs.begin_drain();
        assert!(rt.active_memo_jobs.acquire().is_none());
    }

    #[tokio::test]
    async fn memo_prefix_preserves_text_format() {
        let srv = MockHttpServer::spawn_sequence(vec![MockResponse::json(
            r#"{"name":"memos/77","content":"hello"}"#,
        )])
        .await
        .unwrap();
        let mut cfg = Config::default();
        cfg.memos.url = srv.url().to_string();
        cfg.memos.token = Secret::from("tok");
        let rt = runtime_with_config(cfg).unwrap();
        let tasks = TaskTracker::new();
        let reply = Reply::Text {
            text: Cow::Borrowed("body"),
            buttons: Vec::new(),
            format: TextFormat::Plain,
        };
        let out = finalize_in_time(rt, tasks, CancellationToken::new(), true, Ok(reply))
            .await
            .unwrap();
        match out {
            Reply::Text { text, format, .. } => {
                assert_eq!(format, TextFormat::Plain);
                assert_eq!(text, format!("📝 {}/memos/77\n\nbody", srv.url()));
            }
            other => panic!("unexpected reply: {other:?}"),
        }
    }

    #[tokio::test]
    async fn retry_memo_patch_retries_5xx_and_stops_on_4xx() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attempts_5xx = AtomicUsize::new(0);
        let ok = retry_memo_patch(|| {
            let n = attempts_5xx.fetch_add(1, Ordering::AcqRel);
            async move {
                if n == 0 {
                    Err(DomainError::unavailable("transient").with_http_status(503))
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert!(ok.is_ok());
        assert_eq!(attempts_5xx.load(Ordering::Acquire), 2);

        let attempts_4xx = AtomicUsize::new(0);
        let err = retry_memo_patch(|| {
            attempts_4xx.fetch_add(1, Ordering::AcqRel);
            async move { Err(DomainError::bad_input("bad").with_http_status(400)) }
        })
        .await;
        assert!(err.is_err());
        assert_eq!(attempts_4xx.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn race_detach_patches_on_completion_and_on_shutdown() {
        let ai_srv = MockHttpServer::spawn_sequence(vec![
            MockResponse::sse(
                "data: {\"choices\":[{\"delta\":{\"content\":\"done!\"}}]}\n\ndata: [DONE]\n\n",
            )
            .with_delay(Duration::from_millis(120)),
        ])
        .await
        .unwrap();
        let memo_srv = MockHttpServer::spawn_handler(|_, req| {
            if req.method() == "POST" {
                MockResponse::json(r#"{"name":"memos/10","content":"pending"}"#)
            } else {
                MockResponse::json(r#"{"name":"memos/10","content":"ok"}"#)
            }
        })
        .await
        .unwrap();

        let mut cfg = Config::default();
        cfg.providers.openrouter_api_key = Secret::from("or-key");
        cfg.providers.openrouter_base_url = ai_srv.url().to_string();
        cfg.memos.url = memo_srv.url().to_string();
        cfg.memos.token = Secret::from("memo-tok");
        let rt = runtime_with_config(cfg).unwrap();
        let tasks = TaskTracker::new();
        let (tx, mut rx) = mpsc::channel(8);

        let ok = stream_ai_with_race(
            Arc::clone(&rt),
            tasks.clone(),
            CancellationToken::new(),
            slow_openrouter_plan("hi", Locale::En),
            TurnDeadlines {
                detach_timeout: Duration::from_millis(40),
                foreground_hard: Duration::from_secs(5),
                background_hard: Duration::from_secs(5),
            },
            tx,
        )
        .await;
        assert!(ok);
        let ev = rx.recv().await.unwrap().unwrap();
        assert!(matches!(ev, TurnEvent::Detached { memo_url } if memo_url.ends_with("/memos/10")));
        assert!(memo_srv.wait_for_requests(2, Duration::from_secs(3)).await);
        tasks.close();
        tasks.wait().await;
        let reqs = memo_srv.requests();
        assert_eq!(reqs[0].method(), "POST");
        assert_eq!(reqs[0].path(), "/api/memos");
        assert_eq!(reqs[1].method(), "PATCH");
        assert_eq!(reqs[1].path(), "/api/memos/10?updateMask=content");
        assert!(reqs[1].body.contains("done!"));

        // Detach followed by shutdown patches interrupted notice.
        let slow_ai = MockHttpServer::spawn_sequence(vec![
            MockResponse::sse("data: [DONE]\n\n").with_delay(Duration::from_secs(5)),
        ])
        .await
        .unwrap();
        let shutdown_memo = MockHttpServer::spawn_handler(|_, req| {
            if req.method() == "POST" {
                MockResponse::json(r#"{"name":"memos/11","content":"pending"}"#)
            } else {
                MockResponse::json(r#"{"name":"memos/11","content":"interrupted"}"#)
            }
        })
        .await
        .unwrap();
        let mut cfg2 = Config::default();
        cfg2.providers.openrouter_api_key = Secret::from("or-key");
        cfg2.providers.openrouter_base_url = slow_ai.url().to_string();
        cfg2.memos.url = shutdown_memo.url().to_string();
        cfg2.memos.token = Secret::from("memo-tok");
        let rt2 = runtime_with_config(cfg2).unwrap();
        let tasks2 = TaskTracker::new();
        let shutdown = CancellationToken::new();
        let (tx2, mut rx2) = mpsc::channel(8);

        assert!(
            stream_ai_with_race(
                rt2,
                tasks2.clone(),
                shutdown.clone(),
                slow_openrouter_plan("wait", Locale::En),
                TurnDeadlines {
                    detach_timeout: Duration::from_millis(30),
                    foreground_hard: Duration::from_secs(5),
                    background_hard: Duration::from_secs(10),
                },
                tx2,
            )
            .await
        );
        let _ = rx2.recv().await.unwrap().unwrap();
        shutdown.cancel();
        assert!(
            shutdown_memo
                .wait_for_requests(2, Duration::from_secs(3))
                .await
        );
        tasks2.close();
        tasks2.wait().await;
        assert!(shutdown_memo.requests()[1].body.contains("interrupted"));
    }

    #[tokio::test]
    async fn foreground_shutdown_interrupts_immediately() {
        let slow_ai = MockHttpServer::spawn_sequence(vec![
            MockResponse::sse("data: [DONE]\n\n").with_delay(Duration::from_secs(10)),
        ])
        .await
        .unwrap();
        let mut cfg = Config::default();
        cfg.providers.openrouter_api_key = Secret::from("or-key");
        cfg.providers.openrouter_base_url = slow_ai.url().to_string();
        let rt = runtime_with_config(cfg).unwrap();
        let tasks = TaskTracker::new();
        let shutdown = CancellationToken::new();
        let (tx, mut rx) = mpsc::channel(8);

        let shutdown_trigger = shutdown.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            shutdown_trigger.cancel();
        });

        let ok = tokio::time::timeout(
            Duration::from_secs(2),
            stream_ai_with_race(
                rt,
                tasks.clone(),
                shutdown,
                slow_openrouter_plan("hi", Locale::En),
                TurnDeadlines {
                    detach_timeout: Duration::from_secs(30),
                    foreground_hard: Duration::from_secs(60),
                    background_hard: Duration::from_secs(60),
                },
                tx,
            ),
        )
        .await
        .expect("foreground stream must exit promptly on shutdown");
        assert!(!ok);
        let err = rx.recv().await.unwrap().unwrap_err();
        assert!(err.render(Locale::En).contains("interrupted"));
        tasks.close();
        tasks.wait().await;
    }
}
