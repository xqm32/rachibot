//! Revision audit history and rollback skill (`/x history`).

use rb_core::media::split_first_word;
use rb_core::time::format_shanghai_datetime;
use rb_core::{ActionButton, DomainError, Result, locale_text};
use rb_store::EntryKind;

use super::kv::{REDACTED_VALUE, format_rev_value, is_english_stopword, parse_non_empty_key};
use crate::{SkillContext, SkillOutcome};

const DEFAULT_HISTORY_KEY_LIMIT: usize = 5;
const DEFAULT_HISTORY_GLOBAL_LIMIT: usize = 10;
const MAX_HISTORY_LIST_LIMIT: usize = 50;

#[derive(Clone, Copy)]
struct KeyTarget<'a> {
    raw: &'a str,
    kind: EntryKind,
    name: &'a str,
}

fn parse_version_arg(raw: &str) -> Option<usize> {
    raw.trim()
        .trim_start_matches(['v', 'V', '#'])
        .parse::<usize>()
        .ok()
        .filter(|&n| n >= 1)
}

fn is_rollback_subcommand(s: &str) -> bool {
    s.eq_ignore_ascii_case("rollback")
        || s.eq_ignore_ascii_case("restore")
        || s.eq_ignore_ascii_case("revert")
        || matches!(s, "回滚" | "恢复")
}

fn format_actor(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() { "-" } else { trimmed }
}

locale_text!(TEXT (HistoryText) => {
    usage: {
        zh: "/x history [键名] [版本号|list [N]|rollback <版本号>]（支持回复键名与 #all/#raw）",
        en: "/x history [key] [ver|list [N]|rollback <ver>] (supports reply, #all, #raw)",
    },
    empty: { zh: "📭 暂无修改历史", en: "📭 No revision history yet" },
    not_found: { zh: "未找到 {key} 的修改历史", en: "No history found for {key}" },
    version_not_found: {
        zh: "未找到 {key} 的 v{ver} 版本（有效范围：v1..=v{total}）",
        en: "Revision v{ver} not found for {key} (valid: v1..=v{total})",
    },
    recent_header: {
        zh: "📜 最近配置变更（最近 {count} 条）",
        en: "📜 Recent config changes (latest {count})",
    },
    recent_footer: {
        zh: "查看单键历史：/x history <键名>（带 #all 查看最多 50 条）",
        en: "Inspect one key: /x history <key> (#all for up to 50)",
    },
    list_all_header: {
        zh: "📜 {key} 修改历史（共 {total} 条）",
        en: "📜 History for {key} ({total} total)",
    },
    list_slice_header: {
        zh: "📜 {key} 修改历史（最近 {shown} / 共 {total} 条）",
        en: "📜 History for {key} (latest {shown} of {total})",
    },
    list_footer: {
        zh: "查看全文：/x history {key} <序号> · 回滚：/x history {key} rollback <序号>",
        en: "Inspect: /x history {key} <ver> · Rollback: /x history {key} rollback <ver>",
    },
    list_more_suffix: { zh: " · #all 更多", en: " · #all for more" },
    restore_btn: { zh: "↩️ 恢复 v{ver}", en: "↩️ Restore v{ver}" },
    rollback_done: {
        zh: "↩️ 已将 {key} 回滚至 v{from}（新版本 v{to}）",
        en: "↩️ Rolled back {key} to v{from} (now v{to})",
    },
});

pub(crate) async fn run_history(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let (first, tail) = split_first_word(ctx.arg());
    if !first.is_empty()
        && !first.starts_with(['/', '#', '$'])
        && !tail.trim().is_empty()
        && is_english_stopword(first)
    {
        return Ok(SkillOutcome::Pass);
    }
    let ref_trimmed = ctx.inv.ref_text.trim();
    let key = if first.is_empty() {
        if ref_trimmed.is_empty() {
            return exec_history_recent(ctx, txt).await;
        }
        ref_trimmed
    } else {
        first
    };
    let Some((kind, normalized_name)) = parse_non_empty_key(key) else {
        if !first.is_empty() && !first.starts_with(['/', '#', '$']) && !tail.trim().is_empty() {
            return Ok(SkillOutcome::Pass);
        }
        return Err(ctx.usage(txt.usage, "/x history /g"));
    };
    let target = KeyTarget {
        raw: key,
        kind,
        name: &normalized_name,
    };
    let (sub, rest) = split_first_word(tail.trim());
    if sub.eq_ignore_ascii_case("rollback-id") {
        return exec_history_rollback_by_id(ctx, txt, target, rest).await;
    }
    if is_rollback_subcommand(sub) {
        return exec_history_rollback(ctx, txt, target, rest).await;
    }
    if rest.trim().is_empty()
        && let Some(ver) = parse_version_arg(sub)
    {
        return exec_history_version(ctx, txt, target, ver).await;
    }
    if sub.is_empty() || sub.eq_ignore_ascii_case("list") || sub.eq_ignore_ascii_case("ls") {
        return exec_history_list(ctx, txt, target, sub, rest).await;
    }
    if !first.is_empty() && !first.starts_with(['/', '#', '$']) && !tail.trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    Err(ctx.usage(txt.usage, "/x history /g"))
}

async fn exec_history_recent(ctx: SkillContext<'_>, txt: &HistoryText) -> Result<SkillOutcome> {
    let limit = if ctx.has_tag("all") {
        MAX_HISTORY_LIST_LIMIT
    } else {
        DEFAULT_HISTORY_GLOBAL_LIMIT
    };
    let recent = ctx
        .db()
        .read(move |db| db.entries().recent_revisions(limit))
        .await?;
    if recent.is_empty() {
        return ctx.reply(txt.empty);
    }
    if ctx.has_tag("raw") {
        let items: Vec<serde_json::Value> = recent
            .into_iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "key": r.kind.format_key(&r.name),
                    "kind": r.kind.as_str(),
                    "name": r.name,
                    "value": format_rev_value(r.kind, &r.value, None),
                    "updated_by": r.updated_by,
                    "updated_at": r.updated_at,
                })
            })
            .collect();
        return ctx.reply_json(serde_json::Value::Array(items));
    }

    let mut lines = Vec::with_capacity(recent.len() + 3);
    lines.push(ctx.render_fmt(txt.recent_header, &[("count", &recent.len())]));
    for rev in &recent {
        lines.push(format!(
            "• {} · {} · {}\n  {}",
            rev.kind.format_key(&rev.name),
            format_shanghai_datetime(rev.updated_at),
            format_actor(&rev.updated_by),
            format_rev_value(rev.kind, &rev.value, Some(80))
        ));
    }
    lines.push(String::new());
    lines.push(txt.recent_footer.to_string());
    ctx.reply(lines.join("\n"))
}

async fn exec_history_rollback(
    ctx: SkillContext<'_>,
    txt: &HistoryText,
    target: KeyTarget<'_>,
    raw_ver: &str,
) -> Result<SkillOutcome> {
    let Some(ver) = parse_version_arg(raw_ver) else {
        return Err(ctx.usage(txt.usage, "/x history /g rollback 1"));
    };
    ctx.require_admin_if_configured()?;

    let (kind, name_owned, actor, now) = (
        target.kind,
        target.name.to_string(),
        ctx.sender_label().to_string(),
        ctx.now_unix,
    );
    let outcome = ctx
        .db()
        .write(move |db| {
            db.entries()
                .rollback_revision(kind, &name_owned, ver, &actor, now)
        })
        .await?;

    match outcome {
        rb_store::RollbackOutcome::EmptyHistory => {
            Err(ctx.not_found(txt.not_found, &[("key", target.raw)]))
        }
        rb_store::RollbackOutcome::VersionNotFound { total } => {
            Err(DomainError::not_found(ctx.render_fmt(
                txt.version_not_found,
                &[("key", &target.raw), ("ver", &ver), ("total", &total)],
            )))
        }
        rb_store::RollbackOutcome::Applied { value, new_ver, .. } => {
            let headline = ctx.render_fmt(
                txt.rollback_done,
                &[("key", &target.raw), ("from", &ver), ("to", &new_ver)],
            );
            ctx.reply(format!(
                "{headline}\n{}",
                format_rev_value(target.kind, &value, Some(120))
            ))
        }
    }
}

async fn exec_history_rollback_by_id(
    ctx: SkillContext<'_>,
    txt: &HistoryText,
    target: KeyTarget<'_>,
    raw_id: &str,
) -> Result<SkillOutcome> {
    let Ok(rev_id) = raw_id.trim().parse::<i64>() else {
        return Err(ctx.usage(txt.usage, "/x history /g rollback 1"));
    };
    if rev_id <= 0 {
        return Err(ctx.usage(txt.usage, "/x history /g rollback 1"));
    }
    ctx.require_admin_if_configured()?;

    let (kind, name_owned, actor, now) = (
        target.kind,
        target.name.to_string(),
        ctx.sender_label().to_string(),
        ctx.now_unix,
    );
    let outcome = ctx
        .db()
        .write(move |db| {
            db.entries()
                .rollback_revision_by_id(kind, &name_owned, rev_id, &actor, now)
        })
        .await?;

    match outcome {
        rb_store::RollbackOutcome::EmptyHistory => {
            Err(ctx.not_found(txt.not_found, &[("key", target.raw)]))
        }
        rb_store::RollbackOutcome::VersionNotFound { total } => {
            Err(DomainError::not_found(ctx.render_fmt(
                txt.version_not_found,
                &[("key", &target.raw), ("ver", &rev_id), ("total", &total)],
            )))
        }
        rb_store::RollbackOutcome::Applied { value, new_ver, .. } => {
            let headline = ctx.render_fmt(
                txt.rollback_done,
                &[("key", &target.raw), ("from", &rev_id), ("to", &new_ver)],
            );
            ctx.reply(format!(
                "{headline}\n{}",
                format_rev_value(target.kind, &value, Some(120))
            ))
        }
    }
}

async fn exec_history_version(
    ctx: SkillContext<'_>,
    txt: &HistoryText,
    target: KeyTarget<'_>,
    ver: usize,
) -> Result<SkillOutcome> {
    let (kind, name_owned) = (target.kind, target.name.to_string());
    let (total, rev) = ctx
        .db()
        .read(move |db| db.entries().revision_snapshot_at(kind, &name_owned, ver))
        .await?;

    if total == 0 {
        return Err(ctx.not_found(txt.not_found, &[("key", target.raw)]));
    }
    let Some(rev) = rev else {
        return Err(DomainError::not_found(ctx.render_fmt(
            txt.version_not_found,
            &[("key", &target.raw), ("ver", &ver), ("total", &total)],
        )));
    };

    let display_val = format_rev_value(target.kind, &rev.value, None);
    if ctx.has_tag("raw") {
        return ctx.reply_json(serde_json::json!({
            "key": target.raw,
            "version": ver,
            "total": total,
            "id": rev.id,
            "value": display_val,
            "updated_by": rev.updated_by,
            "updated_at": rev.updated_at,
        }));
    }

    let body = format!(
        "📜 {} · v{ver}/{total}\n⏱️ {} · ✍️ {}\n\n{display_val}",
        target.raw,
        format_shanghai_datetime(rev.updated_at),
        format_actor(&rev.updated_by),
    );
    if ver < total && ctx.rt.can_admin_mutate(ctx.inv) {
        let cb = format!("hri:{}:{}", rev.id, target.raw);
        if cb.len() <= 64 {
            let label = ctx.render_fmt(txt.restore_btn, &[("ver", &ver)]);
            return ctx.reply_buttons(body, vec![vec![ActionButton { label, data: cb }]]);
        }
    }
    ctx.reply(body)
}

async fn exec_history_list(
    ctx: SkillContext<'_>,
    txt: &HistoryText,
    target: KeyTarget<'_>,
    sub: &str,
    rest: &str,
) -> Result<SkillOutcome> {
    let raw_mode = ctx.has_tag("raw");
    let limit = if !sub.is_empty() && !rest.trim().is_empty() {
        parse_version_arg(rest)
            .ok_or_else(|| ctx.usage(txt.usage, "/x history /g list 10"))?
            .min(MAX_HISTORY_LIST_LIMIT)
    } else if ctx.has_tag("all") {
        MAX_HISTORY_LIST_LIMIT
    } else {
        DEFAULT_HISTORY_KEY_LIMIT
    };

    let (kind, name_owned) = (target.kind, target.name.to_string());
    let (total, mut revisions) = ctx
        .db()
        .read(move |db| {
            let entries = db.entries();
            if raw_mode {
                let total = entries.revision_count(kind, &name_owned)?;
                if total == 0 {
                    return Ok((0, Vec::new()));
                }
                let revs = entries.revisions(kind, &name_owned)?;
                Ok((total, revs))
            } else {
                entries.latest_revisions_snapshot(kind, &name_owned, limit)
            }
        })
        .await?;

    if total == 0 {
        return Err(ctx.not_found(txt.not_found, &[("key", target.raw)]));
    }
    if raw_mode {
        if target.kind == EntryKind::Cfg {
            for rev in &mut revisions {
                rev.value = REDACTED_VALUE.to_string();
            }
        }
        return ctx.reply_json(
            serde_json::to_value(&revisions)
                .map_err(|e| DomainError::internal(format!("encode revisions json: {e}")))?,
        );
    }

    let shown = revisions.len();
    let header = if total <= shown {
        ctx.render_fmt(
            txt.list_all_header,
            &[("key", &target.raw), ("total", &total)],
        )
    } else {
        ctx.render_fmt(
            txt.list_slice_header,
            &[("key", &target.raw), ("shown", &shown), ("total", &total)],
        )
    };
    let mut lines = Vec::with_capacity(shown + 3);
    lines.push(header);
    for (idx, rev) in revisions.iter().enumerate() {
        lines.push(format!(
            "• v{} · {} · {}\n  {}",
            total.saturating_sub(idx),
            format_shanghai_datetime(rev.updated_at),
            format_actor(&rev.updated_by),
            format_rev_value(target.kind, &rev.value, Some(100)),
        ));
    }
    lines.push(String::new());
    let mut footer = ctx.render(txt.list_footer, &[("key", target.raw)]);
    if total > shown {
        footer.push_str(txt.list_more_suffix);
    }
    lines.push(footer);
    ctx.reply(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_core::{Reply, Request};

    use super::super::kv::tests::run_cmd;
    use crate::{SkillOutcome, dispatch_message};

    #[tokio::test]
    async fn history_recent_versions_inspect_rollback_and_admin_gate() {
        let rt = crate::context::test_rt();
        assert!(
            matches!(run_cmd(&rt, "history", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("No revision history"))
        );
        for i in 1..=7 {
            let inv = parse(Request {
                qq: "u_named".to_string(),
                user_name: "Alice".to_string(),
                group: "g1".to_string(),
                msg: format!("set #sys prompt version {i} {}", "x".repeat(120)),
                ..Default::default()
            })
            .unwrap();
            dispatch_message(
                &rt,
                &inv,
                &rb_store::UserPref::default(),
                &inv.msg,
                Locale::En,
                1_700_000_000 + i,
            )
            .await
            .unwrap();
        }
        let inv_bob = parse(Request {
            qq: "u_named".to_string(),
            user_name: "Bob".to_string(),
            group: "g1".to_string(),
            msg: "set $secret_token super-hidden-token".to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(
            &rt,
            &inv_bob,
            &rb_store::UserPref::default(),
            &inv_bob.msg,
            Locale::En,
            1_700_000_100,
        )
        .await
        .unwrap();

        assert!(
            matches!(run_cmd(&rt, "history", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("$secret_token") && text.contains("[REDACTED]") && !text.contains("super-hidden-token") && text.contains("Bob") && text.contains("Alice"))
        );
        assert!(
            matches!(run_cmd(&rt, "history #sys", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("latest 5 of 7") && text.contains("v7") && text.contains("v3") && !text.contains("v2 ·") && text.contains("#all"))
        );
        assert!(
            matches!(run_cmd(&rt, "#all history #sys", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("v1 ·") && text.contains("v7 ·"))
        );
        assert!(
            matches!(run_cmd(&rt, "#raw history $secret_token", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Json(val)) if val[0]["value"] == "[REDACTED]" && !val.to_string().contains("super-hidden-token"))
        );
        assert!(matches!(
            run_cmd(&rt, "history of ancient Rome", Locale::En)
                .await
                .unwrap(),
            SkillOutcome::Pass
        ));
        assert!(run_cmd(&rt, "history $", Locale::En).await.is_err());
        assert!(run_cmd(&rt, "history /g badsub", Locale::En).await.is_err());

        match run_cmd(&rt, "history #sys v1", Locale::En).await.unwrap() {
            SkillOutcome::Reply(Reply::Text { text, buttons, .. }) => {
                assert!(text.contains(&format!("prompt version 1 {}", "x".repeat(120))));
                assert!(buttons[0][0].data.starts_with("hri:"));
                assert!(buttons[0][0].data.ends_with(":#sys"));
                let action = crate::decode_callback_action(&buttons[0][0].data).unwrap();
                let cmd = action
                    .into_verified_command("u1", Locale::En)
                    .unwrap()
                    .unwrap();
                assert!(cmd.starts_with("history #sys rollback-id "));
            }
            other => panic!("unexpected v1 inspect: {other:?}"),
        }
        assert!(
            matches!(run_cmd(&rt, "history #sys 7", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { buttons, .. }) if buttons.is_empty())
        );
        assert!(
            matches!(run_cmd(&rt, "history #sys rollback 2", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("Rolled back #sys to v2 (now v8)"))
        );
        assert!(
            matches!(run_cmd(&rt, "get #sys", Locale::En).await.unwrap(), SkillOutcome::Reply(Reply::Text { text, .. }) if text.starts_with("prompt version 2 "))
        );

        let mut cfg = rb_infra::config::Config::default();
        cfg.server.admin_user_ids = vec!["admin1".to_string()];
        let admin_rt = rb_infra::test_support::runtime_with_config(cfg).unwrap();
        let admin_inv = parse(Request {
            qq: "admin1".to_string(),
            group: "g1".to_string(),
            msg: "set /g gemini/gemini-2.5-flash".to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(
            &admin_rt,
            &admin_inv,
            &rb_store::UserPref::default(),
            &admin_inv.msg,
            Locale::En,
            100,
        )
        .await
        .unwrap();
        for cmd in ["set /g2 openai/gpt-5", "del /g", "history /g rollback 1"] {
            assert_eq!(
                run_cmd(&admin_rt, cmd, Locale::En)
                    .await
                    .unwrap_err()
                    .kind(),
                rb_core::ErrorKind::Forbidden
            );
        }
        let cli_inv = parse(Request {
            qq: "cli".to_string(),
            trusted_cli: true,
            msg: "del /g".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(
            dispatch_message(
                &admin_rt,
                &cli_inv,
                &rb_store::UserPref::default(),
                &cli_inv.msg,
                Locale::En,
                101
            )
            .await
            .is_ok()
        );
    }
}
