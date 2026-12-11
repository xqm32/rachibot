//! 90-second Memos async timeout race and best-effort archive/patch helpers.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rb_core::i18n::{LocaleTable, MEMO_PENDING};
use rb_core::{DomainError, ErrorKind, Reply, Result};

static TIMEOUT_UNAVAILABLE: LocaleTable<&'static str> = LocaleTable {
    zh: &"请求处理超时，请稍后重试",
    en: &"Request timed out; please try again later",
};
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;
use tracing::Instrument as _;

use crate::engine::evaluate_ai_plan;
use crate::engine::plan::ResolvedAIPlan;
use crate::infra::{MemosClient, Runtime};

/// Default foreground wait ceiling before detaching generation to a Memos link.
pub const DEFAULT_RACE_TIMEOUT: Duration = Duration::from_secs(90);
const MEMO_DETACH_CREATE_TIMEOUT: Duration = Duration::from_secs(5);
const MEMO_OP_TIMEOUT: Duration = Duration::from_secs(15);

/// Executes an AI plan under `race_timeout`, detaching into a Memos placeholder if it exceeds
/// the timeout (or aborting with `ErrorKind::Unavailable` when Memos is unconfigured).
pub(crate) async fn execute_ai_with_race(
    rt: Arc<Runtime>,
    tasks: TaskTracker,
    plan: Box<ResolvedAIPlan>,
    race_timeout: Duration,
) -> Result<Reply> {
    let loc = plan.locale;
    let want_memo = plan.want_memo;
    let (done_tx, mut done_rx) = oneshot::channel::<Result<(Reply, String)>>();
    let (memo_tx, memo_rx) = oneshot::channel::<Option<String>>();
    let aborted = Arc::new(AtomicBool::new(false));

    let rt_bg = Arc::clone(&rt);
    let aborted_bg = Arc::clone(&aborted);
    let handle = tasks.spawn(
        async move {
            let res = evaluate_ai_plan(&rt_bg, *plan).await;
            if aborted_bg.load(Ordering::Acquire) {
                return;
            }
            match res {
                Ok((reply, memo_body)) => {
                    if done_tx.send(Ok((reply, memo_body.clone()))).is_err()
                        && let Ok(Some(memo_name)) = memo_rx.await
                        && !memo_body.is_empty()
                    {
                        let _ = patch_memo_with_retry(&rt_bg.memos, &memo_name, &memo_body).await;
                    }
                }
                Err(err) => {
                    let err_msg = format!("❌ {}", err.render(loc));
                    if done_tx.send(Err(err)).is_err()
                        && let Ok(Some(memo_name)) = memo_rx.await
                    {
                        let _ = patch_memo_with_retry(&rt_bg.memos, &memo_name, &err_msg).await;
                    }
                }
            }
        }
        .in_current_span(),
    );

    tokio::select! {
        recv = &mut done_rx => {
            drop(memo_tx);
            let res = recv.map_err(|_| {
                DomainError::i18n(ErrorKind::Unavailable, |loc| *TIMEOUT_UNAVAILABLE.get(loc))
                    .with_locale(loc)
            })?;
            finalize_in_time(rt, tasks, want_memo, res).await
        }
        () = tokio::time::sleep(race_timeout) => {
            done_rx.close();
            if let Ok(res) = done_rx.try_recv() {
                drop(memo_tx);
                return finalize_in_time(rt, tasks, want_memo, res).await;
            }
            if rt.memos.configured() {
                let placeholder = *MEMO_PENDING.get(loc);
                if let Ok(Ok(memo_name)) = tokio::time::timeout(
                    MEMO_DETACH_CREATE_TIMEOUT,
                    rt.memos.create(placeholder),
                )
                .await
                {
                    let _ = memo_tx.send(Some(memo_name.clone()));
                    return Ok(Reply::text(rt.memos.memo_url(&memo_name)));
                }
            }
            aborted.store(true, Ordering::Release);
            handle.abort();
            let _ = memo_tx.send(None);
            Err(
                DomainError::i18n(ErrorKind::Unavailable, |loc| *TIMEOUT_UNAVAILABLE.get(loc))
                    .with_locale(loc),
            )
        }
    }
}

async fn finalize_in_time(
    rt: Arc<Runtime>,
    tasks: TaskTracker,
    want_memo: bool,
    res: Result<(Reply, String)>,
) -> Result<Reply> {
    let (mut reply, memo_body) = res?;
    if !rt.memos.configured() || memo_body.trim().is_empty() {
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
