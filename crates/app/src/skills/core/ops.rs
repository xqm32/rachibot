//! Operational status, catalog, usage, credit, cloud balance, and logs skills.

use std::fmt::Write as _;
use std::time::Duration;

use futures_util::stream::{self, StreamExt, TryStreamExt};
use rb_core::i18n::LocaleTable;
use rb_core::time::{format_shanghai_datetime, format_utc_date, parse_flexible_utc_secs};
use rb_core::{ActionButton, DomainError, Result, SessionKey};
use serde::Deserialize;

use crate::skills::{SkillContext, SkillOutcome};

struct OpsText {
    usage_empty: &'static str,
    usage_model: &'static str,
    usage_last: &'static str,
    usage_last_cost: &'static str,
    usage_total_cost: &'static str,
    usage_summary: &'static str,
    models_empty: &'static str,
    models_truncated: &'static str,
    logs_not_configured: &'static str,
    logs_syntax: &'static str,
    logs_footer: &'static str,
    log_syntax: &'static str,
    logs_invalid_env: &'static str,
    logs_when_empty: &'static str,
    logs_when_invalid: &'static str,
    logs_not_found: &'static str,
    logs_no_cache: &'static str,
    logs_index_out_of_range: &'static str,
    status_body: &'static str,
    status_no_caps: &'static str,
    deepseek_balance_unavailable: &'static str,
    deepseek_balance_empty: &'static str,
    deepseek_balance_line: &'static str,
}

static TEXT: LocaleTable<OpsText> = LocaleTable {
    zh: &OpsText {
        usage_empty: "当前会话还没有用量记录（请先发起一次模型对话）",
        usage_model: "🤖 最近模型：{model}",
        usage_last: "📊 最近用量：{total}（输入 {in_tok} / 输出 {out_tok} / 推理 {reason_tok}）",
        usage_last_cost: "💵 本次费用：${cost}",
        usage_total_cost: "💳 累计费用：${cost}",
        usage_summary: "📈 累计：{calls} 次调用 · 输入 {in_tok} / 输出 {out_tok} tokens",
        models_empty: "📭 未找到匹配的模型",
        models_truncated: "… 共 {total} 个模型，可用 /x models <关键词> 筛选或加 #all 查看全部",
        logs_not_configured: "未配置日志对象存储（Logs S3）",
        logs_syntax: "/x logs <环境名>（可选 #all / #when:<日期>）",
        logs_footer: "\n\n💡 下载链接：/x log <序号>",
        log_syntax: "/x log <序号>（需先用 /x logs <环境名> 获取列表）",
        logs_invalid_env: "环境名仅支持字母、数字、点、横线和下划线（最长 64 字符）",
        logs_when_empty: "#when 日期不能为空（支持 YYYY-MM-DD 或 RFC3339）",
        logs_when_invalid: "无效的 #when 日期（支持 YYYY-MM-DD 或 RFC3339）",
        logs_not_found: "未找到环境 {env} 近两日的对局日志",
        logs_no_cache: "当前没有缓存的日志列表，请先发 /x logs <环境名>",
        logs_index_out_of_range: "日志序号 {idx} 超出范围（可选 1~{max}）",
        status_body: "🩺 rachibot 运行状态\n• 运行时长：{uptime}\n• 数据库：SQLite schema v{ver}（{kib} KiB）\n• 存储计数：entries {entries} / revisions {revs} / prefs {prefs} / sessions {sessions} / usage {usage} / plugin_kv {pkv}\n• 已启用能力：{caps}",
        status_no_caps: "无外部集成",
        deepseek_balance_unavailable: "DeepSeek 账户状态：不可用 / 余额不足",
        deepseek_balance_empty: "DeepSeek 暂无余额明细",
        deepseek_balance_line: "{sym}{total} {currency}（充值 {topped} + 赠金 {granted}）",
    },
    en: &OpsText {
        usage_empty: "No usage recorded in this session yet (send a model prompt first)",
        usage_model: "🤖 Last model: {model}",
        usage_last: "📊 Last tokens: {total} (in {in_tok} / out {out_tok} / reasoning {reason_tok})",
        usage_last_cost: "💵 Last cost: ${cost}",
        usage_total_cost: "💳 Total cost: ${cost}",
        usage_summary: "📈 Total: {calls} calls · {in_tok} in / {out_tok} out tokens",
        models_empty: "📭 No matching models found",
        models_truncated: "… {total} models total; filter with /x models <keyword> or pass #all",
        logs_not_configured: "Logs S3 storage is not configured",
        logs_syntax: "/x logs <env> (optional #all / #when:<date>)",
        logs_footer: "\n\n💡 Presign URL: /x log <index>",
        log_syntax: "/x log <index> (run /x logs <env> first)",
        logs_invalid_env: "Environment name may only contain letters, digits, '.', '-', and '_' (max 64 chars)",
        logs_when_empty: "#when date cannot be empty (use YYYY-MM-DD or RFC3339)",
        logs_when_invalid: "Invalid #when date (use YYYY-MM-DD or RFC3339)",
        logs_not_found: "No logs found for environment {env} in the past 2 days",
        logs_no_cache: "No cached log list; run /x logs <env> first",
        logs_index_out_of_range: "Log index {idx} out of range (1-{max})",
        status_body: "🩺 rachibot Runtime Status\n• Uptime: {uptime}\n• SQLite: schema v{ver} ({kib} KiB)\n• Rows: entries {entries} / revisions {revs} / prefs {prefs} / sessions {sessions} / usage {usage} / plugin_kv {pkv}\n• Active capabilities: {caps}",
        status_no_caps: "none",
        deepseek_balance_unavailable: "DeepSeek account: unavailable / insufficient balance",
        deepseek_balance_empty: "No DeepSeek balance entries returned",
        deepseek_balance_line: "{sym}{total} {currency} (topped-up {topped} + granted {granted})",
    },
};

fn format_uptime(secs: i64) -> String {
    let s = secs.max(0);
    let d = s / 86_400;
    let h = (s % 86_400) / 3_600;
    let m = (s % 3_600) / 60;
    let rem = s % 60;
    if d > 0 {
        format!("{d}d{h}h{m}m")
    } else if h > 0 {
        format!("{h}h{m}m")
    } else if m > 0 {
        format!("{m}m{rem}s")
    } else {
        format!("{rem}s")
    }
}

pub(crate) async fn run_status(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TEXT);
    let (schema_ver, st) = ctx
        .db()
        .read(|db| Ok((db.schema_version()?, db.stats()?)))
        .await?;
    let size_kib = st.page_size.saturating_mul(st.page_count) / 1024;
    let uptime_secs = ctx.now_unix.saturating_sub(ctx.rt.started_at).max(0);
    let caps = ctx.rt.cfg.capabilities();

    if ctx.has_tag("raw") {
        return ctx.reply_json(serde_json::json!({
            "schemaVersion": schema_ver,
            "sizeKib": size_kib,
            "uptimeSecs": uptime_secs,
            "storage": st,
            "capabilities": caps,
        }));
    }

    let cap_flags = [
        (caps.gemini, "gemini"),
        (caps.openrouter, "openrouter"),
        (caps.opencode, "opencode"),
        (caps.deepseek, "deepseek"),
        (caps.s3, "s3"),
        (caps.logs_s3, "logs_s3"),
        (caps.telegram, "telegram"),
        (caps.discord, "discord"),
        (caps.memos, "memos"),
        (caps.fuzzy_match, "cards"),
        (caps.aliyun, "aliyun"),
        (caps.api_auth, "api_auth"),
        (caps.otel, "otel"),
    ];
    let enabled: Vec<&str> = cap_flags
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
    let caps_s = if enabled.is_empty() {
        txt.status_no_caps.to_string()
    } else {
        enabled.join(", ")
    };

    let uptime_s = format_uptime(uptime_secs);
    let ver_s = schema_ver.to_string();
    let kib_s = size_kib.to_string();
    let e_s = st.entries.to_string();
    let r_s = st.revisions.to_string();
    let p_s = st.user_prefs.to_string();
    let s_s = st.sessions.to_string();
    let u_s = st.session_usage.to_string();
    let pkv_s = st.plugin_kv.to_string();
    ctx.reply(ctx.render(
        txt.status_body,
        &[
            ("uptime", &uptime_s),
            ("ver", &ver_s),
            ("kib", &kib_s),
            ("entries", &e_s),
            ("revs", &r_s),
            ("prefs", &p_s),
            ("sessions", &s_s),
            ("usage", &u_s),
            ("pkv", &pkv_s),
            ("caps", &caps_s),
        ],
    ))
}

pub(crate) async fn run_usage(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TEXT);
    let qq = ctx.inv.qq.clone();
    let group = ctx.inv.group.clone();
    let now = ctx.now_unix;
    let Some(stats) = ctx
        .db()
        .read(move |db| {
            db.sessions().get_usage(
                SessionKey {
                    qq: &qq,
                    group: &group,
                },
                now,
            )
        })
        .await?
    else {
        return Err(ctx.not_found(txt.usage_empty, &[]));
    };

    if ctx.has_tag("raw") {
        let raw_json = serde_json::to_value(&stats)
            .map_err(|e| DomainError::internal(format!("encode usage json: {e}")))?;
        return ctx.reply_json(raw_json);
    }

    let mut lines = Vec::with_capacity(6);
    if !stats.last_model.is_empty() {
        lines.push(ctx.render(txt.usage_model, &[("model", &stats.last_model)]));
    }
    let (lt, li, lo, lr) = (
        stats.last_total.to_string(),
        stats.last_in.to_string(),
        stats.last_out.to_string(),
        stats.last_reasoning.to_string(),
    );
    lines.push(ctx.render(
        txt.usage_last,
        &[
            ("total", &lt),
            ("in_tok", &li),
            ("out_tok", &lo),
            ("reason_tok", &lr),
        ],
    ));
    if let Some(c) = stats.last_cost {
        let c_s = format!("{c:.6}");
        lines.push(ctx.render(txt.usage_last_cost, &[("cost", &c_s)]));
    }
    if stats.total_cost > 0.0 {
        let tc_s = format!("{:.6}", stats.total_cost);
        lines.push(ctx.render(txt.usage_total_cost, &[("cost", &tc_s)]));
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

fn format_model_lines(mut lines: Vec<String>, show_all: bool, txt: &OpsText) -> String {
    const MODEL_LIST_CAP: usize = 30;
    if !show_all && lines.len() > MODEL_LIST_CAP {
        let total = lines.len().to_string();
        lines.truncate(MODEL_LIST_CAP);
        lines.push(rb_core::i18n::render(
            txt.models_truncated,
            &[("total", &total)],
        ));
    }
    lines.join("\n")
}

pub(crate) async fn run_models(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if ctx.trigger.token().eq_ignore_ascii_case("models")
        && ctx.arg().split_whitespace().count() > 1
    {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TEXT);
    let filter_lower = ctx.arg().trim().to_ascii_lowercase();
    let show_all = ctx.has_tag("all");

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
        return ctx.reply(format_model_lines(lines, show_all, txt));
    }

    if ctx.has_tag("deepseek") {
        let models = ctx.rt.providers.deepseek.list_models().await?;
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
        return ctx.reply(format_model_lines(lines, show_all, txt));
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
    ctx.reply(format_model_lines(lines, show_all, txt))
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
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    if ctx.has_tag("deepseek") {
        let bal = ctx.rt.providers.deepseek.get_balance().await?;
        if ctx.has_tag("raw") {
            let raw_json = serde_json::to_value(&bal)
                .map_err(|e| DomainError::internal(format!("encode deepseek balance: {e}")))?;
            return ctx.reply_json(raw_json);
        }
        let txt = ctx.text(&TEXT);
        if bal.balance_infos.is_empty() {
            return ctx.reply(if bal.is_available {
                txt.deepseek_balance_empty
            } else {
                txt.deepseek_balance_unavailable
            });
        }
        let mut lines = Vec::with_capacity(bal.balance_infos.len() + 1);
        for info in &bal.balance_infos {
            let sym = match info.currency.as_str() {
                "CNY" => "¥",
                "USD" => "$",
                _ => "",
            };
            lines.push(ctx.render(
                txt.deepseek_balance_line,
                &[
                    ("sym", sym),
                    ("total", &info.total_balance),
                    ("currency", &info.currency),
                    ("topped", &info.topped_up_balance),
                    ("granted", &info.granted_balance),
                ],
            ));
        }
        if !bal.is_available {
            lines.push(txt.deepseek_balance_unavailable.to_string());
        }
        return ctx.reply(lines.join("\n"));
    }
    let (total_credits, total_usage) = ctx.rt.providers.openrouter.get_credits().await?;
    let remaining = total_credits - total_usage;
    if ctx.has_tag("raw") {
        return ctx.reply_json(serde_json::json!({
            "totalCredits": total_credits,
            "totalUsage": total_usage,
            "remaining": remaining,
        }));
    }
    ctx.reply(format!(
        "💰 ${total_credits:.2}\n💸 ${total_usage:.2}\n🤑 ${remaining:.2}"
    ))
}

pub(crate) async fn run_balance(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    ctx.require_admin_if_configured()?;
    let bal = ctx.query_aliyun_balance().await?;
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
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    m: MatchLogMeta,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct MatchLogMeta {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    room_id: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    players: Vec<MatchLogPlayer>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MatchLogPlayer {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
}

fn parse_logs_when(ctx: SkillContext<'_>, txt: &OpsText) -> Result<i64> {
    if !ctx.has_tag("when") {
        return Ok(ctx.now_unix);
    }
    let trimmed = ctx.tag("when").map_or("", str::trim);
    if trimmed.is_empty() {
        return Err(DomainError::bad_input(txt.logs_when_empty));
    }
    parse_flexible_utc_secs(trimmed).ok_or_else(|| DomainError::bad_input(txt.logs_when_invalid))
}

pub(crate) async fn run_logs(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let trimmed_arg = ctx.arg().trim();
    if trimmed_arg.parse::<usize>().is_ok() {
        return run_log_item(ctx).await;
    }
    if trimmed_arg.split_whitespace().count() > 1 {
        return Ok(SkillOutcome::Pass);
    }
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
    ctx.require_admin_if_configured()?;

    let base_ts = parse_logs_when(ctx, txt)?;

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
    let now = ctx.now_unix;
    ctx.db()
        .write(move |db| {
            db.namespace::<Vec<String>>("logs").set_with_ttl(
                &scope,
                "latest",
                &keys,
                now,
                Some(now.saturating_add(3600)),
            )
        })
        .await?;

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
    let count = indexed_rows.len();
    let rows: Vec<String> = indexed_rows.into_iter().map(|(_, s)| s).collect();
    let mut body = rows.join("\n\n");
    if !ctx.surface().supports_buttons() {
        body.push_str(txt.logs_footer);
    }
    let btn_items: Vec<ActionButton> = (1..=count.min(10))
        .map(|i| ActionButton {
            label: format!("📥 #{i}"),
            data: format!("log:{i}"),
        })
        .collect();
    let buttons = rb_core::ui::pack_button_rows(btn_items, 5);
    ctx.reply_buttons(body, buttons)
}

pub(crate) async fn run_log_item(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let (raw_idx, tail) = ctx.split_arg();
    if !tail.trim().is_empty() || (!raw_idx.is_empty() && raw_idx.parse::<usize>().is_err()) {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TEXT);
    if !ctx.rt.logs_s3.configured() {
        return Err(DomainError::unavailable(txt.logs_not_configured));
    }
    let Ok(idx) = raw_idx.parse::<usize>() else {
        return Err(ctx.usage(txt.log_syntax, "/x log 1"));
    };
    ctx.require_admin_if_configured()?;

    let scope = ctx.group_scope();
    let now = ctx.now_unix;
    let Some(keys) = ctx
        .db()
        .read(move |db| {
            db.namespace::<Vec<String>>("logs")
                .get(&scope, "latest", now)
        })
        .await?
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
            .sync_db()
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

        let status_req = parse(Request {
            msg: "status".to_string(),
            ..Default::default()
        })
        .unwrap();
        let status_out = dispatch_message(
            &rt,
            &status_req,
            &status_req.msg,
            Locale::Zh,
            rt.started_at + 65,
        )
        .await
        .unwrap();
        assert!(matches!(
            status_out,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("1m5s") && text.contains("SQLite schema v")
        ));

        let status_pass = parse(Request {
            msg: "status check for my server".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            dispatch_message(
                &rt,
                &status_pass,
                &status_pass.msg,
                Locale::En,
                rt.started_at
            )
            .await
            .unwrap(),
            SkillOutcome::Pass
        );

        let log_math_pass = parse(Request {
            msg: "log 2 of 8".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            dispatch_message(
                &rt,
                &log_math_pass,
                &log_math_pass.msg,
                Locale::En,
                rt.started_at
            )
            .await
            .unwrap(),
            SkillOutcome::Pass
        );

        for msg in ["models for coding", "models vs agents", "models in pytorch"] {
            let req = parse(Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(
                dispatch_message(&rt, &req, &req.msg, Locale::En, rt.started_at)
                    .await
                    .unwrap(),
                SkillOutcome::Pass,
                "msg={msg}"
            );
        }

        let bare_when_inv = parse(Request {
            msg: "#WHEN logs prod".to_string(),
            ..Default::default()
        })
        .unwrap();
        let when_ctx = SkillContext {
            rt: &rt,
            inv: &bare_when_inv,
            trigger: crate::skills::TriggerKind::Command {
                word: "logs",
                arg: "prod",
            },
            locale: Locale::En,
            now_unix: 1_700_000_000,
        };
        let err = parse_logs_when(when_ctx, when_ctx.text(&TEXT)).unwrap_err();
        assert_eq!(err.kind(), rb_core::ErrorKind::InvalidInput);
        assert_eq!(err.render(Locale::En), TEXT.en.logs_when_empty);

        let log_doc: MatchLogDoc = serde_json::from_str(
            r#"{"m":{"roomId":7,"players":[{"name":null},{"name":"Alice"}]}}"#,
        )
        .unwrap();
        assert_eq!(log_doc.m.room_id, 7);
        assert_eq!(log_doc.m.players.len(), 2);
        assert_eq!(log_doc.m.players[0].name, "");
        assert_eq!(log_doc.m.players[1].name, "Alice");

        let null_room: MatchLogDoc =
            serde_json::from_str(r#"{"m":{"roomId":null,"players":null}}"#).unwrap();
        assert_eq!(null_room.m.room_id, 0);
        assert_eq!(null_room.m.players.len(), 0);
    }
}
