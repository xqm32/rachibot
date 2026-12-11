//! Operational catalog, usage, credit, cloud balance, and logs skills.

use std::fmt::Write as _;
use std::time::Duration;

use futures_util::stream::{self, StreamExt, TryStreamExt};
use rb_core::i18n::LocaleTable;
use rb_core::time::{format_shanghai_datetime, format_utc_date, parse_flexible_utc_secs};
use rb_core::{DomainError, Result};
use serde::Deserialize;

use crate::infra::aliyun;
use crate::skills::{SkillContext, SkillOutcome};

struct OpsText {
    usage_empty: &'static str,
    usage_summary: &'static str,
    models_empty: &'static str,
    logs_not_configured: &'static str,
    logs_syntax: &'static str,
    log_syntax: &'static str,
    logs_invalid_env: &'static str,
    logs_when_empty: &'static str,
    logs_when_invalid: &'static str,
    logs_not_found: &'static str,
    logs_no_cache: &'static str,
    logs_index_out_of_range: &'static str,
}

static TEXT: LocaleTable<OpsText> = LocaleTable {
    zh: &OpsText {
        usage_empty: "当前会话还没有用量记录（请先发起一次模型对话）",
        usage_summary: "累计: {calls} 次调用 · 输入 {in_tok} / 输出 {out_tok} tokens",
        models_empty: "📭 未找到匹配的模型",
        logs_not_configured: "未配置日志对象存储（Logs S3）",
        logs_syntax: "/x logs <环境名>（可选 #all / #when:<日期>）",
        log_syntax: "/x log <序号>（需先用 /x logs <环境名> 获取列表）",
        logs_invalid_env: "环境名仅支持字母、数字、点、横线和下划线（最长 64 字符）",
        logs_when_empty: "#when 日期不能为空（支持 YYYY-MM-DD 或 RFC3339）",
        logs_when_invalid: "无效的 #when 日期（支持 YYYY-MM-DD 或 RFC3339）",
        logs_not_found: "未找到环境 {env} 近两日的对局日志",
        logs_no_cache: "当前没有缓存的日志列表，请先发 /x logs <环境名>",
        logs_index_out_of_range: "日志序号 {idx} 超出范围（可选 1~{max}）",
    },
    en: &OpsText {
        usage_empty: "No usage recorded in this session yet (send a model prompt first)",
        usage_summary: "Total: {calls} calls · {in_tok} in / {out_tok} out tokens",
        models_empty: "📭 No matching models found",
        logs_not_configured: "Logs S3 storage is not configured",
        logs_syntax: "/x logs <env> (optional #all / #when:<date>)",
        log_syntax: "/x log <index> (run /x logs <env> first)",
        logs_invalid_env: "Environment name may only contain letters, digits, '.', '-', and '_' (max 64 chars)",
        logs_when_empty: "#when date cannot be empty (use YYYY-MM-DD or RFC3339)",
        logs_when_invalid: "Invalid #when date (use YYYY-MM-DD or RFC3339)",
        logs_not_found: "No logs found for environment {env} in the past 2 days",
        logs_no_cache: "No cached log list; run /x logs <env> first",
        logs_index_out_of_range: "Log index {idx} out of range (1-{max})",
    },
};

pub(crate) fn run_usage(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let Some(stats) = ctx.db().sessions().get_usage(ctx.scope(), ctx.now_unix)? else {
        return Err(ctx.not_found(txt.usage_empty, &[]));
    };

    if ctx.has_tag("raw") {
        let raw_json = serde_json::to_value(&stats)
            .map_err(|e| DomainError::internal(format!("encode usage json: {e}")))?;
        return ctx.reply_json(raw_json);
    }

    let mut lines = Vec::with_capacity(6);
    if !stats.last_model.is_empty() {
        lines.push(format!("modelId: {}", stats.last_model));
    }
    lines.push(format!(
        "lastTokens: {} (in {} / out {} / reasoning {})",
        stats.last_total, stats.last_in, stats.last_out, stats.last_reasoning
    ));
    if let Some(c) = stats.last_cost {
        lines.push(format!("lastCost: ${c:.6}"));
    }
    if stats.total_cost > 0.0 {
        lines.push(format!("totalCost: ${:.6}", stats.total_cost));
    }
    let calls_str = stats.total_calls.to_string();
    let in_str = stats.total_in.to_string();
    let out_str = stats.total_out.to_string();
    lines.push(ctx.render(
        txt.usage_summary,
        &[
            ("calls", &calls_str),
            ("in_tok", &in_str),
            ("out_tok", &out_str),
        ],
    ));
    ctx.reply(lines.join("\n"))
}

pub(crate) async fn run_models(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let filter_lower = ctx.arg().trim().to_ascii_lowercase();

    if ctx.has_tag("gemini") {
        let models = ctx.rt.providers.gemini.list_models().await?;
        if ctx.has_tag("raw") {
            return ctx.reply_json(serde_json::Value::Array(
                models.into_iter().map(serde_json::Value::String).collect(),
            ));
        }
        let lines: Vec<String> = models
            .into_iter()
            .filter(|id| filter_lower.is_empty() || id.to_ascii_lowercase().contains(&filter_lower))
            .collect();
        if lines.is_empty() {
            return ctx.reply(txt.models_empty);
        }
        return ctx.reply(lines.join("\n"));
    }

    let catalog = ctx.rt.providers.openrouter.list_models().await?;
    if ctx.has_tag("raw") {
        let raw_json = serde_json::to_value(&catalog)
            .map_err(|e| DomainError::internal(format!("encode models json: {e}")))?;
        return ctx.reply_json(raw_json);
    }

    let show_price = ctx.has_tag("price");
    let mut lines = Vec::new();
    for entry in catalog {
        if !filter_lower.is_empty() && !entry.id.to_ascii_lowercase().contains(&filter_lower) {
            continue;
        }
        if show_price {
            let mut block = entry.id;
            let _ = write!(
                block,
                "\n🤔 ${}/M\n🤖 ${}/M",
                format_per_million(&entry.prompt_price),
                format_per_million(&entry.completion_price)
            );
            lines.push(block);
        } else {
            lines.push(entry.id);
        }
    }
    if lines.is_empty() {
        return ctx.reply(txt.models_empty);
    }
    ctx.reply(lines.join("\n"))
}

fn format_per_million(raw: &str) -> String {
    let Ok(v) = raw.parse::<f64>() else {
        return raw.to_string();
    };
    let per_m = v * 1_000_000.0;
    format!("{per_m:.4}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

pub(crate) async fn run_credits(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let (total_credits, total_usage) = ctx.rt.providers.openrouter.get_credits().await?;
    let remaining = total_credits - total_usage;
    ctx.reply(format!(
        "💰 ${total_credits:.2}\n💸 ${total_usage:.2}\n🤑 ${remaining:.2}"
    ))
}

pub(crate) async fn run_balance(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let bal =
        aliyun::query_account_balance(&ctx.rt.http.trusted, &ctx.rt.aliyun_credentials()).await?;
    ctx.reply(bal)
}

fn is_valid_logs_env(env: &str) -> bool {
    !env.is_empty()
        && env.len() <= 64
        && env != "."
        && env != ".."
        && env
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MatchLogDoc {
    m: MatchLogMeta,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct MatchLogMeta {
    room_id: i64,
    players: Vec<MatchLogPlayer>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MatchLogPlayer {
    name: String,
}

pub(crate) async fn run_logs(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    if !ctx.rt.logs_s3.configured() {
        return Err(DomainError::unavailable(txt.logs_not_configured));
    }
    let (env, _) = ctx.split_arg();
    if env.is_empty() {
        return Err(ctx.usage(txt.logs_syntax, "/x logs prod"));
    }
    if !is_valid_logs_env(env) {
        return Err(DomainError::bad_input(txt.logs_invalid_env));
    }

    let mut base_ts = ctx.now_unix;
    if let Some(when) = ctx.tag("when") {
        let trimmed = when.trim();
        if trimmed.is_empty() {
            return Err(DomainError::bad_input(txt.logs_when_empty));
        }
        base_ts = parse_flexible_utc_secs(trimmed)
            .ok_or_else(|| DomainError::bad_input(txt.logs_when_invalid))?;
    }

    let today_prefix = format!("{env}/logs/{}/", format_utc_date(base_ts));
    let yest_prefix = format!(
        "{env}/logs/{}/",
        format_utc_date(base_ts.saturating_sub(86_400))
    );
    let (today_objs, yest_objs) = tokio::try_join!(
        ctx.rt.logs_s3.list(&today_prefix),
        ctx.rt.logs_s3.list(&yest_prefix),
    )?;

    let mut all_logs: Vec<(crate::infra::clients::ObjectInfo, i64)> = today_objs
        .into_iter()
        .chain(yest_objs)
        .filter_map(|obj| {
            let ts = parse_flexible_utc_secs(&obj.last_modified)?;
            Some((obj, ts))
        })
        .collect();

    if all_logs.is_empty() {
        return Err(ctx.not_found(txt.logs_not_found, &[("env", env)]));
    }

    all_logs.sort_by_key(|a| std::cmp::Reverse(a.1));
    all_logs.truncate(if ctx.has_tag("all") { 50 } else { 5 });

    let keys: Vec<String> = all_logs.iter().map(|(o, _)| o.key.clone()).collect();
    let scope = ctx.group_scope();
    ctx.ns::<Vec<String>>("logs").set_with_ttl(
        &scope,
        "latest",
        &keys,
        ctx.now_unix,
        Some(ctx.now_unix.saturating_add(3600)),
    )?;

    let mut indexed_rows: Vec<(usize, String)> = stream::iter(all_logs.into_iter().enumerate())
        .map(|(idx, (obj, ts))| async move {
            let doc: MatchLogDoc = ctx.rt.logs_s3.get_json(&obj.key).await?;
            let names: Vec<&str> = doc.m.players.iter().map(|p| p.name.as_str()).collect();
            let ts_str = format_shanghai_datetime(ts);
            #[allow(clippy::cast_precision_loss)]
            let kib = (obj.size as f64) / 1024.0;
            Ok::<(usize, String), DomainError>((
                idx,
                format!(
                    "{}. {} 👉 {}\n⏱️ {} ({:.2} KiB)",
                    idx + 1,
                    doc.m.room_id,
                    names.join(" 🆚 "),
                    ts_str,
                    kib
                ),
            ))
        })
        .buffer_unordered(6)
        .try_collect()
        .await?;
    indexed_rows.sort_by_key(|(idx, _)| *idx);
    let rows: Vec<String> = indexed_rows.into_iter().map(|(_, s)| s).collect();
    ctx.reply(rows.join("\n\n"))
}

pub(crate) async fn run_log_item(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    if !ctx.rt.logs_s3.configured() {
        return Err(DomainError::unavailable(txt.logs_not_configured));
    }
    let (raw_idx, _) = ctx.split_arg();
    let Ok(idx) = raw_idx.parse::<usize>() else {
        return Err(ctx.usage(txt.log_syntax, "/x log 1"));
    };

    let scope = ctx.group_scope();
    let Some(keys) = ctx
        .ns::<Vec<String>>("logs")
        .get(&scope, "latest", ctx.now_unix)?
    else {
        return Err(ctx.not_found(txt.logs_no_cache, &[]));
    };
    if idx == 0 || idx > keys.len() {
        let idx_s = idx.to_string();
        let max_s = keys.len().to_string();
        return Err(ctx.not_found(
            txt.logs_index_out_of_range,
            &[("idx", &idx_s), ("max", &max_s)],
        ));
    }
    let presigned = ctx
        .rt
        .logs_s3
        .presign_get(&keys[idx - 1], Duration::from_hours(1))?;
    ctx.reply(presigned)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_core::{Reply, Request, SessionKey, Usage};

    use super::*;
    use crate::skills::dispatch_message;
    use crate::testing::test_runtime;

    #[tokio::test]
    async fn usage_and_non_models_list_work() {
        let rt = test_runtime();

        let inv_list = parse(Request {
            msg: "list top Rust crates".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            dispatch_message(&rt, &inv_list, &inv_list.msg, Locale::En, 1000)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );

        rt.db
            .sessions()
            .record_usage(
                SessionKey {
                    qq: "u1",
                    group: "g1",
                },
                "gemini-2.5-pro",
                &Usage {
                    input_tokens: 40,
                    output_tokens: 60,
                    reasoning_tokens: 0,
                    total_tokens: 100,
                    cost: None,
                },
                2_000_000_000,
                1_700_000_000,
            )
            .unwrap();
        let inv_usage = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "usage".to_string(),
            ..Default::default()
        })
        .unwrap();
        let usage_en = dispatch_message(&rt, &inv_usage, &inv_usage.msg, Locale::En, 1_700_000_000)
            .await
            .unwrap();
        assert!(matches!(
            usage_en,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("Total: 1 calls")
        ));
    }
}
