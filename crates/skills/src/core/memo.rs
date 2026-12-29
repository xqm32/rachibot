//! Memos creation and background status polling skills (`/x memo`, `/xm`).

use std::time::Duration;

use rb_core::dsl::extract_urls;
use rb_core::i18n::{MEMO_PENDING, is_memo_pending};
use rb_core::{Result, locale_text};
use rb_infra::http::service_not_configured;
use url::Url;

use crate::{SkillContext, SkillOutcome};

const MEMO_POLL_TIMEOUT: Duration = Duration::from_secs(90);
const MEMO_POLL_INTERVAL: Duration = Duration::from_secs(3);

locale_text!(TEXT (MemoText) => {
    usage: {
        zh: "/x memo <内容>（或回复消息 / Memos 链接发 /x memo）",
        en: "/x memo <text> (or reply to a message / Memos link)",
    },
    example: {
        zh: "/x memo 明天记得更新依赖",
        en: "/x memo Upgrade dependencies tomorrow",
    },
    poll_usage: {
        zh: "回复一条 Memos 链接发送 /xm（或 /x#now m 立即拉取）",
        en: "Reply to a Memos link with /xm (or /x#now m to fetch immediately)",
    },
});

fn parse_memo_ref_path(raw_ref: &str, base_url: &str) -> Option<String> {
    let base = Url::parse(base_url.trim()).ok()?;
    let base_host = base.host_str()?;
    let trimmed = raw_ref.trim();
    if let Some(name) = match_memo_url(trimmed, base_host) {
        return Some(name);
    }
    extract_urls(raw_ref, "")
        .into_iter()
        .find_map(|candidate| match_memo_url(&candidate, base_host))
}

fn match_memo_url(raw_url: &str, memos_host: &str) -> Option<String> {
    let link = Url::parse(raw_url.trim()).ok()?;
    if !link.host_str()?.eq_ignore_ascii_case(memos_host) {
        return None;
    }
    let rest = link.path().trim_matches('/').strip_prefix("memos/")?;
    (!rest.is_empty() && rest != "." && rest != ".." && !rest.contains('/'))
        .then(|| format!("memos/{rest}"))
}

async fn fetch_memo_content(
    rt: &rb_infra::Runtime,
    memo_name: &str,
    use_auth: bool,
) -> Result<String> {
    if use_auth {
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
    let use_auth = ctx.rt.is_admin_inv(ctx.inv) || ctx.rt.is_bot_memo(memo_name);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut content = (*MEMO_PENDING.get(ctx.locale)).to_string();
    loop {
        if ctx.rt.active_memo_jobs.is_draining() {
            break;
        }
        let raw = tokio::select! {
            biased;
            () = ctx.rt.active_memo_jobs.wait_draining() => break,
            res = fetch_memo_content(ctx.rt, memo_name, use_auth) => res?,
        };
        content = raw.trim().to_string();
        if ctx.has_tag("now") || !is_memo_pending(&content) {
            break;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        tokio::select! {
            biased;
            () = ctx.rt.active_memo_jobs.wait_draining() => break,
            () = tokio::time::sleep(interval.min(deadline - now)) => {}
        }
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
    ctx.rt.record_bot_memo(&name);
    ctx.reply(ctx.rt.memos.memo_url(&name))
}

fn is_single_memo_url(raw: &str) -> bool {
    let Ok(link) = Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(link.scheme(), "http" | "https") || link.host_str().is_none() {
        return false;
    }
    let Some(rest) = link.path().trim_matches('/').strip_prefix("memos/") else {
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
mod tests {
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_core::{Reply, Request};
    use rb_infra::test_support::{MockHttpServer, MockResponse, shared_http};

    use super::*;

    fn runtime_with_memos(
        base_url: &str,
        admins: Vec<String>,
    ) -> std::sync::Arc<rb_infra::Runtime> {
        let mut cfg = rb_infra::config::Config::default();
        cfg.memos.url = base_url.to_string();
        cfg.memos.token = rb_infra::config::Secret::new("memo-tok");
        cfg.server.admin_user_ids = admins;
        rb_infra::Runtime::with_http(
            cfg,
            rb_store::Db::open_in_memory().unwrap(),
            shared_http().unwrap(),
        )
    }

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

    #[tokio::test]
    async fn memo_poll_retries_until_ready_respects_now_and_returns_raw_on_timeout() {
        let seq1 = MockHttpServer::spawn_sequence(vec![
            MockResponse::json(r#"{"name":"memos/1","content":"少女祈祷中..."}"#),
            MockResponse::json(r#"{"name":"memos/1","content":"少女祈祷中..."}"#),
            MockResponse::json(r#"{"name":"memos/1","content":"  最终回答正文  "}"#),
        ])
        .await
        .unwrap();
        let rt1 = runtime_with_memos(seq1.url(), Vec::new());
        let inv1 = parse(Request {
            qq: "u1".to_string(),
            ref_text: format!("{}/memos/1", seq1.url()),
            msg: "m".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx1 = SkillContext::for_test(&rt1, &inv1, "m", "", Locale::Zh, 100);
        let out1 = poll_memo_status_with(
            ctx1,
            "memos/1",
            Duration::from_millis(500),
            Duration::from_millis(10),
        )
        .await
        .unwrap();
        assert_eq!(out1, SkillOutcome::Reply(Reply::text("最终回答正文")));
        assert_eq!(seq1.requests().len(), 3);

        let seq2 = MockHttpServer::spawn_sequence(vec![
            MockResponse::json(r#"{"name":"memos/1","content":"少女祈祷中..."}"#),
            MockResponse::json(r#"{"name":"memos/1","content":"之后才完成"}"#),
        ])
        .await
        .unwrap();
        let rt2 = runtime_with_memos(seq2.url(), Vec::new());
        let inv2 = parse(Request {
            qq: "u1".to_string(),
            ref_text: format!("{}/memos/1", seq2.url()),
            msg: "#now m".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx2 = SkillContext::for_test(&rt2, &inv2, "m", "", Locale::Zh, 100);
        let out2 = poll_memo_status_with(
            ctx2,
            "memos/1",
            Duration::from_millis(500),
            Duration::from_millis(10),
        )
        .await
        .unwrap();
        assert_eq!(out2, SkillOutcome::Reply(Reply::text("少女祈祷中...")));
        assert_eq!(seq2.requests().len(), 1);

        let seq3 = MockHttpServer::spawn_sequence(vec![MockResponse::json(
            r#"{"name":"memos/1","content":"少女祈祷中..."}"#,
        )])
        .await
        .unwrap();
        let rt3 = runtime_with_memos(seq3.url(), Vec::new());
        let inv3 = parse(Request {
            qq: "u1".to_string(),
            ref_text: format!("{}/memos/1", seq3.url()),
            msg: "m".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx3 = SkillContext::for_test(&rt3, &inv3, "m", "", Locale::Zh, 100);
        let out3 = poll_memo_status_with(
            ctx3,
            "memos/1",
            Duration::from_millis(45),
            Duration::from_millis(15),
        )
        .await
        .unwrap();
        assert_eq!(out3, SkillOutcome::Reply(Reply::text("少女祈祷中...")));
        assert!(seq3.requests().len() >= 2);

        let unconfigured_rt = crate::context::test_rt();
        let inv_url = parse(Request {
            qq: "u1".to_string(),
            msg: "m https://memos.example.com/memos/abc123".to_string(),
            ..Default::default()
        })
        .unwrap();
        let err_unconf = crate::dispatch_message(
            &unconfigured_rt,
            &inv_url,
            &rb_store::UserPref::default(),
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
        let out_prose = crate::dispatch_message(
            &unconfigured_rt,
            &inv_prose,
            &rb_store::UserPref::default(),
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
        let srv = MockHttpServer::spawn_sequence(vec![MockResponse::json(
            r#"{"name":"memos/p1","content":"memo body"}"#,
        )])
        .await
        .unwrap();
        let rt = runtime_with_memos(srv.url(), vec!["admin1".to_string()]);
        let non_admin_inv = parse(Request {
            qq: "u1".to_string(),
            msg: "m".to_string(),
            ..Default::default()
        })
        .unwrap();
        let non_admin_ctx = SkillContext::for_test(&rt, &non_admin_inv, "m", "", Locale::En, 100);
        assert!(matches!(
            poll_memo_status_with(
                non_admin_ctx,
                "memos/unrecorded",
                Duration::from_millis(50),
                Duration::from_millis(10),
            )
            .await
            .unwrap(),
            SkillOutcome::Reply(rb_core::Reply::Text { ref text, .. }) if text == "memo body"
        ));

        rt.record_bot_memo("memos/bot1");
        let bot_ctx = SkillContext::for_test(&rt, &non_admin_inv, "m", "", Locale::En, 100);
        assert!(matches!(
            poll_memo_status_with(
                bot_ctx,
                "memos/bot1",
                Duration::from_millis(50),
                Duration::from_millis(10),
            )
            .await
            .unwrap(),
            SkillOutcome::Reply(rb_core::Reply::Text { ref text, .. }) if text == "memo body"
        ));

        let admin_inv = parse(Request {
            qq: "admin1".to_string(),
            msg: "m".to_string(),
            ..Default::default()
        })
        .unwrap();
        let admin_ctx = SkillContext::for_test(&rt, &admin_inv, "m", "", Locale::En, 100);
        assert!(matches!(
            poll_memo_status_with(
                admin_ctx,
                "memos/unrecorded",
                Duration::from_millis(50),
                Duration::from_millis(10),
            )
            .await
            .unwrap(),
            SkillOutcome::Reply(rb_core::Reply::Text { ref text, .. }) if text == "memo body"
        ));

        let reqs = srv.requests();
        assert_eq!(reqs.len(), 3);
        assert!(!reqs[0].header_contains_ci("authorization:"));
        assert!(reqs[1].header_contains_ci("authorization: bearer memo-tok"));
        assert!(reqs[2].header_contains_ci("authorization: bearer memo-tok"));
    }

    #[tokio::test]
    async fn poll_memo_status_stops_promptly_on_drain() {
        let pending = *MEMO_PENDING.get(Locale::En);
        let srv = MockHttpServer::spawn_sequence(vec![MockResponse::json(format!(
            r#"{{"name":"memos/p1","content":"{pending}"}}"#
        ))])
        .await
        .unwrap();
        let rt = runtime_with_memos(srv.url(), vec![]);
        let inv = parse(Request {
            qq: "u1".to_string(),
            msg: "m".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx = SkillContext::for_test(&rt, &inv, "m", "", Locale::En, 100);
        let drain_rt = std::sync::Arc::clone(&rt);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            drain_rt.active_memo_jobs.begin_drain();
        });
        let started = tokio::time::Instant::now();
        let out = poll_memo_status_with(
            ctx,
            "memos/p1",
            Duration::from_secs(10),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(matches!(
            out,
            SkillOutcome::Reply(rb_core::Reply::Text { ref text, .. }) if text == pending
        ));
    }
}
