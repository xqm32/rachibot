//! `PioVision` Genius Invokation TCG recognition asset refresh and status skill (`piovision` / `pv`).

use std::borrow::Cow;
use std::fmt::Write as _;
use std::time::Duration;

use rb_core::i18n::{self, Locale};
use rb_core::{DomainError, Result, json_struct, locale_text};
use rb_store::EntryKind;
use url::Url;

use crate::net::APP_UA;
use crate::{SkillContext, SkillOutcome};

const DEFAULT_PIOVISION_URL: &str = "https://piovision.piovium.org";
const REFRESH_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_DISPLAY_ITEMS: usize = 12;

locale_text!(TEXT (PiovisionText) => {
    invalid_url: {
        zh: "配置项 $piovision_url 必须是有效的 http:// 或 https:// 地址",
        en: "Config $piovision_url must be a valid http:// or https:// URL",
    },
    title_force: {
        zh: "🔄 PioVision 资源强制重建完成",
        en: "🔄 PioVision Assets Rebuilt (Force)",
    },
    title_init: {
        zh: "🆕 PioVision 资源首次构建完成",
        en: "🆕 PioVision Assets Initialized",
    },
    title_noop: {
        zh: "✅ PioVision 资源已是最新",
        en: "✅ PioVision Assets Up to Date",
    },
    title_updated: {
        zh: "✨ PioVision 资源已更新",
        en: "✨ PioVision Assets Updated",
    },
    info_ready: {
        zh: "📦 PioVision 资源状态（已就绪）",
        en: "📦 PioVision Asset Status (Ready)",
    },
    info_warming: {
        zh: "⏳ PioVision 资源状态（预热中 / 未缓存）",
        en: "⏳ PioVision Asset Status (Warming / Uncached)",
    },
    cards_line: {
        zh: "🃏 卡牌：{total} 张（角色 {chars} · 行动 {actions}）",
        en: "🃏 Cards: {total} ({chars} characters · {actions} actions)",
    },
    version_line: { zh: "🏷️ 模板版本：{ver}", en: "🏷️ Templates: {ver}" },
    version_none: { zh: "无", en: "none" },
    transfer_line: {
        zh: "⬇️ 抓取提取：{dl} 张 · 复用缓存：{reused} 张",
        en: "⬇️ Downloaded: {dl} · Reused cached: {reused}",
    },
    diff_summary: {
        zh: "📦 变更明细：新增 +{added} · 更新 ~{updated}（卡面 {face} / 信息 {meta}）· 移除 -{removed}",
        en: "📦 Changes: +{added} added · ~{updated} updated ({face} face / {meta} meta) · -{removed} removed",
    },
    added_hdr: { zh: "➕ 新增（{count}）", en: "➕ Added ({count})" },
    updated_hdr: { zh: "✏️ 更新（{count}）", en: "✏️ Updated ({count})" },
    removed_hdr: { zh: "➖ 移除（{count}）", en: "➖ Removed ({count})" },
    more_items: { zh: "… 及另外 {n} 张", en: "… and {n} more" },
    tag_face_meta: { zh: "卡面+信息", en: "face+meta" },
    tag_face: { zh: "卡面", en: "face" },
    tag_meta: { zh: "信息", en: "meta" },
    timing_line: {
        zh: "⏱️ 耗时：{total}（{parts}）",
        en: "⏱️ Timing: {total} ({parts})",
    },
    timing_meta: { zh: "元数据", en: "metadata" },
    timing_dl: { zh: "下载", en: "download" },
    timing_build: { zh: "构建", en: "build" },
    endpoint_line: { zh: "🔗 数据源：{endpoint}", en: "🔗 Upstream: {endpoint}" },
    info_cache_line: {
        zh: "💾 缓存状态：元数据 {meta} · 模板库 {tpl} · 已缓存 {imgs} 张",
        en: "💾 Cache: metadata {meta} · templates {tpl} · images {imgs}",
    },
    yes: { zh: "是", en: "yes" },
    no: { zh: "否", en: "no" },
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Refresh { force: bool },
    Info,
}

fn is_force_token(tok: &str) -> bool {
    tok.eq_ignore_ascii_case("force") || tok == "-f" || tok.eq_ignore_ascii_case("--force")
}

fn parse_mode(arg: &str, force_tag: bool) -> Option<Mode> {
    let mut parts = arg.split_whitespace();
    let Some(first) = parts.next() else {
        return Some(Mode::Refresh { force: force_tag });
    };
    let second = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if (first.eq_ignore_ascii_case("info") || first.eq_ignore_ascii_case("status"))
        && second.is_none()
    {
        return Some(Mode::Info);
    }
    if is_force_token(first) && second.is_none() {
        return Some(Mode::Refresh { force: true });
    }
    if first.eq_ignore_ascii_case("refresh") {
        return match second {
            None => Some(Mode::Refresh { force: force_tag }),
            Some(s) if is_force_token(s) => Some(Mode::Refresh { force: true }),
            Some(_) => None,
        };
    }
    None
}

async fn resolve_base_url(ctx: SkillContext<'_>, txt: &PiovisionText) -> Result<String> {
    let custom = match ctx.rt.db.get_entry_cached(EntryKind::Cfg, "piovision_url") {
        rb_store::CacheLookup::Hit(hit) => hit,
        rb_store::CacheLookup::Miss => {
            ctx.db()
                .read(|db| db.entries().get(EntryKind::Cfg, "piovision_url"))
                .await?
        }
    };
    let Some(raw) = custom else {
        return Ok(DEFAULT_PIOVISION_URL.to_string());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_PIOVISION_URL.to_string());
    }
    let Ok(parsed) = Url::parse(trimmed) else {
        return Err(DomainError::bad_input(txt.invalid_url));
    };
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(DomainError::bad_input(txt.invalid_url));
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

json_struct! {
    struct AssetsInfoResp {
        templates_version: Option<String>,
        templates_bytes: Option<usize>,
        endpoint: String,
        metadata_cached: bool,
        templates_cached: bool,
        images_cached: usize,
        characters: usize,
        actions: usize,
    }
}

json_struct! {
    struct RefreshCardSummaryResp {
        id: i64,
        name: String,
        english_name: String,
    }
}

json_struct! {
    struct RefreshCardUpdateResp {
        id: i64,
        name: String,
        english_name: String,
        face_changed: bool,
        metadata_changed: bool,
        previous_name: Option<String>,
        previous_english_name: Option<String>,
    }
}

json_struct! {
    #[allow(clippy::struct_field_names)]
    struct RefreshTimingResp {
        metadata_ms: f64,
        download_ms: f64,
        build_ms: f64,
        total_ms: f64,
    }
}

json_struct! {
    struct RefreshResp {
        cards: usize,
        templates_version: String,
        previous_templates_version: Option<String>,
        templates_bytes: usize,
        forced: bool,
        changed: bool,
        initial_build: bool,
        endpoint: String,
        characters: usize,
        actions: usize,
        previous_cards: usize,
        previous_characters: usize,
        previous_actions: usize,
        downloaded: usize,
        reused: usize,
        added_count: usize,
        removed_count: usize,
        updated_count: usize,
        face_updated_count: usize,
        metadata_updated_count: usize,
        added: Vec<RefreshCardSummaryResp>,
        removed: Vec<RefreshCardSummaryResp>,
        updated: Vec<RefreshCardUpdateResp>,
        timing: RefreshTimingResp,
    }
}

#[allow(clippy::cast_precision_loss)]
fn format_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn format_ms(ms: f64) -> String {
    if ms >= 1000.0 {
        format!("{:.2}s", ms / 1000.0)
    } else {
        format!("{ms:.0}ms")
    }
}

fn format_with_delta(curr: usize, prev: Option<usize>) -> String {
    let Some(p) = prev else {
        return curr.to_string();
    };
    match curr.cmp(&p) {
        std::cmp::Ordering::Greater => format!("{curr} (+{})", curr - p),
        std::cmp::Ordering::Less => format!("{curr} (-{})", p - curr),
        std::cmp::Ordering::Equal => curr.to_string(),
    }
}

fn localized_card_name<'a>(
    loc: Locale,
    name: &'a str,
    english_name: &'a str,
    id: i64,
) -> Cow<'a, str> {
    let (a, b) = match loc {
        Locale::Zh => (name.trim(), english_name.trim()),
        Locale::En => (english_name.trim(), name.trim()),
    };
    let primary = if a.is_empty() { b } else { a };
    if primary.is_empty() {
        Cow::Owned(format!("#{id}"))
    } else {
        Cow::Borrowed(primary)
    }
}

fn append_summary_list(
    lines: &mut Vec<String>,
    header_tpl: &str,
    total_count: usize,
    items: &[RefreshCardSummaryResp],
    loc: Locale,
    more_tpl: &str,
) {
    if total_count == 0 {
        return;
    }
    lines.push(i18n::render_fmt(header_tpl, &[("count", &total_count)]));
    let shown = items.len().min(MAX_DISPLAY_ITEMS);
    for item in items.iter().take(shown) {
        lines.push(format!(
            "• {}",
            localized_card_name(loc, &item.name, &item.english_name, item.id)
        ));
    }
    let remaining = total_count.saturating_sub(shown);
    if remaining > 0 {
        lines.push(i18n::render_fmt(more_tpl, &[("n", &remaining)]));
    }
}

fn append_updated_list(
    lines: &mut Vec<String>,
    total_count: usize,
    items: &[RefreshCardUpdateResp],
    loc: Locale,
    txt: &PiovisionText,
) {
    if total_count == 0 {
        return;
    }
    lines.push(i18n::render_fmt(
        txt.updated_hdr,
        &[("count", &total_count)],
    ));
    let shown = items.len().min(MAX_DISPLAY_ITEMS);
    for item in items.iter().take(shown) {
        let curr_name = localized_card_name(loc, &item.name, &item.english_name, item.id);
        let prev_name = match loc {
            Locale::Zh => item
                .previous_name
                .as_deref()
                .or(item.previous_english_name.as_deref()),
            Locale::En => item
                .previous_english_name
                .as_deref()
                .or(item.previous_name.as_deref()),
        }
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != curr_name.as_ref());
        let kind_tag = match (item.face_changed, item.metadata_changed) {
            (true, true) => txt.tag_face_meta,
            (true, false) => txt.tag_face,
            (false, _) => txt.tag_meta,
        };
        if let Some(old) = prev_name {
            lines.push(format!("• {old} → {curr_name} ({kind_tag})"));
        } else {
            lines.push(format!("• {curr_name} ({kind_tag})"));
        }
    }
    let remaining = total_count.saturating_sub(shown);
    if remaining > 0 {
        lines.push(i18n::render_fmt(txt.more_items, &[("n", &remaining)]));
    }
}

fn format_version_display(
    curr: Option<&str>,
    prev: Option<&str>,
    bytes: Option<usize>,
    txt: &PiovisionText,
) -> Option<String> {
    let curr_ver = curr.map(str::trim).filter(|s| !s.is_empty())?;
    let mut out = if let Some(prev_ver) = prev.map(str::trim).filter(|s| !s.is_empty())
        && prev_ver != curr_ver
    {
        format!("{prev_ver} → {curr_ver}")
    } else {
        curr_ver.to_string()
    };
    if let Some(sz) = bytes.filter(|&b| b > 0) {
        let _ = write!(out, " ({})", format_bytes(sz));
    }
    Some(i18n::render(txt.version_line, &[("ver", &out)]))
}

fn format_info_reply(info: &AssetsInfoResp, txt: &PiovisionText) -> String {
    let total = info.characters.saturating_add(info.actions);
    let mut lines = vec![
        if info.metadata_cached && info.templates_cached {
            txt.info_ready
        } else {
            txt.info_warming
        }
        .to_string(),
        i18n::render_fmt(
            txt.cards_line,
            &[
                ("total", &total),
                ("chars", &info.characters),
                ("actions", &info.actions),
            ],
        ),
        format_version_display(
            info.templates_version.as_deref(),
            None,
            info.templates_bytes,
            txt,
        )
        .unwrap_or_else(|| i18n::render(txt.version_line, &[("ver", txt.version_none)])),
        i18n::render_fmt(
            txt.info_cache_line,
            &[
                (
                    "meta",
                    &(if info.metadata_cached {
                        txt.yes
                    } else {
                        txt.no
                    }),
                ),
                (
                    "tpl",
                    &(if info.templates_cached {
                        txt.yes
                    } else {
                        txt.no
                    }),
                ),
                ("imgs", &info.images_cached),
            ],
        ),
    ];
    if !info.endpoint.trim().is_empty() {
        lines.push(i18n::render(
            txt.endpoint_line,
            &[("endpoint", info.endpoint.trim())],
        ));
    }
    lines.join("\n")
}

fn format_refresh_reply(resp: &RefreshResp, loc: Locale, txt: &PiovisionText) -> String {
    let title = if resp.forced {
        txt.title_force
    } else if resp.initial_build {
        txt.title_init
    } else if resp.changed {
        txt.title_updated
    } else {
        txt.title_noop
    };
    let prev = |v| (!resp.initial_build).then_some(v);
    let mut lines = vec![
        title.to_string(),
        i18n::render_fmt(
            txt.cards_line,
            &[
                (
                    "total",
                    &format_with_delta(resp.cards, prev(resp.previous_cards)),
                ),
                (
                    "chars",
                    &format_with_delta(resp.characters, prev(resp.previous_characters)),
                ),
                (
                    "actions",
                    &format_with_delta(resp.actions, prev(resp.previous_actions)),
                ),
            ],
        ),
    ];
    if let Some(ver_line) = format_version_display(
        Some(resp.templates_version.as_str()),
        resp.previous_templates_version.as_deref(),
        Some(resp.templates_bytes),
        txt,
    ) {
        lines.push(ver_line);
    }
    lines.push(i18n::render_fmt(
        txt.transfer_line,
        &[("dl", &resp.downloaded), ("reused", &resp.reused)],
    ));
    if !resp.initial_build
        && (resp.added_count > 0 || resp.updated_count > 0 || resp.removed_count > 0)
    {
        lines.push(i18n::render_fmt(
            txt.diff_summary,
            &[
                ("added", &resp.added_count),
                ("updated", &resp.updated_count),
                ("face", &resp.face_updated_count),
                ("meta", &resp.metadata_updated_count),
                ("removed", &resp.removed_count),
            ],
        ));
        append_summary_list(
            &mut lines,
            txt.added_hdr,
            resp.added_count,
            &resp.added,
            loc,
            txt.more_items,
        );
        append_updated_list(&mut lines, resp.updated_count, &resp.updated, loc, txt);
        append_summary_list(
            &mut lines,
            txt.removed_hdr,
            resp.removed_count,
            &resp.removed,
            loc,
            txt.more_items,
        );
    }
    let t = &resp.timing;
    let parts = format!(
        "{} {} / {} {} / {} {}",
        txt.timing_meta,
        format_ms(t.metadata_ms),
        txt.timing_dl,
        format_ms(t.download_ms),
        txt.timing_build,
        format_ms(t.build_ms),
    );
    lines.push(i18n::render(
        txt.timing_line,
        &[("total", &format_ms(t.total_ms)), ("parts", &parts)],
    ));
    if !resp.endpoint.trim().is_empty() {
        lines.push(i18n::render(
            txt.endpoint_line,
            &[("endpoint", resp.endpoint.trim())],
        ));
    }
    lines.join("\n")
}

/// Refreshes or inspects `PioVision` GI-TCG card recognition assets.
pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let Some(mode) = parse_mode(ctx.arg(), ctx.has_tag("force")) else {
        return Ok(SkillOutcome::Pass);
    };
    if matches!(mode, Mode::Refresh { force: true }) {
        ctx.require_admin_if_configured()?;
    }
    let txt = ctx.text(&TEXT);
    let base = resolve_base_url(ctx, txt).await?;
    let hdrs = [("User-Agent", APP_UA)];
    let raw_mode = ctx.has_tag("raw");

    match mode {
        Mode::Info => {
            let url = format!("{base}/v1/assets");
            if raw_mode {
                let val: serde_json::Value = ctx.get_json_with(&url, &hdrs).await?;
                return ctx.reply_json(val);
            }
            let info: AssetsInfoResp = ctx.get_json_with(&url, &hdrs).await?;
            ctx.reply(format_info_reply(&info, txt))
        }
        Mode::Refresh { force } => {
            let url = if force {
                format!("{base}/v1/assets/refresh?force=1")
            } else {
                format!("{base}/v1/assets/refresh")
            };
            if raw_mode {
                let val: serde_json::Value = ctx
                    .post_public_json_timeout::<(), _>(&url, &hdrs, None, REFRESH_TIMEOUT)
                    .await?;
                return ctx.reply_json(val);
            }
            let resp: RefreshResp = ctx
                .post_public_json_timeout::<(), _>(&url, &hdrs, None, REFRESH_TIMEOUT)
                .await?;
            ctx.reply(format_refresh_reply(&resp, ctx.locale, txt))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::{ErrorKind, Request};

    use super::*;
    use crate::dispatch_message;

    #[test]
    fn parse_mode_and_formatters_work() {
        assert_eq!(parse_mode("", false), Some(Mode::Refresh { force: false }));
        assert_eq!(parse_mode("", true), Some(Mode::Refresh { force: true }));
        assert_eq!(
            parse_mode("force", false),
            Some(Mode::Refresh { force: true })
        );
        assert_eq!(
            parse_mode("refresh -f", false),
            Some(Mode::Refresh { force: true })
        );
        assert_eq!(parse_mode("info", false), Some(Mode::Info));
        assert_eq!(parse_mode("status", false), Some(Mode::Info));
        assert_eq!(parse_mode("是什么", false), None);

        let resp: RefreshResp = serde_json::from_str(
            r#"{
                "forced": false, "changed": true, "initial_build": false,
                "cards": 644, "previous_cards": 642, "characters": 150, "previous_characters": 149,
                "actions": 494, "previous_actions": 493,
                "previous_templates_version": "aaaa", "templates_version": "bbbb",
                "templates_bytes": 1363149, "downloaded": 3, "reused": 641,
                "added_count": 1, "updated_count": 1, "removed_count": 0,
                "face_updated_count": 1, "metadata_updated_count": 0,
                "added": [{"id": 1101, "name": "甘雨", "english_name": "Ganyu"}],
                "updated": [{"id": 1201, "name": "芭芭拉", "english_name": "Barbara", "face_changed": true, "previous_name": "旧名"}],
                "timing": {"metadata_ms": 120.0, "download_ms": 1450.0, "build_ms": 230.0, "total_ms": 1800.0},
                "endpoint": "https://static-data.piovium.org/api/v5"
            }"#,
        )
        .unwrap();
        let zh = format_refresh_reply(&resp, Locale::Zh, TEXT.get(Locale::Zh));
        assert!(zh.contains("644 (+2)"));
        assert!(zh.contains("甘雨"));
        assert!(zh.contains("旧名 → 芭芭拉"));
        let en = format_refresh_reply(&resp, Locale::En, TEXT.get(Locale::En));
        assert!(en.contains("Ganyu"));
        assert!(en.contains("1.30 MB"));

        let info = AssetsInfoResp {
            templates_version: Some("v1".to_string()),
            templates_bytes: Some(2048),
            endpoint: "https://example.org".to_string(),
            metadata_cached: true,
            templates_cached: true,
            images_cached: 12,
            characters: 10,
            actions: 20,
        };
        assert!(format_info_reply(&info, TEXT.get(Locale::En)).contains("Ready"));
    }

    #[tokio::test]
    async fn force_refresh_requires_admin_when_configured_and_blocks_loopback() {
        let mut cfg = rb_infra::config::Config::default();
        cfg.server.admin_user_ids = vec!["admin1".to_string()];
        let rt = rb_infra::test_support::runtime_with_config(cfg).unwrap();
        let pref = rb_store::UserPref::default();

        let inv_force = parse(Request {
            qq: "u1".to_string(),
            msg: "pv force".to_string(),
            ..Default::default()
        })
        .unwrap();
        let err = dispatch_message(&rt, &inv_force, &pref, &inv_force.msg, Locale::En, 1000)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Forbidden);

        rt.db
            .sync_db()
            .entries()
            .set(
                EntryKind::Cfg,
                "piovision_url",
                "http://127.0.0.1:9",
                "admin1",
                1,
            )
            .unwrap();
        for msg in ["pv", "pv info"] {
            let inv = parse(Request {
                qq: "u1".to_string(),
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let err = dispatch_message(&rt, &inv, &pref, &inv.msg, Locale::En, 1000)
                .await
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "msg={msg}");
        }
    }
}
