//! `PioVision` Genius Invokation TCG recognition asset refresh and status skill (`piovision` / `pv`).

use std::borrow::Cow;
use std::fmt::Write as _;
use std::time::Duration;

use rb_core::i18n::{self, Locale, LocaleTable};
use rb_core::{DomainError, Result};
use rb_store::EntryKind;
use serde::Deserialize;
use url::Url;

use crate::skills::net::APP_UA;
use crate::skills::{SkillContext, SkillOutcome};

const DEFAULT_PIOVISION_URL: &str = "https://piovision.piovium.org";
const REFRESH_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_DISPLAY_ITEMS: usize = 12;

struct PiovisionText {
    invalid_url: &'static str,
    title_force: &'static str,
    title_init: &'static str,
    title_noop: &'static str,
    title_updated: &'static str,
    info_ready: &'static str,
    info_warming: &'static str,
    cards_line: &'static str,
    version_line: &'static str,
    version_none: &'static str,
    transfer_line: &'static str,
    diff_summary: &'static str,
    added_hdr: &'static str,
    updated_hdr: &'static str,
    removed_hdr: &'static str,
    more_items: &'static str,
    tag_face_meta: &'static str,
    tag_face: &'static str,
    tag_meta: &'static str,
    timing_line: &'static str,
    timing_meta: &'static str,
    timing_dl: &'static str,
    timing_build: &'static str,
    endpoint_line: &'static str,
    info_cache_line: &'static str,
    yes: &'static str,
    no: &'static str,
}

static TEXT: LocaleTable<PiovisionText> = LocaleTable {
    zh: &PiovisionText {
        invalid_url: "配置项 $piovision_url 必须是有效的 http:// 或 https:// 地址",
        title_force: "🔄 PioVision 资源强制重建完成",
        title_init: "🆕 PioVision 资源首次构建完成",
        title_noop: "✅ PioVision 资源已是最新",
        title_updated: "✨ PioVision 资源已更新",
        info_ready: "📦 PioVision 资源状态（已就绪）",
        info_warming: "⏳ PioVision 资源状态（预热中 / 未缓存）",
        cards_line: "🃏 卡牌：{total} 张（角色 {chars} · 行动 {actions}）",
        version_line: "🏷️ 模板版本：{ver}",
        version_none: "无",
        transfer_line: "⬇️ 抓取提取：{dl} 张 · 复用缓存：{reused} 张",
        diff_summary: "📦 变更明细：新增 +{added} · 更新 ~{updated}（卡面 {face} / 信息 {meta}）· 移除 -{removed}",
        added_hdr: "➕ 新增（{count}）",
        updated_hdr: "✏️ 更新（{count}）",
        removed_hdr: "➖ 移除（{count}）",
        more_items: "… 及另外 {n} 张",
        tag_face_meta: "卡面+信息",
        tag_face: "卡面",
        tag_meta: "信息",
        timing_line: "⏱️ 耗时：{total}（{parts}）",
        timing_meta: "元数据",
        timing_dl: "下载",
        timing_build: "构建",
        endpoint_line: "🔗 数据源：{endpoint}",
        info_cache_line: "💾 缓存状态：元数据 {meta} · 模板库 {tpl} · 已缓存 {imgs} 张",
        yes: "是",
        no: "否",
    },
    en: &PiovisionText {
        invalid_url: "Config $piovision_url must be a valid http:// or https:// URL",
        title_force: "🔄 PioVision Assets Rebuilt (Force)",
        title_init: "🆕 PioVision Assets Initialized",
        title_noop: "✅ PioVision Assets Up to Date",
        title_updated: "✨ PioVision Assets Updated",
        info_ready: "📦 PioVision Asset Status (Ready)",
        info_warming: "⏳ PioVision Asset Status (Warming / Uncached)",
        cards_line: "🃏 Cards: {total} ({chars} characters · {actions} actions)",
        version_line: "🏷️ Templates: {ver}",
        version_none: "none",
        transfer_line: "⬇️ Downloaded: {dl} · Reused cached: {reused}",
        diff_summary: "📦 Changes: +{added} added · ~{updated} updated ({face} face / {meta} meta) · -{removed} removed",
        added_hdr: "➕ Added ({count})",
        updated_hdr: "✏️ Updated ({count})",
        removed_hdr: "➖ Removed ({count})",
        more_items: "… and {n} more",
        tag_face_meta: "face+meta",
        tag_face: "face",
        tag_meta: "meta",
        timing_line: "⏱️ Timing: {total} ({parts})",
        timing_meta: "metadata",
        timing_dl: "download",
        timing_build: "build",
        endpoint_line: "🔗 Upstream: {endpoint}",
        info_cache_line: "💾 Cache: metadata {meta} · templates {tpl} · images {imgs}",
        yes: "yes",
        no: "no",
    },
};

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
    let custom = ctx
        .db()
        .read(|db| db.entries().get(EntryKind::Cfg, "piovision_url"))
        .await?;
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

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AssetsInfoResp {
    templates_version: Option<String>,
    templates_bytes: Option<usize>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    endpoint: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    metadata_cached: bool,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    templates_cached: bool,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    images_cached: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    characters: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    actions: usize,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RefreshCardSummaryResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    id: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    english_name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RefreshCardUpdateResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    id: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    english_name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    face_changed: bool,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    metadata_changed: bool,
    previous_name: Option<String>,
    previous_english_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_field_names)]
struct RefreshTimingResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    metadata_ms: f64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    download_ms: f64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    build_ms: f64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    total_ms: f64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RefreshResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    cards: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    templates_version: String,
    previous_templates_version: Option<String>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    templates_bytes: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    forced: bool,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    changed: bool,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    initial_build: bool,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    endpoint: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    characters: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    actions: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    previous_cards: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    previous_characters: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    previous_actions: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    downloaded: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    reused: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    added_count: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    removed_count: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    updated_count: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    face_updated_count: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    metadata_updated_count: usize,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    added: Vec<RefreshCardSummaryResp>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    removed: Vec<RefreshCardSummaryResp>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    updated: Vec<RefreshCardUpdateResp>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    timing: RefreshTimingResp,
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
    let primary = match loc {
        Locale::Zh => {
            if name.trim().is_empty() {
                english_name.trim()
            } else {
                name.trim()
            }
        }
        Locale::En => {
            if english_name.trim().is_empty() {
                name.trim()
            } else {
                english_name.trim()
            }
        }
    };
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
    let cnt_s = total_count.to_string();
    lines.push(i18n::render(header_tpl, &[("count", &cnt_s)]));
    let mut shown = 0usize;
    for item in items.iter().take(MAX_DISPLAY_ITEMS) {
        let label = localized_card_name(loc, &item.name, &item.english_name, item.id);
        lines.push(format!("• {label}"));
        shown += 1;
    }
    let remaining = total_count.saturating_sub(shown);
    if remaining > 0 {
        let rem_s = remaining.to_string();
        lines.push(i18n::render(more_tpl, &[("n", &rem_s)]));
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
    let cnt_s = total_count.to_string();
    lines.push(i18n::render(txt.updated_hdr, &[("count", &cnt_s)]));
    let mut shown = 0usize;
    for item in items.iter().take(MAX_DISPLAY_ITEMS) {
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
        shown += 1;
    }
    let remaining = total_count.saturating_sub(shown);
    if remaining > 0 {
        let rem_s = remaining.to_string();
        lines.push(i18n::render(txt.more_items, &[("n", &rem_s)]));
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
    let mut lines = Vec::with_capacity(6);
    lines.push(
        if info.metadata_cached && info.templates_cached {
            txt.info_ready
        } else {
            txt.info_warming
        }
        .to_string(),
    );

    let total_s = total.to_string();
    let chars_s = info.characters.to_string();
    let actions_s = info.actions.to_string();
    lines.push(i18n::render(
        txt.cards_line,
        &[
            ("total", &total_s),
            ("chars", &chars_s),
            ("actions", &actions_s),
        ],
    ));

    if let Some(ver_line) = format_version_display(
        info.templates_version.as_deref(),
        None,
        info.templates_bytes,
        txt,
    ) {
        lines.push(ver_line);
    } else {
        lines.push(i18n::render(txt.version_line, &[("ver", txt.version_none)]));
    }

    let meta_s = if info.metadata_cached {
        txt.yes
    } else {
        txt.no
    };
    let tpl_s = if info.templates_cached {
        txt.yes
    } else {
        txt.no
    };
    let imgs_s = info.images_cached.to_string();
    lines.push(i18n::render(
        txt.info_cache_line,
        &[("meta", meta_s), ("tpl", tpl_s), ("imgs", &imgs_s)],
    ));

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

    let mut lines = Vec::with_capacity(16);
    lines.push(title.to_string());

    let total_s = format_with_delta(
        resp.cards,
        (!resp.initial_build).then_some(resp.previous_cards),
    );
    let chars_s = format_with_delta(
        resp.characters,
        (!resp.initial_build).then_some(resp.previous_characters),
    );
    let actions_s = format_with_delta(
        resp.actions,
        (!resp.initial_build).then_some(resp.previous_actions),
    );
    lines.push(i18n::render(
        txt.cards_line,
        &[
            ("total", &total_s),
            ("chars", &chars_s),
            ("actions", &actions_s),
        ],
    ));

    if let Some(ver_line) = format_version_display(
        Some(resp.templates_version.as_str()),
        resp.previous_templates_version.as_deref(),
        Some(resp.templates_bytes),
        txt,
    ) {
        lines.push(ver_line);
    }

    let dl_s = resp.downloaded.to_string();
    let reused_s = resp.reused.to_string();
    lines.push(i18n::render(
        txt.transfer_line,
        &[("dl", &dl_s), ("reused", &reused_s)],
    ));

    let has_diff = resp.added_count > 0 || resp.updated_count > 0 || resp.removed_count > 0;
    if !resp.initial_build && has_diff {
        let a_s = resp.added_count.to_string();
        let u_s = resp.updated_count.to_string();
        let f_s = resp.face_updated_count.to_string();
        let m_s = resp.metadata_updated_count.to_string();
        let r_s = resp.removed_count.to_string();
        lines.push(i18n::render(
            txt.diff_summary,
            &[
                ("added", &a_s),
                ("updated", &u_s),
                ("face", &f_s),
                ("meta", &m_s),
                ("removed", &r_s),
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
    let total_t = format_ms(t.total_ms);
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
        &[("total", &total_t), ("parts", &parts)],
    ));

    if !resp.endpoint.trim().is_empty() {
        lines.push(i18n::render(
            txt.endpoint_line,
            &[("endpoint", resp.endpoint.trim())],
        ));
    }

    lines.join("\n")
}

#[derive(Clone, Copy)]
enum Transport {
    Public,
    #[cfg(test)]
    TrustedLoopback,
}

async fn run_with_transport(ctx: SkillContext<'_>, transport: Transport) -> Result<SkillOutcome> {
    let Some(mode) = parse_mode(ctx.arg(), ctx.has_tag("force")) else {
        return Ok(SkillOutcome::Pass);
    };
    let txt = ctx.text(&TEXT);
    let base = resolve_base_url(ctx, txt).await?;
    let hdrs = [("User-Agent", APP_UA)];
    let raw_mode = ctx.has_tag("raw");

    match mode {
        Mode::Info => {
            let url = format!("{base}/v1/assets");
            if raw_mode {
                let val: serde_json::Value = match transport {
                    Transport::Public => ctx.get_public_json(&url, &hdrs).await?,
                    #[cfg(test)]
                    Transport::TrustedLoopback => ctx.get_trusted_json_with(&url, &hdrs).await?,
                };
                return ctx.reply_json(val);
            }
            let info: AssetsInfoResp = match transport {
                Transport::Public => ctx.get_public_json(&url, &hdrs).await?,
                #[cfg(test)]
                Transport::TrustedLoopback => ctx.get_trusted_json_with(&url, &hdrs).await?,
            };
            ctx.reply(format_info_reply(&info, txt))
        }
        Mode::Refresh { force } => {
            let url = if force {
                format!("{base}/v1/assets/refresh?force=1")
            } else {
                format!("{base}/v1/assets/refresh")
            };
            if raw_mode {
                let val: serde_json::Value = match transport {
                    Transport::Public => {
                        ctx.post_public_json_timeout::<(), _>(&url, &hdrs, None, REFRESH_TIMEOUT)
                            .await?
                    }
                    #[cfg(test)]
                    Transport::TrustedLoopback => {
                        ctx.post_trusted_json_timeout::<(), _>(&url, &hdrs, None, REFRESH_TIMEOUT)
                            .await?
                    }
                };
                return ctx.reply_json(val);
            }
            let resp: RefreshResp = match transport {
                Transport::Public => {
                    ctx.post_public_json_timeout::<(), _>(&url, &hdrs, None, REFRESH_TIMEOUT)
                        .await?
                }
                #[cfg(test)]
                Transport::TrustedLoopback => {
                    ctx.post_trusted_json_timeout::<(), _>(&url, &hdrs, None, REFRESH_TIMEOUT)
                        .await?
                }
            };
            ctx.reply(format_refresh_reply(&resp, ctx.locale, txt))
        }
    }
}

/// Refreshes or inspects `PioVision` GI-TCG card recognition assets.
pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    run_with_transport(ctx, Transport::Public).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::{Arc, Mutex};

    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_core::{ErrorKind, Reply, Request};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::skills::dispatch_message;
    use crate::testing::test_runtime;

    async fn spawn_mock_server(
        responses: Vec<(&'static str, String)>,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);

        let handle = tokio::spawn(async move {
            for (status, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_text.lines().next().unwrap_or("").trim().to_string();
                captured_clone.lock().unwrap().push(first_line);
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        (format!("http://{addr}"), captured, handle)
    }

    async fn dispatch_local(
        rt: &crate::infra::Runtime,
        inv: &rb_core::dsl::Invocation,
        locale: Locale,
        now_unix: i64,
    ) -> Result<SkillOutcome> {
        let (word, arg) = rb_core::media::split_first_word(&inv.msg);
        run_with_transport(
            SkillContext {
                rt,
                inv,
                trigger: crate::skills::TriggerKind::Command { word, arg },
                locale,
                now_unix,
            },
            Transport::TrustedLoopback,
        )
        .await
    }

    #[tokio::test]
    async fn detailed_noop_and_initial_refresh_modes_format_cleanly() {
        let detailed_json = serde_json::json!({
            "ok": true,
            "forced": false,
            "changed": true,
            "initial_build": false,
            "cards": 644,
            "previous_cards": 642,
            "characters": 150,
            "previous_characters": 149,
            "actions": 494,
            "previous_actions": 493,
            "previous_templates_version": "aaaa1111bbbb2222",
            "templates_version": "cccc3333dddd4444",
            "templates_bytes": 1_363_149,
            "downloaded": 3,
            "reused": 641,
            "added_count": 2,
            "removed_count": 1,
            "updated_count": 2,
            "face_updated_count": 1,
            "metadata_updated_count": 1,
            "diff_truncated": false,
            "added": [
                { "id": 1101, "share_id": 1, "kind": "character", "name": "甘雨", "english_name": "Ganyu", "card_face": "face_1101" },
                { "id": 311_001, "share_id": 2, "kind": "action", "name": "新行动牌", "english_name": "New Action", "card_face": "face_311001" }
            ],
            "removed": [
                { "id": 9999, "share_id": 9, "kind": "action", "name": "旧卡", "english_name": "Old Card", "card_face": "face_9999" }
            ],
            "updated": [
                {
                    "id": 1201, "share_id": 3, "kind": "character",
                    "name": "芭芭拉", "english_name": "Barbara", "card_face": "face_1201_v2",
                    "face_changed": true, "metadata_changed": false,
                    "previous_card_face": "face_1201_v1"
                },
                {
                    "id": 311_002, "share_id": 4, "kind": "action",
                    "name": "修订名称", "english_name": "Revised Name", "card_face": "face_311002",
                    "face_changed": false, "metadata_changed": true,
                    "previous_name": "原名称", "previous_english_name": "Original Name"
                }
            ],
            "timing": { "metadata_ms": 120.4, "download_ms": 1450.2, "build_ms": 230.1, "total_ms": 1800.7 },
            "endpoint": "https://static-data.piovium.org/api/v5"
        })
        .to_string();

        let noop_json = serde_json::json!({
            "ok": true,
            "forced": false,
            "changed": false,
            "initial_build": false,
            "cards": 644,
            "previous_cards": 644,
            "characters": 150,
            "previous_characters": 150,
            "actions": 494,
            "previous_actions": 494,
            "previous_templates_version": "cccc3333dddd4444",
            "templates_version": "cccc3333dddd4444",
            "templates_bytes": 1_363_149,
            "downloaded": 0,
            "reused": 644,
            "added_count": 0,
            "removed_count": 0,
            "updated_count": 0,
            "face_updated_count": 0,
            "metadata_updated_count": 0,
            "diff_truncated": false,
            "added": [],
            "removed": [],
            "updated": [],
            "timing": { "metadata_ms": 95.0, "download_ms": 0.0, "build_ms": 0.0, "total_ms": 96.0 },
            "endpoint": "https://static-data.piovium.org/api/v5"
        })
        .to_string();

        let initial_json = serde_json::json!({
            "ok": true,
            "forced": false,
            "changed": true,
            "initial_build": true,
            "cards": 642,
            "previous_cards": 0,
            "characters": 149,
            "previous_characters": 0,
            "actions": 493,
            "previous_actions": 0,
            "templates_version": "9fde69cf163434c1",
            "templates_bytes": 1_200_000,
            "downloaded": 642,
            "reused": 0,
            "added_count": 642,
            "removed_count": 0,
            "updated_count": 0,
            "face_updated_count": 0,
            "metadata_updated_count": 0,
            "diff_truncated": false,
            "added": [],
            "removed": [],
            "updated": [],
            "timing": { "metadata_ms": 100.0, "download_ms": 2100.0, "build_ms": 300.0, "total_ms": 2500.0 },
            "endpoint": "https://static-data.piovium.org/api/v5"
        })
        .to_string();

        let (base_url, captured, srv) = spawn_mock_server(vec![
            ("200 OK", detailed_json.clone()),
            ("200 OK", detailed_json),
            ("200 OK", noop_json),
            ("200 OK", initial_json),
        ])
        .await;

        let rt = test_runtime();
        rt.db
            .sync_db()
            .entries()
            .set(EntryKind::Cfg, "piovision_url", &base_url, "u1", 1)
            .unwrap();

        let inv = parse(Request {
            msg: "pv".to_string(),
            ..Default::default()
        })
        .unwrap();
        let zh_out = dispatch_local(&rt, &inv, Locale::Zh, 1000).await.unwrap();
        match zh_out {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("PioVision 资源已更新"), "{text}");
                assert!(text.contains("644 (+2)"), "{text}");
                assert!(
                    text.contains("aaaa1111bbbb2222 → cccc3333dddd4444"),
                    "{text}"
                );
                assert!(text.contains("1.30 MB"), "{text}");
                assert!(text.contains("抓取提取：3"), "{text}");
                assert!(text.contains("• 甘雨"), "{text}");
                assert!(text.contains("原名称 → 修订名称"), "{text}");
                assert!(text.contains("1.80s"), "{text}");
            }
            other => panic!("unexpected {other:?}"),
        }

        let en_out = dispatch_local(&rt, &inv, Locale::En, 1000).await.unwrap();
        match en_out {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("PioVision Assets Updated"), "{text}");
                assert!(text.contains("• Ganyu"), "{text}");
                assert!(text.contains("Original Name → Revised Name"), "{text}");
                assert!(text.contains("• Old Card"), "{text}");
            }
            other => panic!("unexpected {other:?}"),
        }

        let noop_out = dispatch_local(&rt, &inv, Locale::Zh, 1000).await.unwrap();
        match noop_out {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("已是最新"), "{text}");
                assert!(text.contains("抓取提取：0"), "{text}");
            }
            other => panic!("unexpected {other:?}"),
        }

        let initial_out = dispatch_local(&rt, &inv, Locale::En, 1000).await.unwrap();
        match initial_out {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("PioVision Assets Initialized"), "{text}");
                assert!(text.contains("642"), "{text}");
                assert!(text.contains("9fde69cf163434c1"), "{text}");
                assert!(text.contains("1.14 MB"), "{text}");
                assert!(text.contains("Downloaded: 642"), "{text}");
                assert!(text.contains("2.50s"), "{text}");
                assert!(!text.contains("(+642)"), "{text}");
                assert!(!text.contains("Changes:"), "{text}");
            }
            other => panic!("unexpected {other:?}"),
        }

        srv.await.unwrap();
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 4);
        assert!(
            reqs.iter()
                .all(|r| r.starts_with("POST /v1/assets/refresh "))
        );
    }

    #[tokio::test]
    async fn force_info_raw_passthrough_and_validation_work() {
        let info_json = serde_json::json!({
            "templates_version": "9fde69cf163434c1",
            "templates_bytes": 1_200_000,
            "endpoint": "https://static-data.piovium.org/api/v5",
            "metadata_cached": true,
            "templates_cached": true,
            "images_cached": 642,
            "characters": 149,
            "actions": 493
        })
        .to_string();
        let force_json = serde_json::json!({
            "ok": true,
            "forced": true,
            "changed": true,
            "initial_build": false,
            "cards": 642,
            "previous_cards": 642,
            "characters": 149,
            "previous_characters": 149,
            "actions": 493,
            "previous_actions": 493,
            "previous_templates_version": "9fde69cf163434c1",
            "templates_version": "9fde69cf163434c1",
            "templates_bytes": 1_200_000,
            "downloaded": 642,
            "reused": 0,
            "added_count": 0,
            "removed_count": 0,
            "updated_count": 0,
            "face_updated_count": 0,
            "metadata_updated_count": 0,
            "added": [],
            "removed": [],
            "updated": [],
            "timing": { "metadata_ms": 80.0, "download_ms": 1800.0, "build_ms": 220.0, "total_ms": 2100.0 },
            "endpoint": "https://static-data.piovium.org/api/v5"
        })
        .to_string();

        let (base_url, captured, srv) = spawn_mock_server(vec![
            ("200 OK", force_json.clone()),
            ("200 OK", force_json.clone()),
            ("200 OK", info_json.clone()),
            ("200 OK", info_json),
            ("200 OK", force_json),
        ])
        .await;

        let rt = test_runtime();
        rt.db
            .sync_db()
            .entries()
            .set(
                EntryKind::Cfg,
                "piovision_url",
                &format!("{base_url}/"),
                "u1",
                1,
            )
            .unwrap();

        let inv_force_arg = parse(Request {
            msg: "pv force".to_string(),
            ..Default::default()
        })
        .unwrap();
        let r1 = dispatch_local(&rt, &inv_force_arg, Locale::Zh, 1000)
            .await
            .unwrap();
        assert!(matches!(
            r1,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("强制重建完成")
        ));

        let inv_force_tag = parse(Request {
            msg: "#force pv refresh".to_string(),
            ..Default::default()
        })
        .unwrap();
        let r2 = dispatch_local(&rt, &inv_force_tag, Locale::En, 1000)
            .await
            .unwrap();
        assert!(matches!(
            r2,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("Rebuilt (Force)")
        ));

        let inv_info = parse(Request {
            msg: "piovision info".to_string(),
            ..Default::default()
        })
        .unwrap();
        let r3 = dispatch_local(&rt, &inv_info, Locale::Zh, 1000)
            .await
            .unwrap();
        assert!(matches!(
            r3,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("已就绪") && text.contains("9fde69cf163434c1") && text.contains("1.14 MB")
        ));

        let inv_raw_info = parse(Request {
            msg: "#raw pv status".to_string(),
            ..Default::default()
        })
        .unwrap();
        let r4 = dispatch_local(&rt, &inv_raw_info, Locale::En, 1000)
            .await
            .unwrap();
        assert!(matches!(
            r4,
            SkillOutcome::Reply(Reply::Json(val)) if val["templates_version"] == "9fde69cf163434c1"
        ));

        let inv_raw_refresh = parse(Request {
            msg: "#raw pv".to_string(),
            ..Default::default()
        })
        .unwrap();
        let r5 = dispatch_local(&rt, &inv_raw_refresh, Locale::En, 1000)
            .await
            .unwrap();
        assert!(matches!(
            r5,
            SkillOutcome::Reply(Reply::Json(val)) if val["forced"] == true
        ));

        srv.await.unwrap();
        {
            let reqs = captured.lock().unwrap();
            assert_eq!(reqs[0], "POST /v1/assets/refresh?force=1 HTTP/1.1");
            assert_eq!(reqs[1], "POST /v1/assets/refresh?force=1 HTTP/1.1");
            assert_eq!(reqs[2], "GET /v1/assets HTTP/1.1");
            assert_eq!(reqs[3], "GET /v1/assets HTTP/1.1");
            assert_eq!(reqs[4], "POST /v1/assets/refresh HTTP/1.1");
        }

        // Natural language or unrecognized subcommands pass through cleanly
        let inv_pass = parse(Request {
            msg: "piovision 是什么".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            dispatch_message(&rt, &inv_pass, &inv_pass.msg, Locale::Zh, 1000)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );

        // Invalid custom $piovision_url yields BadInput
        rt.db
            .sync_db()
            .entries()
            .set(
                EntryKind::Cfg,
                "piovision_url",
                "ftp://invalid.host",
                "u1",
                2,
            )
            .unwrap();
        let err = dispatch_message(&rt, &inv_info, &inv_info.msg, Locale::En, 1000)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn blocks_private_loopback_piovision_url_via_dispatch() {
        let rt = test_runtime();
        rt.db
            .sync_db()
            .entries()
            .set(
                EntryKind::Cfg,
                "piovision_url",
                "http://127.0.0.1:9",
                "u1",
                1,
            )
            .unwrap();
        for msg in ["pv", "pv info"] {
            let inv = parse(Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let err = dispatch_message(&rt, &inv, &inv.msg, Locale::En, 1000)
                .await
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "msg={msg}");
        }
    }
}
