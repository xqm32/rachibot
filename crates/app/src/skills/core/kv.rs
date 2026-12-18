//! Persistent alias/prompt/config KV skills (`set`, `get`, `ls`, `history`, `del`).

use rb_core::i18n::LocaleTable;
use rb_core::media::{collapse_whitespace, split_first_word, truncate_chars};
use rb_core::time::format_shanghai_datetime;
use rb_core::{ActionButton, DomainError, Result};
use rb_store::{EntryKind, parse_logical_key};

use crate::skills::{SkillContext, SkillOutcome};

const ENGLISH_STOPWORDS: &[&str] = &[
    "a", "an", "the", "me", "my", "you", "your", "our", "it", "this", "that", "these", "those",
    "is", "are", "was", "were", "be", "to", "of", "for", "in", "on", "at", "up", "out", "off",
    "back", "down", "into", "from", "with", "about", "aside", "some", "more", "all", "rid",
    "ready", "started",
];

fn is_english_stopword(word: &str) -> bool {
    ENGLISH_STOPWORDS
        .iter()
        .any(|sw| word.eq_ignore_ascii_case(sw))
}

const DEFAULT_HISTORY_KEY_LIMIT: usize = 5;
const DEFAULT_HISTORY_GLOBAL_LIMIT: usize = 10;
const MAX_HISTORY_LIST_LIMIT: usize = 50;
const REDACTED_VALUE: &str = "[REDACTED]";

#[derive(Clone, Copy)]
struct KeyTarget<'a> {
    raw: &'a str,
    kind: EntryKind,
    name: &'a str,
}

fn parse_version_arg(raw: &str) -> Option<usize> {
    let cleaned = raw.trim().trim_start_matches(['v', 'V', '#']);
    cleaned.parse::<usize>().ok().filter(|&n| n >= 1)
}

fn parse_non_empty_key(raw: &str) -> Option<(EntryKind, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (kind, normalized_name) = parse_logical_key(trimmed);
    if kind != EntryKind::Alias && normalized_name.is_empty() {
        return None;
    }
    Some((kind, normalized_name))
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

fn format_rev_value(kind: EntryKind, value: &str, preview_chars: Option<usize>) -> String {
    if kind == EntryKind::Cfg {
        return REDACTED_VALUE.to_string();
    }
    if let Some(max) = preview_chars {
        let collapsed = collapse_whitespace(value);
        truncate_chars(&collapsed, max).to_string()
    } else {
        value.to_string()
    }
}

struct KvText {
    set_usage: &'static str,
    get_usage: &'static str,
    key_not_found: &'static str,
    history_usage: &'static str,
    history_empty: &'static str,
    history_not_found: &'static str,
    history_version_not_found: &'static str,
    history_recent_header: &'static str,
    history_recent_footer: &'static str,
    history_list_all_header: &'static str,
    history_list_slice_header: &'static str,
    history_list_footer: &'static str,
    history_list_more_suffix: &'static str,
    history_restore_btn: &'static str,
    history_rollback_done: &'static str,
    del_usage: &'static str,
    del_done: &'static str,
    ls_overview: &'static str,
    ls_empty: &'static str,
    ls_truncated_footer: &'static str,
}

static TEXT: LocaleTable<KvText> = LocaleTable {
    zh: &KvText {
        set_usage: "/x set <键名> <内容>（或回复消息发 /x set <键名>）",
        get_usage: "/x get <键名>（或回复键名）",
        key_not_found: "未找到键 {key}",
        history_usage: "/x history [键名] [版本号|list [N]|rollback <版本号>]（支持回复键名与 #all/#raw）",
        history_empty: "📭 暂无修改历史",
        history_not_found: "未找到 {key} 的修改历史",
        history_version_not_found: "未找到 {key} 的 v{ver} 版本（有效范围：v1..=v{total}）",
        history_recent_header: "📜 最近配置变更（最近 {count} 条）",
        history_recent_footer: "查看单键历史：/x history <键名>（带 #all 查看最多 50 条）",
        history_list_all_header: "📜 {key} 修改历史（共 {total} 条）",
        history_list_slice_header: "📜 {key} 修改历史（最近 {shown} / 共 {total} 条）",
        history_list_footer: "查看全文：/x history {key} <序号> · 回滚：/x history {key} rollback <序号>",
        history_list_more_suffix: " · #all 更多",
        history_restore_btn: "↩️ 恢复 v{ver}",
        history_rollback_done: "↩️ 已将 {key} 回滚至 v{from}（新版本 v{to}）",
        del_usage: "/x del <键名>（或回复键名）",
        del_done: "🗑️ 已删除 {key}",
        ls_overview: "📦 已保存配置概览\n• /别名：{aliases} 条\n• #预设标签：{prompts} 条\n• $配置项：{cfgs} 条（值已脱敏）\n• 普通键值：{kvs} 条\n\n查看明细：/x ls / · /x ls # · /x ls $ · /x ls kv · 支持前缀 /x ls /g",
        ls_empty: "📭 未找到匹配的配置项",
        ls_truncated_footer: "… 仅显示前 {shown} / 共 {total} 条，可加前缀筛选或带 #all 查看全部",
    },
    en: &KvText {
        set_usage: "/x set <key> <value> (or reply to a message with /x set <key>)",
        get_usage: "/x get <key> (or reply to a key)",
        key_not_found: "Key {key} not found",
        history_usage: "/x history [key] [ver|list [N]|rollback <ver>] (supports reply, #all, #raw)",
        history_empty: "📭 No revision history yet",
        history_not_found: "No history found for {key}",
        history_version_not_found: "Revision v{ver} not found for {key} (valid: v1..=v{total})",
        history_recent_header: "📜 Recent config changes (latest {count})",
        history_recent_footer: "Inspect one key: /x history <key> (#all for up to 50)",
        history_list_all_header: "📜 History for {key} ({total} total)",
        history_list_slice_header: "📜 History for {key} (latest {shown} of {total})",
        history_list_footer: "Inspect: /x history {key} <ver> · Rollback: /x history {key} rollback <ver>",
        history_list_more_suffix: " · #all for more",
        history_restore_btn: "↩️ Restore v{ver}",
        history_rollback_done: "↩️ Rolled back {key} to v{from} (now v{to})",
        del_usage: "/x del <key> (or reply to a key)",
        del_done: "🗑️ Deleted {key}",
        ls_overview: "📦 Stored entries overview\n• /aliases: {aliases}\n• #prompts: {prompts}\n• $configs: {cfgs} (values redacted)\n• kv items: {kvs}\n\nInspect: /x ls / · /x ls # · /x ls $ · /x ls kv · prefix /x ls /g",
        ls_empty: "📭 No matching entries found",
        ls_truncated_footer: "… Showing {shown} of {total}; filter by prefix or add #all to view all",
    },
};

/// Builds the canonical HMAC-signed payload for `hr:` history rollback callback buttons.
pub(crate) fn history_rollback_mac_payload(
    qq: &str,
    group: &str,
    raw_key: &str,
    ver: i64,
) -> String {
    format!("hr:{qq}\0{group}\0{raw_key}\0{ver}")
}

pub(crate) async fn run_set(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let (key, val_rest) = ctx.split_arg();
    if !key.is_empty() && !key.starts_with(['/', '#', '$']) && is_english_stopword(key) {
        return Ok(SkillOutcome::Pass);
    }

    let value = if val_rest.trim().is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        val_rest.trim()
    };
    if key.is_empty() || value.is_empty() {
        return Err(ctx.usage(ctx.text(&TEXT).set_usage, "/x set /g gemini/gemini-2.5-pro"));
    }

    let Some((kind, normalized_name)) = parse_non_empty_key(key) else {
        return Err(ctx.usage(ctx.text(&TEXT).set_usage, "/x set /g gemini/gemini-2.5-pro"));
    };
    ctx.require_admin_if_configured()?;

    let val_owned = value.to_string();
    let actor = ctx.sender_label().to_string();
    let now = ctx.now_unix;
    ctx.db()
        .write(move |db| {
            db.entries()
                .set(kind, &normalized_name, &val_owned, &actor, now)
        })
        .await?;
    let display = if kind == EntryKind::Cfg {
        REDACTED_VALUE
    } else {
        value
    };
    ctx.reply(format!("{key}: {display}"))
}

pub(crate) async fn run_get(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let (first, tail) = ctx.split_arg();
    if !first.is_empty()
        && !first.starts_with(['/', '#', '$'])
        && (!tail.trim().is_empty() || is_english_stopword(first))
    {
        return Ok(SkillOutcome::Pass);
    }
    let key = if first.is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        first
    };
    let Some((kind, normalized_name)) = parse_non_empty_key(key) else {
        return Err(ctx.usage(txt.get_usage, "/x get /g"));
    };
    let val = ctx
        .db()
        .read(move |db| db.entries().get(kind, &normalized_name))
        .await?
        .ok_or_else(|| ctx.not_found(txt.key_not_found, &[("key", key)]))?;
    ctx.reply(format_rev_value(kind, &val, None))
}

pub(crate) async fn run_history(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    exec_history(ctx, ctx.text(&TEXT), ctx.arg()).await
}

async fn exec_history(ctx: SkillContext<'_>, txt: &KvText, raw: &str) -> Result<SkillOutcome> {
    let (first, tail) = split_first_word(raw);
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
        return Err(ctx.usage(txt.history_usage, "/x history /g"));
    };
    let target = KeyTarget {
        raw: key,
        kind,
        name: &normalized_name,
    };
    let (sub, rest) = split_first_word(tail.trim());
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
    Err(ctx.usage(txt.history_usage, "/x history /g"))
}

async fn exec_history_recent(ctx: SkillContext<'_>, txt: &KvText) -> Result<SkillOutcome> {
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
        return ctx.reply(txt.history_empty);
    }
    if ctx.has_tag("raw") {
        let items: Vec<serde_json::Value> = recent
            .into_iter()
            .map(|r| {
                let key = r.kind.format_key(&r.name);
                let val = format_rev_value(r.kind, &r.value, None);
                serde_json::json!({
                    "id": r.id,
                    "key": key,
                    "kind": r.kind.as_str(),
                    "name": r.name,
                    "value": val,
                    "updated_by": r.updated_by,
                    "updated_at": r.updated_at,
                })
            })
            .collect();
        return ctx.reply_json(serde_json::Value::Array(items));
    }

    let count_s = recent.len().to_string();
    let mut lines = Vec::with_capacity(recent.len() + 3);
    lines.push(ctx.render(txt.history_recent_header, &[("count", &count_s)]));
    for rev in &recent {
        let key = rev.kind.format_key(&rev.name);
        let ts = format_shanghai_datetime(rev.updated_at);
        let actor = format_actor(&rev.updated_by);
        let preview = format_rev_value(rev.kind, &rev.value, Some(80));
        lines.push(format!("• {key} · {ts} · {actor}\n  {preview}"));
    }
    lines.push(String::new());
    lines.push(txt.history_recent_footer.to_string());
    ctx.reply(lines.join("\n"))
}

async fn exec_history_rollback(
    ctx: SkillContext<'_>,
    txt: &KvText,
    target: KeyTarget<'_>,
    raw_ver: &str,
) -> Result<SkillOutcome> {
    let Some(ver) = parse_version_arg(raw_ver) else {
        return Err(ctx.usage(txt.history_usage, "/x history /g rollback 1"));
    };
    ctx.require_admin_if_configured()?;

    let kind = target.kind;
    let name_owned = target.name.to_string();
    let actor = ctx.sender_label().to_string();
    let now = ctx.now_unix;
    let outcome = ctx
        .db()
        .write(move |db| {
            db.entries()
                .rollback_revision(kind, &name_owned, ver, &actor, now)
        })
        .await?;

    match outcome {
        rb_store::RollbackOutcome::EmptyHistory => {
            Err(ctx.not_found(txt.history_not_found, &[("key", target.raw)]))
        }
        rb_store::RollbackOutcome::VersionNotFound { total } => {
            let ver_s = ver.to_string();
            let total_s = total.to_string();
            Err(ctx.not_found(
                txt.history_version_not_found,
                &[("key", target.raw), ("ver", &ver_s), ("total", &total_s)],
            ))
        }
        rb_store::RollbackOutcome::Applied { value, new_ver, .. } => {
            let from_s = ver.to_string();
            let to_s = new_ver.to_string();
            let headline = ctx.render(
                txt.history_rollback_done,
                &[("key", target.raw), ("from", &from_s), ("to", &to_s)],
            );
            let preview = format_rev_value(target.kind, &value, Some(120));
            ctx.reply(format!("{headline}\n{preview}"))
        }
    }
}

async fn exec_history_version(
    ctx: SkillContext<'_>,
    txt: &KvText,
    target: KeyTarget<'_>,
    ver: usize,
) -> Result<SkillOutcome> {
    let kind = target.kind;
    let name_owned = target.name.to_string();
    let (total, rev) = ctx
        .db()
        .read(move |db| {
            let entries = db.entries();
            let total = entries.revision_count(kind, &name_owned)?;
            let rev = if total == 0 {
                None
            } else {
                entries.revision_at(kind, &name_owned, ver)?
            };
            Ok((total, rev))
        })
        .await?;

    if total == 0 {
        return Err(ctx.not_found(txt.history_not_found, &[("key", target.raw)]));
    }
    let Some(rev) = rev else {
        let ver_s = ver.to_string();
        let total_s = total.to_string();
        return Err(ctx.not_found(
            txt.history_version_not_found,
            &[("key", target.raw), ("ver", &ver_s), ("total", &total_s)],
        ));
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

    let ts_fmt = format_shanghai_datetime(rev.updated_at);
    let actor = format_actor(&rev.updated_by);
    let body = format!(
        "📜 {} · v{ver}/{total}\n⏱️ {ts_fmt} · ✍️ {actor}\n\n{display_val}",
        target.raw
    );

    if ver < total
        && let Ok(ver_i64) = i64::try_from(ver)
    {
        let mac = ctx.rt.sign_callback(&history_rollback_mac_payload(
            &ctx.inv.qq,
            &ctx.inv.group,
            target.raw,
            ver_i64,
        ));
        let cb = format!("hr:{ver}:{mac}:{}", target.raw);
        if cb.len() <= 64 {
            let ver_s = ver.to_string();
            let label = ctx.render(txt.history_restore_btn, &[("ver", &ver_s)]);
            return ctx.reply_buttons(body, vec![vec![ActionButton { label, data: cb }]]);
        }
    }
    ctx.reply(body)
}

async fn exec_history_list(
    ctx: SkillContext<'_>,
    txt: &KvText,
    target: KeyTarget<'_>,
    sub: &str,
    rest: &str,
) -> Result<SkillOutcome> {
    let raw_mode = ctx.has_tag("raw");
    let limit = if !sub.is_empty() && !rest.trim().is_empty() {
        let Some(n) = parse_version_arg(rest) else {
            return Err(ctx.usage(txt.history_usage, "/x history /g list 10"));
        };
        n.min(MAX_HISTORY_LIST_LIMIT)
    } else if ctx.has_tag("all") {
        MAX_HISTORY_LIST_LIMIT
    } else {
        DEFAULT_HISTORY_KEY_LIMIT
    };

    let kind = target.kind;
    let name_owned = target.name.to_string();
    let (total, mut revisions) = ctx
        .db()
        .read(move |db| {
            let entries = db.entries();
            let total = entries.revision_count(kind, &name_owned)?;
            if total == 0 {
                return Ok((0, Vec::new()));
            }
            let revs = if raw_mode {
                entries.revisions(kind, &name_owned)?
            } else {
                entries.latest_revisions(kind, &name_owned, limit)?
            };
            Ok((total, revs))
        })
        .await?;

    if total == 0 {
        return Err(ctx.not_found(txt.history_not_found, &[("key", target.raw)]));
    }
    if raw_mode {
        if target.kind == EntryKind::Cfg {
            for rev in &mut revisions {
                rev.value = REDACTED_VALUE.to_string();
            }
        }
        let json_val = serde_json::to_value(&revisions)
            .map_err(|e| DomainError::internal(format!("encode revisions json: {e}")))?;
        return ctx.reply_json(json_val);
    }

    let shown = revisions.len();
    let total_s = total.to_string();
    let shown_s = shown.to_string();
    let header = if total <= shown {
        ctx.render(
            txt.history_list_all_header,
            &[("key", target.raw), ("total", &total_s)],
        )
    } else {
        ctx.render(
            txt.history_list_slice_header,
            &[
                ("key", target.raw),
                ("shown", &shown_s),
                ("total", &total_s),
            ],
        )
    };

    let mut lines = Vec::with_capacity(shown + 3);
    lines.push(header);
    for (idx, rev) in revisions.iter().enumerate() {
        let ver = total.saturating_sub(idx);
        let ts = format_shanghai_datetime(rev.updated_at);
        let actor = format_actor(&rev.updated_by);
        let preview = format_rev_value(target.kind, &rev.value, Some(100));
        lines.push(format!("• v{ver} · {ts} · {actor}\n  {preview}"));
    }
    lines.push(String::new());
    let mut footer = ctx.render(txt.history_list_footer, &[("key", target.raw)]);
    if total > shown {
        footer.push_str(txt.history_list_more_suffix);
    }
    lines.push(footer);
    ctx.reply(lines.join("\n"))
}

pub(crate) async fn run_del(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TEXT);
    let (first, tail) = ctx.split_arg();
    if !first.is_empty()
        && !first.starts_with(['/', '#', '$'])
        && (!tail.trim().is_empty() || is_english_stopword(first))
    {
        return Ok(SkillOutcome::Pass);
    }
    let key = if first.is_empty() {
        ctx.inv.ref_text.trim()
    } else {
        first
    };
    let Some((kind, normalized_name)) = parse_non_empty_key(key) else {
        return Err(ctx.usage(txt.del_usage, "/x del /test"));
    };
    ctx.require_admin_if_configured()?;

    let deleted = ctx
        .db()
        .write(move |db| db.entries().delete(kind, &normalized_name))
        .await?;
    if deleted {
        ctx.reply(ctx.render(txt.del_done, &[("key", key)]))
    } else {
        Err(ctx.not_found(txt.key_not_found, &[("key", key)]))
    }
}

pub(crate) async fn run_ls(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    const LIST_LIMIT: usize = 50;
    let txt = ctx.text(&TEXT);
    let trimmed = ctx.arg().trim();

    if trimmed.is_empty() {
        let counts = ctx.db().read(|db| db.entries().count_by_kind()).await?;
        if ctx.has_tag("raw") {
            return ctx.reply_json(serde_json::json!({
                "alias": counts.alias,
                "prompt": counts.prompt,
                "cfg": counts.cfg,
                "kv": counts.kv,
            }));
        }
        let (a_s, p_s, c_s, k_s) = (
            counts.alias.to_string(),
            counts.prompt.to_string(),
            counts.cfg.to_string(),
            counts.kv.to_string(),
        );
        return ctx.reply(ctx.render(
            txt.ls_overview,
            &[
                ("aliases", &a_s),
                ("prompts", &p_s),
                ("cfgs", &c_s),
                ("kvs", &k_s),
            ],
        ));
    }

    let (kind, prefix) = if let Some(rest) = trimmed.strip_prefix('/') {
        (EntryKind::Alias, rest.trim_start_matches('/'))
    } else if let Some(rest) = trimmed.strip_prefix('#') {
        (EntryKind::Prompt, rest)
    } else if let Some(rest) = trimmed.strip_prefix('$') {
        (EntryKind::Cfg, rest)
    } else if trimmed.eq_ignore_ascii_case("kv") {
        (EntryKind::Kv, "")
    } else {
        let (head, tail) = split_first_word(trimmed);
        if head.eq_ignore_ascii_case("kv") {
            (EntryKind::Kv, tail.trim())
        } else {
            (EntryKind::Kv, trimmed)
        }
    };

    let show_all = ctx.has_tag("all");
    let fetch_limit = if show_all { usize::MAX } else { LIST_LIMIT };
    let prefix_owned = prefix.to_string();
    let (total, rows) = ctx
        .db()
        .read(move |db| {
            let entries = db.entries();
            let total = entries.count_prefix(kind, &prefix_owned)?;
            let rows = entries.list(kind, &prefix_owned, fetch_limit)?;
            Ok((total, rows))
        })
        .await?;

    if ctx.has_tag("raw") {
        let payload = if kind == EntryKind::Cfg {
            let names: Vec<String> = rows.into_iter().map(|r| r.name).collect();
            serde_json::json!({ "kind": "cfg", "redacted": true, "keys": names })
        } else {
            serde_json::json!(
                rows.into_iter()
                    .map(|r| serde_json::json!({ "name": r.name, "value": r.value }))
                    .collect::<Vec<_>>()
            )
        };
        return ctx.reply_json(payload);
    }

    if rows.is_empty() {
        return ctx.reply(txt.ls_empty);
    }

    let shown = rows.len();
    let mut lines: Vec<String> = rows
        .into_iter()
        .map(|row| match kind {
            EntryKind::Alias => format!("/{} → {}", row.name, row.value),
            EntryKind::Prompt => {
                let collapsed = collapse_whitespace(&row.value);
                let preview = truncate_chars(&collapsed, 60);
                format!("#{} — {preview}", row.name)
            }
            EntryKind::Cfg => format!("${} = {REDACTED_VALUE}", row.name),
            EntryKind::Kv => {
                let collapsed = collapse_whitespace(&row.value);
                let preview = truncate_chars(&collapsed, 80);
                format!("{}: {preview}", row.name)
            }
        })
        .collect();
    if !show_all && total > shown {
        let shown_s = shown.to_string();
        let total_s = total.to_string();
        lines.push(String::new());
        lines.push(ctx.render(
            txt.ls_truncated_footer,
            &[("shown", &shown_s), ("total", &total_s)],
        ));
    }
    ctx.reply(lines.join("\n"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_core::{Reply, Request};

    use super::*;
    use crate::infra::Runtime;
    use crate::skills::dispatch_message;
    use crate::testing::test_runtime;

    async fn run_cmd(rt: &Runtime, msg: &str, loc: Locale) -> Result<SkillOutcome> {
        let inv = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: msg.to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(rt, &inv, &inv.msg, loc, 1_700_000_000).await
    }

    #[tokio::test]
    async fn set_get_history_del_and_stopword_work() {
        let rt = test_runtime();

        let set_out = run_cmd(&rt, "set /fast gemini/gemini-2.5-flash", Locale::Zh)
            .await
            .unwrap();
        assert_eq!(
            set_out,
            SkillOutcome::Reply(Reply::text("/fast: gemini/gemini-2.5-flash"))
        );

        let get_out = run_cmd(&rt, "get /fast", Locale::En).await.unwrap();
        assert_eq!(
            get_out,
            SkillOutcome::Reply(Reply::text("gemini/gemini-2.5-flash"))
        );

        let hist_out = run_cmd(&rt, "history /fast", Locale::En).await.unwrap();
        assert!(matches!(
            hist_out,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("gemini/gemini-2.5-flash") && text.contains("u1")
        ));

        let del_out = run_cmd(&rt, "del /fast", Locale::En).await.unwrap();
        assert_eq!(
            del_out,
            SkillOutcome::Reply(Reply::text("🗑️ Deleted /fast"))
        );
        let missing_err = run_cmd(&rt, "get /fast", Locale::En).await.unwrap_err();
        assert!(missing_err.user_message().contains("not found"));

        assert_eq!(
            run_cmd(&rt, "set up a deployment checklist", Locale::En)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );
        assert_eq!(
            run_cmd(&rt, "get me a quick summary", Locale::En)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );
        assert_eq!(
            run_cmd(&rt, "del that old draft", Locale::En)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );
        assert_eq!(
            run_cmd(&rt, "history of ancient Rome", Locale::En)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );

        run_cmd(&rt, "set /g gemini/gemini-2.5-flash", Locale::En)
            .await
            .unwrap();
        run_cmd(&rt, "set #concise Answer in 3 bullets", Locale::En)
            .await
            .unwrap();
        run_cmd(&rt, "set $api_secret super-secret-value", Locale::En)
            .await
            .unwrap();

        let ls_all = run_cmd(&rt, "ls", Locale::Zh).await.unwrap();
        assert!(matches!(
            ls_all,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("/别名：1") && text.contains("#预设标签：1") && text.contains("$配置项：1")
        ));

        let ls_alias = run_cmd(&rt, "ls /", Locale::En).await.unwrap();
        assert!(matches!(
            ls_alias,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("/g → gemini/gemini-2.5-flash")
        ));

        let ls_cfg = run_cmd(&rt, "ls $", Locale::En).await.unwrap();
        assert!(matches!(
            ls_cfg,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("$api_secret = [REDACTED]") && !text.contains("super-secret-value")
        ));

        let ls_cfg_raw = run_cmd(&rt, "#raw ls $", Locale::En).await.unwrap();
        assert!(matches!(
            ls_cfg_raw,
            SkillOutcome::Reply(Reply::Json(val))
                if val["redacted"] == true && val["keys"][0] == "api_secret"
        ));
    }

    async fn run_named_cmd(
        rt: &Runtime,
        user_name: &str,
        msg: &str,
        loc: Locale,
        ts: i64,
    ) -> Result<SkillOutcome> {
        let inv = parse(Request {
            qq: "u_named".to_string(),
            user_name: user_name.to_string(),
            group: "g1".to_string(),
            msg: msg.to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(rt, &inv, &inv.msg, loc, ts).await
    }

    #[tokio::test]
    async fn history_recent_versions_inspect_rollback_and_redaction_work() {
        let rt = test_runtime();

        assert!(matches!(
            run_cmd(&rt, "history", Locale::En).await.unwrap(),
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("No revision history")
        ));

        for i in 1..=7 {
            let long_val = format!("prompt version {i} {}", "x".repeat(120));
            run_named_cmd(
                &rt,
                "Alice",
                &format!("set #sys {long_val}"),
                Locale::En,
                1_700_000_000 + i,
            )
            .await
            .unwrap();
        }
        run_named_cmd(
            &rt,
            "Bob",
            "set $secret_token super-hidden-token",
            Locale::En,
            1_700_000_100,
        )
        .await
        .unwrap();

        // Global audit log redacts $cfg and attributes Alice/Bob via sender_label.
        let recent = run_cmd(&rt, "history", Locale::En).await.unwrap();
        match recent {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("$secret_token"));
                assert!(text.contains("[REDACTED]"));
                assert!(!text.contains("super-hidden-token"));
                assert!(text.contains("Bob"));
                assert!(text.contains("Alice"));
            }
            other => panic!("unexpected recent history: {other:?}"),
        }

        // Default key list shows latest 5 of 7 with version labels and #all hint.
        let list_default = run_cmd(&rt, "history #sys", Locale::En).await.unwrap();
        match list_default {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("latest 5 of 7"));
                assert!(text.contains("v7"));
                assert!(text.contains("v3"));
                assert!(!text.contains("v2 ·"));
                assert!(text.contains("#all"));
            }
            other => panic!("unexpected list default: {other:?}"),
        }

        // #all shows all 7 revisions; #raw redacts $cfg.
        let list_all = run_cmd(&rt, "#all history #sys", Locale::En).await.unwrap();
        assert!(matches!(
            list_all,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("v1 ·") && text.contains("v7 ·")
        ));
        let cfg_raw = run_cmd(&rt, "#raw history $secret_token", Locale::En)
            .await
            .unwrap();
        assert!(matches!(
            cfg_raw,
            SkillOutcome::Reply(Reply::Json(val))
                if val[0]["value"] == "[REDACTED]" && !val.to_string().contains("super-hidden-token")
        ));

        // Single-version inspect shows full untruncated content and signed restore button for old version.
        let v1 = run_cmd(&rt, "history #sys v1", Locale::En).await.unwrap();
        match v1 {
            SkillOutcome::Reply(Reply::Text { text, buttons }) => {
                assert!(text.contains(&format!("prompt version 1 {}", "x".repeat(120))));
                assert_eq!(buttons.len(), 1);
                let cb_data = &buttons[0][0].data;
                assert!(cb_data.starts_with("hr:1:"));
                assert!(cb_data.ends_with(":#sys"));
                let action = crate::skills::decode_callback_action(cb_data).unwrap();
                assert_eq!(
                    action
                        .clone()
                        .into_verified_command(&rt, "u1", "g1", Locale::En)
                        .unwrap(),
                    Some("history #sys rollback 1".to_string())
                );
                // Tampered user or group fails HMAC verification.
                assert_eq!(
                    action
                        .clone()
                        .into_verified_command(&rt, "other_user", "g1", Locale::En)
                        .unwrap_err()
                        .kind(),
                    rb_core::ErrorKind::Forbidden
                );
                assert_eq!(
                    action
                        .into_verified_command(&rt, "u1", "g2", Locale::En)
                        .unwrap_err()
                        .kind(),
                    rb_core::ErrorKind::Forbidden
                );
            }
            other => panic!("unexpected v1 inspect: {other:?}"),
        }
        // Latest version has no restore button.
        let v7 = run_cmd(&rt, "history #sys 7", Locale::En).await.unwrap();
        assert!(matches!(
            v7,
            SkillOutcome::Reply(Reply::Text { buttons, .. }) if buttons.is_empty()
        ));

        // Rollback restores v2 as v8 without deleting history.
        let rb = run_cmd(&rt, "history #sys rollback 2", Locale::En)
            .await
            .unwrap();
        assert!(matches!(
            rb,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("Rolled back #sys to v2 (now v8)")
        ));
        let cur = run_cmd(&rt, "get #sys", Locale::En).await.unwrap();
        assert!(matches!(
            cur,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.starts_with("prompt version 2 ")
        ));
    }

    #[tokio::test]
    async fn admin_user_ids_gates_set_del_and_rollback() {
        let mut cfg = crate::config::Config::default();
        cfg.server.admin_user_ids = vec!["admin1".to_string()];
        let rt = crate::infra::Runtime::with_http(
            cfg,
            rb_store::Db::open_in_memory().unwrap(),
            crate::testing::shared_http(),
        );

        let admin_inv = parse(Request {
            qq: "admin1".to_string(),
            group: "g1".to_string(),
            msg: "set /g gemini/gemini-2.5-flash".to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(&rt, &admin_inv, &admin_inv.msg, Locale::En, 100)
            .await
            .unwrap();

        // Non-admin can still read and still passes stopword prose, but cannot mutate or rollback.
        assert_eq!(
            run_cmd(&rt, "get /g", Locale::En).await.unwrap(),
            SkillOutcome::Reply(Reply::text("gemini/gemini-2.5-flash"))
        );
        assert_eq!(
            run_cmd(&rt, "set up a deployment checklist", Locale::En)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );
        for cmd in ["set /g2 openai/gpt-5", "del /g", "history /g rollback 1"] {
            let err = run_cmd(&rt, cmd, Locale::En).await.unwrap_err();
            assert_eq!(
                err.kind(),
                rb_core::ErrorKind::Forbidden,
                "expected Forbidden for non-admin `{cmd}`"
            );
        }

        // Trusted CLI bypasses user ID check safely.
        let cli_inv = parse(Request {
            qq: "cli".to_string(),
            trusted_cli: true,
            msg: "del /g".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(
            dispatch_message(&rt, &cli_inv, &cli_inv.msg, Locale::En, 101)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn ls_counts_past_200_and_truncation_footer_work() {
        let rt = test_runtime();
        for i in 0..205 {
            run_cmd(
                &rt,
                &format!("set /a{i:03} gemini/gemini-2.5-flash"),
                Locale::En,
            )
            .await
            .unwrap();
        }
        let overview = run_cmd(&rt, "ls", Locale::En).await.unwrap();
        assert!(matches!(
            overview,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("/aliases: 205")
        ));

        let truncated = run_cmd(&rt, "ls /", Locale::En).await.unwrap();
        assert!(matches!(
            truncated,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("Showing 50 of 205") && text.contains("#all")
        ));

        let all = run_cmd(&rt, "#all ls /", Locale::En).await.unwrap();
        assert!(matches!(
            all,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("/a204") && !text.contains("Showing 50")
        ));
    }

    #[tokio::test]
    async fn set_and_get_cfg_redact_values() {
        let rt = test_runtime();
        let set_out = run_cmd(&rt, "set $api_secret top-secret-key", Locale::En)
            .await
            .unwrap();
        assert!(matches!(
            set_out,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text == "$api_secret: [REDACTED]" && !text.contains("top-secret-key")
        ));
        let get_out = run_cmd(&rt, "get $api_secret", Locale::En).await.unwrap();
        assert!(matches!(
            get_out,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text == "[REDACTED]"
        ));
    }

    #[tokio::test]
    async fn bare_prompt_or_cfg_keys_rejected_and_root_alias_allowed() {
        let rt = test_runtime();
        for cmd in [
            "set # foo",
            "set $ bar",
            "get #",
            "get $",
            "del #",
            "history $",
        ] {
            assert!(
                run_cmd(&rt, cmd, Locale::En).await.is_err(),
                "expected usage error for {cmd}"
            );
        }
        // Root alias `/` must still be accepted.
        let set_root = run_cmd(&rt, "set / gemini/gemini-2.5-flash", Locale::En)
            .await
            .unwrap();
        assert!(matches!(
            set_root,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.starts_with("/: ")
        ));
        run_cmd(&rt, "set $api_secret top-secret", Locale::En)
            .await
            .unwrap();
        let ls_double_dollar = run_cmd(&rt, "ls $$", Locale::En).await.unwrap();
        assert!(matches!(
            ls_double_dollar,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("No matching")
        ));

        for pass_cmd in [
            "get weather in Tokyo",
            "del old cache files",
            "history rust memory safety",
        ] {
            assert_eq!(
                run_cmd(&rt, pass_cmd, Locale::En).await.unwrap(),
                SkillOutcome::Pass,
                "expected Pass for {pass_cmd}"
            );
        }
        assert!(run_cmd(&rt, "history /g badsub", Locale::En).await.is_err());
        run_cmd(&rt, "set /g gemini/gemini-2.5-flash", Locale::En)
            .await
            .unwrap();
        assert_eq!(
            run_cmd(&rt, "get /g", Locale::En).await.unwrap(),
            SkillOutcome::Reply(Reply::text("gemini/gemini-2.5-flash"))
        );
    }
}
