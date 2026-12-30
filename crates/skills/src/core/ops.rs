//! Operational status, catalog, usage, credit, and cloud balance skills.

use std::fmt::Write as _;

use rb_core::{DomainError, Result, SessionKey, locale_text};

use crate::{SkillContext, SkillOutcome};

locale_text!(TEXT (OpsText) => {
    usage_empty: {
        zh: "当前会话还没有用量记录（请先发起一次模型对话）",
        en: "No usage recorded in this session yet (send a model prompt first)",
    },
    usage_model: { zh: "🤖 最近模型：{model}", en: "🤖 Last model: {model}" },
    usage_last: {
        zh: "📊 最近用量：{total}（输入 {in_tok} / 输出 {out_tok} / 推理 {reason_tok}）",
        en: "📊 Last tokens: {total} (in {in_tok} / out {out_tok} / reasoning {reason_tok})",
    },
    usage_last_cost: { zh: "💵 本次费用：${cost}", en: "💵 Last cost: ${cost}" },
    usage_total_cost: { zh: "💳 累计费用：${cost}", en: "💳 Total cost: ${cost}" },
    usage_summary: {
        zh: "📈 累计：{calls} 次调用 · 输入 {in_tok} / 输出 {out_tok} tokens",
        en: "📈 Total: {calls} calls · {in_tok} in / {out_tok} out tokens",
    },
    models_empty: { zh: "📭 未找到匹配的模型", en: "📭 No matching models found" },
    models_truncated: {
        zh: "… 共 {total} 个模型，可用 /x models <关键词> 筛选或加 #all 查看全部",
        en: "… {total} models total; filter with /x models <keyword> or pass #all",
    },
    status_body: {
        zh: "🩺 rachibot 运行状态\n• 运行时长：{uptime}\n• 数据库：SQLite schema v{ver}（{kib} KiB）\n• 存储计数：entries {entries} / revisions {revs} / prefs {prefs} / sessions {sessions} / usage {usage} / plugin_kv {pkv}\n• 已启用能力：{caps}",
        en: "🩺 rachibot Runtime Status\n• Uptime: {uptime}\n• SQLite: schema v{ver} ({kib} KiB)\n• Rows: entries {entries} / revisions {revs} / prefs {prefs} / sessions {sessions} / usage {usage} / plugin_kv {pkv}\n• Active capabilities: {caps}",
    },
    status_no_caps: { zh: "无外部集成", en: "none" },
    stats_header: {
        zh: "📊 近 {days} 天匿名聚合统计（已记录 {recorded} 天）",
        en: "📊 Trailing {days}-day zero-PII usage stats ({recorded} day(s) recorded)",
    },
    stats_surfaces: { zh: "入口", en: "Surfaces" },
    stats_providers: { zh: "模型后端", en: "Providers" },
    stats_outcomes: { zh: "结果", en: "Outcomes" },
    stats_top_skills: { zh: "热门技能", en: "Top skills" },
    stats_zero_skills: {
        zh: "零命中技能（{count}）：{sample}",
        en: "Zero-hit skills ({count}): {sample}",
    },
    stats_none: { zh: "无", en: "none" },
    deepseek_balance_unavailable: {
        zh: "DeepSeek 账户状态：不可用 / 余额不足",
        en: "DeepSeek account: unavailable / insufficient balance",
    },
    deepseek_balance_empty: {
        zh: "DeepSeek 暂无余额明细",
        en: "No DeepSeek balance entries returned",
    },
    deepseek_balance_line: {
        zh: "{sym}{total} {currency}（充值 {topped} + 赠金 {granted}）",
        en: "{sym}{total} {currency} (topped-up {topped} + granted {granted})",
    },
});

fn format_uptime(secs: i64) -> String {
    let s = secs.max(0);
    let (d, h, m, rem) = (s / 86_400, (s % 86_400) / 3_600, (s % 3_600) / 60, s % 60);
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

fn format_kv_counts(map: &std::collections::BTreeMap<String, u64>, none_label: &str) -> String {
    if map.is_empty() {
        return none_label.to_string();
    }
    let mut items: Vec<(&str, u64)> = map.iter().map(|(k, &v)| (k.as_str(), v)).collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    items
        .into_iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

async fn run_status_stats(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    const WINDOW_DAYS: usize = 30;
    ctx.require_admin_if_configured()?;
    let txt = ctx.text(&TEXT);
    let summary = ctx
        .rt
        .telemetry
        .read_summary(ctx.db(), ctx.now_unix, WINDOW_DAYS)
        .await?;
    let zero_hit_skills: Vec<&'static str> = crate::SkillId::ALL
        .iter()
        .copied()
        .map(crate::SkillId::name)
        .filter(|name| summary.counters.skills.get(*name).copied().unwrap_or(0) == 0)
        .collect();
    if ctx.has_tag("raw") {
        return ctx.reply_json(serde_json::json!({
            "windowDays": WINDOW_DAYS,
            "daysRecorded": summary.days_recorded,
            "surfaces": summary.counters.surfaces,
            "providers": summary.counters.providers,
            "skills": summary.counters.skills,
            "outcomes": summary.counters.outcomes,
            "zeroHitSkillCount": zero_hit_skills.len(),
            "zeroHitSkills": zero_hit_skills,
        }));
    }
    let mut out = ctx.render_fmt(
        txt.stats_header,
        &[("days", &WINDOW_DAYS), ("recorded", &summary.days_recorded)],
    );
    let surfaces_s = format_kv_counts(&summary.counters.surfaces, txt.stats_none);
    let providers_s = format_kv_counts(&summary.counters.providers, txt.stats_none);
    let outcomes_s = format_kv_counts(&summary.counters.outcomes, txt.stats_none);
    let _ = write!(
        out,
        "\n• {}: {surfaces_s}\n• {}: {providers_s}\n• {}: {outcomes_s}",
        txt.stats_surfaces, txt.stats_providers, txt.stats_outcomes
    );
    let mut top_skills: Vec<(&str, u64)> = summary
        .counters
        .skills
        .iter()
        .map(|(k, &v)| (k.as_str(), v))
        .collect();
    top_skills.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let top_s = if top_skills.is_empty() {
        txt.stats_none.to_string()
    } else {
        top_skills
            .into_iter()
            .take(12)
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let _ = write!(out, "\n• {}: {top_s}", txt.stats_top_skills);
    let sample_s = if zero_hit_skills.is_empty() {
        txt.stats_none.to_string()
    } else {
        let mut s = zero_hit_skills
            .iter()
            .copied()
            .take(12)
            .collect::<Vec<_>>()
            .join(", ");
        if zero_hit_skills.len() > 12 {
            s.push_str(", …");
        }
        s
    };
    let _ = write!(
        out,
        "\n• {}",
        ctx.render_fmt(
            txt.stats_zero_skills,
            &[("count", &zero_hit_skills.len()), ("sample", &sample_s)],
        )
    );
    ctx.reply(out)
}

pub(crate) async fn run_status(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    if ctx.has_tag("stats") {
        return run_status_stats(ctx).await;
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
    let enabled: Vec<&str> = [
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
    ]
    .into_iter()
    .filter_map(|(on, name)| on.then_some(name))
    .collect();
    let caps_s = if enabled.is_empty() {
        txt.status_no_caps.to_string()
    } else {
        enabled.join(", ")
    };
    let uptime_s = format_uptime(uptime_secs);
    ctx.reply(ctx.render_fmt(
        txt.status_body,
        &[
            ("uptime", &uptime_s),
            ("ver", &schema_ver),
            ("kib", &size_kib),
            ("entries", &st.entries),
            ("revs", &st.revisions),
            ("prefs", &st.user_prefs),
            ("sessions", &st.sessions),
            ("usage", &st.session_usage),
            ("pkv", &st.plugin_kv),
            ("caps", &caps_s),
        ],
    ))
}

pub(crate) async fn run_usage(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TEXT);
    let (qq, group, now) = (ctx.inv.qq.clone(), ctx.inv.group.clone(), ctx.now_unix);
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
        return ctx.reply_json(
            serde_json::to_value(&stats)
                .map_err(|e| DomainError::internal(format!("encode usage json: {e}")))?,
        );
    }
    let mut lines = Vec::with_capacity(6);
    if !stats.last_model.is_empty() {
        lines.push(ctx.render(txt.usage_model, &[("model", &stats.last_model)]));
    }
    lines.push(ctx.render_fmt(
        txt.usage_last,
        &[
            ("total", &stats.last_total),
            ("in_tok", &stats.last_in),
            ("out_tok", &stats.last_out),
            ("reason_tok", &stats.last_reasoning),
        ],
    ));
    if let Some(c) = stats.last_cost {
        lines.push(ctx.render_fmt(txt.usage_last_cost, &[("cost", &format_args!("{c:.6}"))]));
    }
    if stats.total_cost > 0.0 {
        lines.push(ctx.render_fmt(
            txt.usage_total_cost,
            &[("cost", &format_args!("{:.6}", stats.total_cost))],
        ));
    }
    lines.push(ctx.render_fmt(
        txt.usage_summary,
        &[
            ("calls", &stats.total_calls),
            ("in_tok", &stats.total_in),
            ("out_tok", &stats.total_out),
        ],
    ));
    ctx.reply(lines.join("\n"))
}

fn format_model_lines(mut lines: Vec<String>, show_all: bool, txt: &OpsText) -> String {
    const MODEL_LIST_CAP: usize = 30;
    if !show_all && lines.len() > MODEL_LIST_CAP {
        let total = lines.len();
        lines.truncate(MODEL_LIST_CAP);
        lines.push(rb_core::i18n::render_fmt(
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

    if ctx.has_tag("gemini") || ctx.has_tag("deepseek") {
        let models = if ctx.has_tag("gemini") {
            ctx.rt.providers.gemini.list_models().await?
        } else {
            ctx.rt.providers.deepseek.list_models().await?
        };
        if ctx.has_tag("raw") {
            return ctx.reply_json(serde_json::Value::Array(
                models.into_iter().map(serde_json::Value::String).collect(),
            ));
        }
        let lines: Vec<String> = models
            .into_iter()
            .filter(|id| filter_lower.is_empty() || id.to_ascii_lowercase().contains(&filter_lower))
            .collect();
        return ctx.reply(if lines.is_empty() {
            txt.models_empty.to_string()
        } else {
            format_model_lines(lines, show_all, txt)
        });
    }

    let catalog = ctx.rt.providers.openrouter.list_models().await?;
    if ctx.has_tag("raw") {
        return ctx.reply_json(
            serde_json::to_value(&catalog)
                .map_err(|e| DomainError::internal(format!("encode models json: {e}")))?,
        );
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
    ctx.reply(if lines.is_empty() {
        txt.models_empty.to_string()
    } else {
        format_model_lines(lines, show_all, txt)
    })
}

fn format_per_million(raw: &str) -> String {
    raw.parse::<f64>().map_or_else(
        |_| raw.to_string(),
        |v| {
            format!("{:.4}", v * 1_000_000.0)
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_string()
        },
    )
}

pub(crate) async fn run_credits(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    ctx.require_admin_if_configured()?;
    if ctx.has_tag("deepseek") {
        let bal = ctx.rt.providers.deepseek.get_balance().await?;
        if ctx.has_tag("raw") {
            return ctx
                .reply_json(serde_json::to_value(&bal).map_err(|e| {
                    DomainError::internal(format!("encode deepseek balance: {e}"))
                })?);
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
    ctx.reply(ctx.query_aliyun_balance().await?)
}

#[cfg(test)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_core::{Reply, Request, SessionKey, Usage};

    use crate::{SkillOutcome, dispatch_message};

    #[tokio::test]
    async fn usage_status_and_non_models_list_work() {
        let rt = crate::context::test_rt();
        let pref = rb_store::UserPref::default();
        for msg in [
            "list top Rust crates",
            "status check for my server",
            "models for coding",
            "models vs agents",
            "models in pytorch",
        ] {
            let inv = parse(Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(
                dispatch_message(&rt, &inv, &pref, &inv.msg, Locale::En, rt.started_at)
                    .await
                    .unwrap(),
                SkillOutcome::Pass,
                "msg={msg}"
            );
        }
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
        let inv_u = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "usage".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(
            matches!(dispatch_message(&rt, &inv_u, &pref, &inv_u.msg, Locale::En, 1_700_000_000).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("Total: 1 calls"))
        );
        let inv_s = parse(Request {
            msg: "status".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(
            matches!(dispatch_message(&rt, &inv_s, &pref, &inv_s.msg, Locale::Zh, rt.started_at + 65).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("1m5s") && text.contains("SQLite schema v"))
        );
    }

    #[tokio::test]
    async fn status_stats_markdown_json_and_admin_gate() {
        let mut cfg = rb_infra::config::Config::default();
        cfg.server.admin_user_ids.push("admin_1".to_string());
        let rt = rb_infra::test_support::runtime_with_config(cfg).unwrap();
        let pref = rb_store::UserPref::default();
        let now = 1_798_502_400;

        rt.telemetry.record_surface("discord");
        rt.telemetry.record_provider("gemini");
        rt.telemetry.record_skill("help");
        rt.telemetry.record_outcome("ok");
        rt.telemetry.flush_to_db(&rt.db, now).await.unwrap();

        // Non-admin rejected when ADMIN_USER_IDS is configured.
        let inv_denied = parse(Request {
            qq: "user_9".to_string(),
            msg: "status #stats".to_string(),
            ..Default::default()
        })
        .unwrap();
        let err = dispatch_message(&rt, &inv_denied, &pref, &inv_denied.msg, Locale::En, now)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), rb_core::ErrorKind::Forbidden);

        // Admin receives Markdown summary.
        let inv_md = parse(Request {
            qq: "admin_1".to_string(),
            msg: "status #stats".to_string(),
            ..Default::default()
        })
        .unwrap();
        match dispatch_message(&rt, &inv_md, &pref, &inv_md.msg, Locale::En, now)
            .await
            .unwrap()
        {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("30-day zero-PII"), "got: {text}");
                assert!(text.contains("discord: 1"), "got: {text}");
                assert!(text.contains("gemini: 1"), "got: {text}");
                assert!(text.contains("help: 1"), "got: {text}");
            }
            other => panic!("unexpected {other:?}"),
        }

        // Admin with #raw receives JSON payload including zeroHitSkillCount.
        let inv_json = parse(Request {
            qq: "admin_1".to_string(),
            msg: "status #stats #raw".to_string(),
            ..Default::default()
        })
        .unwrap();
        match dispatch_message(&rt, &inv_json, &pref, &inv_json.msg, Locale::En, now)
            .await
            .unwrap()
        {
            SkillOutcome::Reply(Reply::Json(val)) => {
                assert_eq!(val["windowDays"], 30);
                assert_eq!(val["surfaces"]["discord"], 1);
                assert_eq!(val["providers"]["gemini"], 1);
                assert_eq!(val["skills"]["help"], 1);
                assert!(val["zeroHitSkillCount"].as_u64().unwrap() > 0);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
