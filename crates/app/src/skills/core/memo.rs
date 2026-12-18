//! Memos creation and background status polling skills (`/x memo`, `/xm`).

use std::time::Duration;

use rb_core::Result;
use rb_core::dsl::extract_urls;
use rb_core::i18n::{LocaleTable, is_memo_pending};
use url::Url;

use crate::infra::http::service_not_configured;
use crate::skills::{SkillContext, SkillOutcome};

const MEMO_POLL_TIMEOUT: Duration = Duration::from_secs(90);
const MEMO_POLL_INTERVAL: Duration = Duration::from_secs(3);

struct MemoText {
    usage: &'static str,
    example: &'static str,
    poll_usage: &'static str,
}

static TEXT: LocaleTable<MemoText> = LocaleTable {
    zh: &MemoText {
        usage: "/x memo <内容>（或回复消息 / Memos 链接发 /x memo）",
        example: "/x memo 明天记得更新依赖",
        poll_usage: "回复一条 Memos 链接发送 /xm（或 /x#now m 立即拉取）",
    },
    en: &MemoText {
        usage: "/x memo <text> (or reply to a message / Memos link)",
        example: "/x memo Upgrade dependencies tomorrow",
        poll_usage: "Reply to a Memos link with /xm (or /x#now m to fetch immediately)",
    },
};

/// Extracts a validated `"memos/<id>"` resource name from `raw_ref` if its host matches `base_url`.
pub fn parse_memo_ref_path(raw_ref: &str, base_url: &str) -> Option<String> {
    let base = Url::parse(base_url.trim()).ok()?;
    let base_host = base.host_str()?;
    let trimmed = raw_ref.trim();
    if let Some(name) = match_memo_url(trimmed, base_host) {
        return Some(name);
    }
    for candidate in extract_urls(raw_ref, "") {
        if let Some(name) = match_memo_url(&candidate, base_host) {
            return Some(name);
        }
    }
    None
}

fn match_memo_url(raw_url: &str, memos_host: &str) -> Option<String> {
    let link = Url::parse(raw_url.trim()).ok()?;
    let host = link.host_str()?;
    if !host.eq_ignore_ascii_case(memos_host) {
        return None;
    }
    let trimmed = link.path().trim_matches('/');
    let rest = trimmed.strip_prefix("memos/")?;
    if rest.is_empty() || rest == "." || rest == ".." || rest.contains('/') {
        return None;
    }
    Some(format!("memos/{rest}"))
}

/// Fetches a Memos resource using authentication only for admins or bot-recorded memos.
pub(crate) async fn fetch_memo_content_tiered(
    rt: &crate::infra::Runtime,
    inv: &rb_core::dsl::Invocation,
    memo_name: &str,
) -> Result<String> {
    if rt.is_admin_inv(inv) || rt.is_bot_memo(memo_name).await {
        rt.memos.get_content(memo_name).await
    } else {
        rt.memos.get_public_content(memo_name).await
    }
}

async fn poll_memo_status(ctx: SkillContext<'_>, memo_name: &str) -> Result<SkillOutcome> {
    poll_memo_status_with(ctx, memo_name, MEMO_POLL_TIMEOUT, MEMO_POLL_INTERVAL).await
}

async fn poll_memo_status_with(
    ctx: SkillContext<'_>,
    memo_name: &str,
    timeout: Duration,
    interval: Duration,
) -> Result<SkillOutcome> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut content;
    loop {
        let raw = fetch_memo_content_tiered(ctx.rt, ctx.inv, memo_name).await?;
        content = raw.trim().to_string();
        if ctx.has_tag("now") || !is_memo_pending(&content) {
            break;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep(interval.min(deadline - now)).await;
    }
    ctx.reply(content)
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.rt.memos.configured() {
        return Err(service_not_configured("Memos"));
    }
    let txt = ctx.text(&TEXT);
    let arg = ctx.arg().trim();
    if arg.is_empty()
        && !ctx.inv.ref_text.trim().is_empty()
        && let Some(memo_name) = parse_memo_ref_path(&ctx.inv.ref_text, ctx.rt.memos.base_url())
    {
        return poll_memo_status(ctx, &memo_name).await;
    }

    let content = if arg.is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        arg
    };
    if content.is_empty() {
        return Err(ctx.usage(txt.usage, txt.example));
    }

    let name = ctx.rt.memos.create(content).await?;
    ctx.rt.record_bot_memo(&name).await;
    ctx.reply(ctx.rt.memos.memo_url(&name))
}

fn is_single_memo_url(raw: &str) -> bool {
    let Ok(link) = Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(link.scheme(), "http" | "https") || link.host_str().is_none() {
        return false;
    }
    let trimmed = link.path().trim_matches('/');
    let Some(rest) = trimmed.strip_prefix("memos/") else {
        return false;
    };
    !rest.is_empty() && rest != "." && rest != ".." && !rest.contains('/')
}

fn is_any_memo_url(raw_ref: &str) -> bool {
    is_single_memo_url(raw_ref)
        || extract_urls(raw_ref, "")
            .into_iter()
            .any(|cand| is_single_memo_url(&cand))
}

pub(crate) async fn run_poll(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let arg = ctx.arg().trim();
    if !arg.is_empty() {
        if !ctx.rt.memos.configured() {
            if !is_any_memo_url(arg) {
                return Ok(SkillOutcome::Pass);
            }
            return Err(service_not_configured("Memos"));
        }
        let Some(memo_name) = parse_memo_ref_path(arg, ctx.rt.memos.base_url()) else {
            return Ok(SkillOutcome::Pass);
        };
        return poll_memo_status(ctx, &memo_name).await;
    }

    if !ctx.rt.memos.configured() {
        return Err(service_not_configured("Memos"));
    }
    let txt = ctx.text(&TEXT);
    let Some(memo_name) = parse_memo_ref_path(&ctx.inv.ref_text, ctx.rt.memos.base_url()) else {
        return Err(ctx.usage(txt.poll_usage, "/xm"));
    };
    poll_memo_status(ctx, &memo_name).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parse_memo_ref_matches_host_and_rejects_traversal() {
        assert_eq!(
            parse_memo_ref_path(
                "see https://memos.example.com/memos/abc123 done",
                "https://MEMOS.example.com"
            )
            .as_deref(),
            Some("memos/abc123")
        );
        assert_eq!(
            parse_memo_ref_path(
                "https://other.example.com/memos/abc",
                "https://memos.example.com"
            ),
            None
        );
        assert_eq!(
            parse_memo_ref_path(
                "https://memos.example.com/memos/a/b",
                "https://memos.example.com"
            ),
            None
        );
    }

    async fn spawn_memos_sequence(
        contents: Vec<&'static str>,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut raw = Vec::new();
                let mut chunk = [0u8; 1024];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                }
                let idx = hits_bg.fetch_add(1, Ordering::AcqRel);
                let text = contents
                    .get(idx)
                    .copied()
                    .unwrap_or_else(|| *contents.last().unwrap());
                let body = serde_json::json!({ "name": "memos/1", "content": text }).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), hits, srv)
    }

    fn runtime_with_memos(base_url: String) -> std::sync::Arc<crate::infra::Runtime> {
        let mut cfg = crate::config::Config::default();
        cfg.memos.url = base_url;
        cfg.memos.token = crate::config::Secret::new("memo-tok");
        crate::infra::Runtime::with_http(
            cfg,
            rb_store::Db::open_in_memory().unwrap(),
            crate::testing::shared_http(),
        )
    }

    #[tokio::test]
    async fn memo_poll_retries_until_ready_respects_now_and_returns_raw_on_timeout() {
        use crate::skills::TriggerKind;
        use rb_core::dsl::parse;
        use rb_core::i18n::Locale;
        use rb_core::{Reply, Request};
        use std::sync::atomic::Ordering;

        // 1. Retries while "少女祈祷中...", then returns finished body immediately.
        let (url1, hits1, srv1) =
            spawn_memos_sequence(vec!["少女祈祷中...", "少女祈祷中...", "  最终回答正文  "]).await;
        let rt1 = runtime_with_memos(url1.clone());
        let inv1 = parse(Request {
            qq: "u1".to_string(),
            ref_text: format!("{url1}/memos/1"),
            msg: "m".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx1 = SkillContext {
            rt: &rt1,
            inv: &inv1,
            trigger: TriggerKind::Command { word: "m", arg: "" },
            locale: Locale::Zh,
            now_unix: 100,
        };
        let out1 = poll_memo_status_with(
            ctx1,
            "memos/1",
            Duration::from_millis(500),
            Duration::from_millis(10),
        )
        .await
        .unwrap();
        assert_eq!(out1, SkillOutcome::Reply(Reply::text("最终回答正文")));
        assert_eq!(hits1.load(Ordering::Acquire), 3);
        srv1.abort();

        // 2. `#now` skips polling and returns pending content on the first fetch.
        let (url2, hits2, srv2) = spawn_memos_sequence(vec!["少女祈祷中...", "之后才完成"]).await;
        let rt2 = runtime_with_memos(url2.clone());
        let inv2 = parse(Request {
            qq: "u1".to_string(),
            ref_text: format!("{url2}/memos/1"),
            msg: "#now m".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx2 = SkillContext {
            rt: &rt2,
            inv: &inv2,
            trigger: TriggerKind::Command { word: "m", arg: "" },
            locale: Locale::Zh,
            now_unix: 100,
        };
        let out2 = poll_memo_status_with(
            ctx2,
            "memos/1",
            Duration::from_millis(500),
            Duration::from_millis(10),
        )
        .await
        .unwrap();
        assert_eq!(out2, SkillOutcome::Reply(Reply::text("少女祈祷中...")));
        assert_eq!(hits2.load(Ordering::Acquire), 1);
        srv2.abort();

        // 3. On timeout while still pending, returns raw content verbatim (no ⏳ wrapper).
        let (url3, hits3, srv3) = spawn_memos_sequence(vec!["少女祈祷中..."]).await;
        let rt3 = runtime_with_memos(url3.clone());
        let inv3 = parse(Request {
            qq: "u1".to_string(),
            ref_text: format!("{url3}/memos/1"),
            msg: "m".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx3 = SkillContext {
            rt: &rt3,
            inv: &inv3,
            trigger: TriggerKind::Command { word: "m", arg: "" },
            locale: Locale::Zh,
            now_unix: 100,
        };
        let out3 = poll_memo_status_with(
            ctx3,
            "memos/1",
            Duration::from_millis(45),
            Duration::from_millis(15),
        )
        .await
        .unwrap();
        assert_eq!(out3, SkillOutcome::Reply(Reply::text("少女祈祷中...")));
        assert!(hits3.load(Ordering::Acquire) >= 2);
        srv3.abort();

        let unconfigured_rt = crate::testing::test_runtime();
        let inv_url = parse(Request {
            qq: "u1".to_string(),
            msg: "m https://memos.example.com/memos/abc123".to_string(),
            ..Default::default()
        })
        .unwrap();
        let err_unconf = crate::skills::dispatch_message(
            &unconfigured_rt,
            &inv_url,
            &inv_url.msg,
            Locale::En,
            100,
        )
        .await
        .unwrap_err();
        assert_eq!(err_unconf.kind(), rb_core::ErrorKind::Unavailable);
        assert!(err_unconf.render(Locale::En).contains("Memos"));

        let inv_prose = parse(Request {
            qq: "u1".to_string(),
            msg: "m hello world".to_string(),
            ..Default::default()
        })
        .unwrap();
        let out_prose = crate::skills::dispatch_message(
            &unconfigured_rt,
            &inv_prose,
            &inv_prose.msg,
            Locale::En,
            100,
        )
        .await
        .unwrap();
        assert_eq!(out_prose, SkillOutcome::Pass);
    }

    #[tokio::test]
    async fn two_tier_memos_withholds_bearer_token_for_unrecorded_non_admin_memo() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_headers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured_headers);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut raw = Vec::new();
                let mut chunk = [0u8; 1024];
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                }
                captured_srv
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&raw).to_ascii_lowercase());
                let body = r#"{"name":"memos/p1","content":"memo body"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let base_url = format!("http://{addr}");
        let mut cfg = crate::config::Config::default();
        cfg.memos.url = base_url.clone();
        cfg.memos.token = crate::config::Secret::new("memo-tok");
        cfg.server.admin_user_ids = vec!["admin1".to_string()];
        let rt = crate::infra::Runtime::with_http(
            cfg,
            rb_store::Db::open_in_memory().unwrap(),
            crate::testing::shared_http(),
        );

        let non_admin_inv = rb_core::dsl::parse(rb_core::Request {
            qq: "u1".to_string(),
            msg: "m".to_string(),
            ..Default::default()
        })
        .unwrap();
        let body1 = fetch_memo_content_tiered(&rt, &non_admin_inv, "memos/unrecorded")
            .await
            .unwrap();
        assert_eq!(body1, "memo body");

        rt.record_bot_memo("memos/bot1").await;
        let body2 = fetch_memo_content_tiered(&rt, &non_admin_inv, "memos/bot1")
            .await
            .unwrap();
        assert_eq!(body2, "memo body");

        let admin_inv = rb_core::dsl::parse(rb_core::Request {
            qq: "admin1".to_string(),
            msg: "m".to_string(),
            ..Default::default()
        })
        .unwrap();
        let body3 = fetch_memo_content_tiered(&rt, &admin_inv, "memos/unrecorded")
            .await
            .unwrap();
        assert_eq!(body3, "memo body");

        let headers = captured_headers.lock().unwrap().clone();
        assert_eq!(headers.len(), 3);
        assert!(
            !headers[0].contains("authorization:"),
            "non-admin unrecorded memo must omit Authorization header, got: {}",
            headers[0]
        );
        assert!(
            headers[1].contains("authorization: bearer memo-tok"),
            "bot-recorded memo must include Authorization header, got: {}",
            headers[1]
        );
        assert!(
            headers[2].contains("authorization: bearer memo-tok"),
            "admin memo must include Authorization header, got: {}",
            headers[2]
        );

        srv.abort();
    }
}
