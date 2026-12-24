//! Telegram Bot API Markdown -> HTML renderer and UTF-16 / byte-capped chunker.

use std::fmt::Write as _;

use rb_core::TextFormat;

use crate::common::{is_fence_close, parse_fence_open, split_fenced_chunks_utf16};
use crate::render::table::{parse_pipe_table, render_table_aligned, render_table_cards};
use crate::render::{
    HR_LINE, find_inline_code_span, is_hr_line, parse_atx_heading, parse_blockquote_line,
    parse_inline_link, parse_unordered_bullet,
};

/// Telegram Bot API `sendMessage` / `editMessageText` limit in UTF-16 code units.
pub const MAX_TELEGRAM_CHARS: usize = 4096;
/// Safety ceiling on raw serialized HTML payload bytes to avoid entity-expansion rejections.
pub const MAX_TELEGRAM_HTML_BYTES: usize = 16 * 1024;
const TELEGRAM_TABLE_MAX_WIDTH: usize = 52;
const EXPANDABLE_QUOTE_LINES: usize = 4;
const EXPANDABLE_QUOTE_CHARS: usize = 240;
const SPLIT_MD_BUDGET_CHARS: usize = 3500;
const MAX_INLINE_MD_DEPTH: usize = 16;

/// Escapes `&`, `<`, and `>` for Telegram HTML text nodes.
pub fn escape_html(s: &str) -> String {
    escape_html_slices(s, false)
}

/// Escapes `&`, `<`, `>`, and `"` for Telegram HTML attribute values.
pub fn escape_attr(s: &str) -> String {
    escape_html_slices(s, true)
}

fn escape_html_slices(s: &str, escape_quotes: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0usize;
    for (idx, b) in s.bytes().enumerate() {
        let repl = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' if escape_quotes => "&quot;",
            _ => continue,
        };
        out.push_str(s.get(last..idx).unwrap_or(""));
        out.push_str(repl);
        last = idx + 1;
    }
    out.push_str(s.get(last..).unwrap_or(""));
    out
}

/// Converts Markdown into Telegram Bot API HTML (tables, H1-H3, expandable blockquotes,
/// lists, thematic breaks, links, images, spoilers, bold/italic/strikethrough/code).
///
/// Underscores (`snake_case`) are preserved literally to avoid mangling code identifiers.
pub fn markdown_to_telegram_html(s: &str) -> String {
    let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut out = String::with_capacity(normalized.len() + normalized.len() / 8);
    let mut i = 0usize;
    let mut in_fence = false;
    let mut fence_ticks = 0usize;
    let mut fence_lang = String::new();
    let mut code_buf = String::new();
    let mut quote_lines: Vec<String> = Vec::new();

    while let Some(&line) = lines.get(i) {
        if !in_fence {
            if let Some((ticks, lang)) = parse_fence_open(line) {
                flush_blockquote(&mut out, &mut quote_lines);
                in_fence = true;
                fence_ticks = ticks;
                fence_lang = lang.to_string();
                code_buf.clear();
                i += 1;
                continue;
            }
            if let Some(qline) = parse_blockquote_line(line) {
                quote_lines.push(render_inline_markdown(qline, true, 0));
                i += 1;
                continue;
            }
            flush_blockquote(&mut out, &mut quote_lines);
            if let Some((tbl, used)) = parse_pipe_table(lines.get(i..).unwrap_or(&[])) {
                push_nl(&mut out);
                let stripped = crate::render::table::PipeTable {
                    headers: tbl
                        .headers
                        .iter()
                        .map(|c| crate::render::qq::strip_inline_md(c))
                        .collect(),
                    rows: tbl
                        .rows
                        .iter()
                        .map(|r| {
                            r.iter()
                                .map(|c| crate::render::qq::strip_inline_md(c))
                                .collect()
                        })
                        .collect(),
                };
                if let Some(aligned) = render_table_aligned(&stripped, TELEGRAM_TABLE_MAX_WIDTH) {
                    out.push_str("<pre>");
                    out.push_str(&escape_html(&aligned));
                    out.push_str("</pre>");
                } else {
                    let cards = render_table_cards(&tbl);
                    let rendered = cards
                        .split('\n')
                        .map(|l| render_inline_markdown(l, true, 0))
                        .collect::<Vec<_>>()
                        .join("\n");
                    out.push_str(&rendered);
                }
                i += used;
                continue;
            }
            push_nl(&mut out);
            if is_hr_line(line) {
                out.push_str(HR_LINE);
            } else if let Some((level, heading)) = parse_atx_heading(line) {
                let rendered = render_inline_markdown(heading, true, 0);
                if level == 1 {
                    let _ = write!(out, "<b><u>{rendered}</u></b>");
                } else {
                    let _ = write!(out, "<b>{rendered}</b>");
                }
            } else if let Some((indent, body)) = parse_unordered_bullet(line) {
                out.push_str(indent);
                out.push_str("• ");
                out.push_str(&render_inline_markdown(body, true, 0));
            } else {
                out.push_str(&render_inline_markdown(line, true, 0));
            }
            i += 1;
            continue;
        }
        if is_fence_close(line, fence_ticks) {
            push_nl(&mut out);
            write_code_block(&mut out, &fence_lang, &code_buf);
            in_fence = false;
            fence_ticks = 0;
            fence_lang.clear();
            code_buf.clear();
        } else {
            push_nl(&mut code_buf);
            code_buf.push_str(line);
        }
        i += 1;
    }

    flush_blockquote(&mut out, &mut quote_lines);
    if in_fence {
        push_nl(&mut out);
        write_code_block(&mut out, &fence_lang, &code_buf);
    }
    out
}

fn push_nl(out: &mut String) {
    if !out.is_empty() {
        out.push('\n');
    }
}

fn flush_blockquote(out: &mut String, lines: &mut Vec<String>) {
    if lines.is_empty() {
        return;
    }
    let body = lines.join("\n");
    let expandable =
        lines.len() >= EXPANDABLE_QUOTE_LINES || body.chars().count() >= EXPANDABLE_QUOTE_CHARS;
    push_nl(out);
    if expandable {
        out.push_str("<blockquote expandable>");
    } else {
        out.push_str("<blockquote>");
    }
    out.push_str(&body);
    out.push_str("</blockquote>");
    lines.clear();
}

fn write_code_block(out: &mut String, lang: &str, code: &str) {
    if lang.is_empty() {
        out.push_str("<pre><code>");
    } else {
        let _ = write!(out, "<pre><code class=\"language-{}\">", escape_attr(lang));
    }
    out.push_str(&escape_html(code));
    out.push_str("</code></pre>");
}

enum SpanScan<'a> {
    Matched(&'a str, usize),
    WhitespaceStart,
    DeadUntil(usize),
}

fn render_inline_markdown(s: &str, allow_links: bool, depth: usize) -> String {
    if depth >= MAX_INLINE_MD_DEPTH {
        return escape_html(s);
    }
    let mut b = String::with_capacity(s.len());
    let mut i = 0usize;
    let bytes = s.as_bytes();
    let mut dead_ticks_mask = 0u64;
    let mut dead_triple = 0usize;
    let mut dead_double = 0usize;
    let mut dead_tilde = 0usize;
    let mut dead_spoiler = 0usize;
    let mut dead_single = 0usize;

    while i < bytes.len() {
        let rest = s.get(i..).unwrap_or("");
        match bytes.get(i).copied().unwrap_or(b' ') {
            b'`' => {
                let tick_len = bytes
                    .get(i..)
                    .map_or(1, |t| t.iter().take_while(|&&c| c == b'`').count());
                let is_dead = tick_len <= 64 && (dead_ticks_mask & (1u64 << (tick_len - 1))) != 0;
                if !is_dead {
                    if let Some((inner, next)) = find_inline_code_span(s, i) {
                        let _ = write!(b, "<code>{}</code>", escape_html(inner));
                        i = next;
                        continue;
                    }
                    if tick_len <= 64 {
                        dead_ticks_mask |= 1u64 << (tick_len - 1);
                    }
                }
                for _ in 0..tick_len {
                    b.push('`');
                }
                i += tick_len;
            }
            b'!' | b'[' => {
                if allow_links && let Some((label, href, next, is_img)) = parse_inline_link(s, i) {
                    if is_img && label.trim().is_empty() {
                        let _ = write!(
                            b,
                            "<a href=\"{}\">{}</a>",
                            escape_attr(href),
                            escape_html(href)
                        );
                    } else {
                        let _ = write!(
                            b,
                            "<a href=\"{}\">{}</a>",
                            escape_attr(href),
                            render_inline_markdown(label, false, depth + 1)
                        );
                    }
                    i = next;
                    continue;
                }
                b.push(if bytes.get(i) == Some(&b'!') {
                    '!'
                } else {
                    '['
                });
                i += 1;
            }
            b'|' if rest.starts_with("||") => {
                if i >= dead_spoiler {
                    match find_delimited_span(s, i, "||") {
                        SpanScan::Matched(inner, next) => {
                            let _ = write!(
                                b,
                                "<tg-spoiler>{}</tg-spoiler>",
                                render_inline_markdown(inner, allow_links, depth + 1)
                            );
                            i = next;
                            continue;
                        }
                        SpanScan::DeadUntil(u) => dead_spoiler = u,
                        SpanScan::WhitespaceStart => {}
                    }
                }
                b.push_str("||");
                i += 2;
            }
            b'*' => {
                if rest.starts_with("***") && i >= dead_triple {
                    match find_delimited_span(s, i, "***") {
                        SpanScan::Matched(inner, next) => {
                            let _ = write!(
                                b,
                                "<b><i>{}</i></b>",
                                render_inline_markdown(inner, allow_links, depth + 1)
                            );
                            i = next;
                            continue;
                        }
                        SpanScan::DeadUntil(u) => dead_triple = u,
                        SpanScan::WhitespaceStart => {}
                    }
                }
                if rest.starts_with("**") {
                    if i >= dead_double {
                        match find_delimited_span(s, i, "**") {
                            SpanScan::Matched(inner, next) => {
                                let _ = write!(
                                    b,
                                    "<b>{}</b>",
                                    render_inline_markdown(inner, allow_links, depth + 1)
                                );
                                i = next;
                                continue;
                            }
                            SpanScan::DeadUntil(u) => dead_double = u,
                            SpanScan::WhitespaceStart => {}
                        }
                    }
                    b.push_str("**");
                    i += 2;
                    continue;
                }
                if i >= dead_single {
                    match find_single_star_span(s, i) {
                        SpanScan::Matched(inner, next) => {
                            let _ = write!(
                                b,
                                "<i>{}</i>",
                                render_inline_markdown(inner, allow_links, depth + 1)
                            );
                            i = next;
                            continue;
                        }
                        SpanScan::DeadUntil(u) => dead_single = u,
                        SpanScan::WhitespaceStart => {}
                    }
                }
                b.push('*');
                i += 1;
            }
            b'~' if rest.starts_with("~~") => {
                if i >= dead_tilde {
                    match find_delimited_span(s, i, "~~") {
                        SpanScan::Matched(inner, next) => {
                            let _ = write!(
                                b,
                                "<s>{}</s>",
                                render_inline_markdown(inner, allow_links, depth + 1)
                            );
                            i = next;
                            continue;
                        }
                        SpanScan::DeadUntil(u) => dead_tilde = u,
                        SpanScan::WhitespaceStart => {}
                    }
                }
                b.push_str("~~");
                i += 2;
            }
            b'&' => {
                b.push_str("&amp;");
                i += 1;
            }
            b'<' => {
                b.push_str("&lt;");
                i += 1;
            }
            b'>' => {
                b.push_str("&gt;");
                i += 1;
            }
            _ => {
                let ch = rest.chars().next().unwrap_or(' ');
                b.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    b
}

fn find_delimited_span<'a>(s: &'a str, start: usize, delim: &str) -> SpanScan<'a> {
    let body_start = start + delim.len();
    let rest = s.get(body_start..).unwrap_or("");
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        return SpanScan::WhitespaceStart;
    }
    let bytes = s.as_bytes();
    let mut pos = body_start;
    let mut unmatched_single = false;
    let mut inner_triple = 0usize;
    while pos < bytes.len() {
        if bytes.get(pos) == Some(&b'`') {
            if let Some((_, next)) = find_inline_code_span(s, pos) {
                pos = next;
                continue;
            }
            pos += bytes
                .get(pos..)
                .map_or(1, |t| t.iter().take_while(|&&c| c == b'`').count());
            continue;
        }
        let tail = s.get(pos..).unwrap_or("");
        if delim == "**" && bytes.get(pos) == Some(&b'*') {
            let run = bytes
                .get(pos..)
                .map_or(1, |t| t.iter().take_while(|&&c| c == b'*').count());
            let before = s.get(body_start..pos).unwrap_or("");
            let after = s.get(pos + run..).unwrap_or("");
            match run {
                1 => {
                    if !unmatched_single {
                        if !after.is_empty() && !after.starts_with(char::is_whitespace) {
                            unmatched_single = true;
                        }
                    } else if !before.ends_with(char::is_whitespace) {
                        unmatched_single = false;
                    }
                    pos += 1;
                    continue;
                }
                2 => {
                    if !before.is_empty() && !before.ends_with(char::is_whitespace) {
                        return SpanScan::Matched(before, pos + 2);
                    }
                    pos += 2;
                    continue;
                }
                3 => {
                    if inner_triple > 0 && !before.ends_with(char::is_whitespace) {
                        inner_triple -= 1;
                        pos += 3;
                        continue;
                    }
                    if unmatched_single
                        && !before.is_empty()
                        && !before.ends_with(char::is_whitespace)
                    {
                        return SpanScan::Matched(
                            s.get(body_start..pos + 1).unwrap_or(""),
                            pos + 3,
                        );
                    }
                    if (before.is_empty() || before.ends_with(char::is_whitespace))
                        && !after.is_empty()
                        && !after.starts_with(char::is_whitespace)
                    {
                        inner_triple += 1;
                        pos += 3;
                        continue;
                    }
                    if !before.is_empty() && !before.ends_with(char::is_whitespace) {
                        return SpanScan::Matched(before, pos + 2);
                    }
                    pos += 3;
                    continue;
                }
                _ => {
                    pos += run;
                    continue;
                }
            }
        }
        if tail.starts_with(delim) {
            let inner = s.get(body_start..pos).unwrap_or("");
            if !inner.is_empty() && !inner.ends_with(char::is_whitespace) {
                return SpanScan::Matched(inner, pos + delim.len());
            }
            pos += delim.len();
            continue;
        }
        pos += tail.chars().next().map_or(1, char::len_utf8);
    }
    SpanScan::DeadUntil(s.len())
}

fn find_single_star_span(s: &str, start: usize) -> SpanScan<'_> {
    let body_start = start + 1;
    let rest = s.get(body_start..).unwrap_or("");
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        return SpanScan::WhitespaceStart;
    }
    let bytes = s.as_bytes();
    let mut i = body_start;
    let mut in_bold = false;
    let mut inner_triple = 0usize;
    while i < bytes.len() {
        if bytes.get(i) == Some(&b'`') {
            if let Some((_, next)) = find_inline_code_span(s, i) {
                i = next;
                continue;
            }
            i += bytes
                .get(i..)
                .map_or(1, |t| t.iter().take_while(|&&c| c == b'`').count());
            continue;
        }
        if bytes.get(i) == Some(&b'*') {
            let run = bytes
                .get(i..)
                .map_or(1, |t| t.iter().take_while(|&&c| c == b'*').count());
            let inner = s.get(body_start..i).unwrap_or("");
            let after = s.get(i + run..).unwrap_or("");
            match run {
                1 => {
                    return if !inner.is_empty() && !inner.ends_with(char::is_whitespace) {
                        SpanScan::Matched(inner, i + 1)
                    } else {
                        SpanScan::DeadUntil(i)
                    };
                }
                2 => {
                    if !in_bold {
                        if !after.is_empty() && !after.starts_with(char::is_whitespace) {
                            in_bold = true;
                        }
                    } else if !inner.ends_with(char::is_whitespace) {
                        in_bold = false;
                    }
                    i += 2;
                    continue;
                }
                3 => {
                    if inner_triple > 0 && !inner.ends_with(char::is_whitespace) {
                        inner_triple -= 1;
                        i += 3;
                        continue;
                    }
                    if in_bold && !inner.ends_with(char::is_whitespace) {
                        return SpanScan::Matched(s.get(body_start..i + 2).unwrap_or(""), i + 3);
                    }
                    if !after.is_empty() && !after.starts_with(char::is_whitespace) {
                        inner_triple += 1;
                    }
                    i += 3;
                    continue;
                }
                _ => {
                    i += run;
                    continue;
                }
            }
        }
        i += s
            .get(i..)
            .and_then(|t| t.chars().next())
            .map_or(1, char::len_utf8);
    }
    SpanScan::DeadUntil(s.len())
}

fn unescape_html_entity(s: &str) -> Option<(char, usize)> {
    [
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&quot;", '"'),
        ("&amp;", '&'),
    ]
    .into_iter()
    .find_map(|(ent, ch)| s.starts_with(ent).then_some((ch, ent.len())))
}

fn unescape_html_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < s.len() {
        let rest = s.get(i..).unwrap_or("");
        if rest.starts_with('&')
            && let Some((ch, len)) = unescape_html_entity(rest)
        {
            out.push(ch);
            i += len;
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn extract_anchor_href(tag: &str) -> Option<String> {
    let mut i = 2usize;
    while i + 5 < tag.len() {
        let prev_ws = tag
            .get(..i)
            .and_then(|s| s.chars().next_back())
            .is_some_and(char::is_whitespace);
        let rest = tag.get(i..).unwrap_or("");
        if prev_ws
            && rest
                .get(..4)
                .is_some_and(|k| k.eq_ignore_ascii_case("href"))
            && rest.as_bytes().get(4) == Some(&b'=')
            && let Some(&quote) = rest.as_bytes().get(5)
            && (quote == b'"' || quote == b'\'')
            && let Some(after_q) = tag.get(i + 6..)
            && let Some(end_rel) = after_q.find(char::from(quote))
        {
            return Some(unescape_html_entities(after_q.get(..end_rel).unwrap_or("")));
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// Converts Telegram Bot API HTML subset back into readable plain text for fallbacks.
pub fn telegram_html_to_plain(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut i = 0usize;
    let mut active_anchor: Option<(usize, String)> = None;
    while i < html.len() {
        let rest = html.get(i..).unwrap_or("");
        if rest.starts_with('&')
            && let Some((ch, len)) = unescape_html_entity(rest)
        {
            out.push(ch);
            i += len;
            continue;
        }
        if rest.starts_with('<')
            && let Some(tag_len) = match_telegram_html_tag(rest)
        {
            let tag = rest.get(..tag_len).unwrap_or("");
            if tag == "</a>" {
                if let Some((start, href)) = active_anchor.take()
                    && !href.is_empty()
                {
                    let label = out.get(start..).unwrap_or("");
                    if label.trim().is_empty() {
                        out.push_str(&href);
                    } else if !label.contains(&href) {
                        let _ = write!(out, " ({href})");
                    }
                }
            } else if tag.starts_with("<a ") {
                let inner = tag.strip_suffix('>').unwrap_or(tag);
                active_anchor = Some((out.len(), extract_anchor_href(inner).unwrap_or_default()));
            }
            i += tag_len;
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Returns `true` when `html` contains at least one non-whitespace visible character.
pub fn html_has_visible_text(html: &str) -> bool {
    !telegram_html_to_plain(html).trim().is_empty()
}

fn match_telegram_html_tag(s: &str) -> Option<usize> {
    const SIMPLE_TAGS: &[&str] = &[
        "<b>",
        "</b>",
        "<i>",
        "</i>",
        "<s>",
        "</s>",
        "<u>",
        "</u>",
        "<blockquote>",
        "<blockquote expandable>",
        "</blockquote>",
        "<tg-spoiler>",
        "</tg-spoiler>",
        "<pre>",
        "</pre>",
        "<code>",
        "</code>",
        "</a>",
    ];
    for &tag in SIMPLE_TAGS {
        if s.starts_with(tag) {
            return Some(tag.len());
        }
    }
    if (s.starts_with("<code ") || s.starts_with("<a "))
        && let Some(end) = s.find('>')
        && s.get(..end).is_some_and(|tag| !tag.contains('\n'))
    {
        return Some(end + 1);
    }
    None
}

/// Splits `text` into Telegram-safe chunks of at most `max_utf16` UTF-16 code units.
pub fn split_telegram_chunks(text: &str, max_utf16: usize) -> Vec<String> {
    let limit = if max_utf16 == 0 {
        MAX_TELEGRAM_CHARS
    } else {
        max_utf16
    };
    split_fenced_chunks_utf16(text, limit)
}

/// Computes visible UTF-16 code units of Telegram HTML without expanding `<a href>` URLs.
fn telegram_html_visible_utf16_len(html: &str) -> usize {
    let mut len = 0usize;
    let mut i = 0usize;
    while i < html.len() {
        let rest = html.get(i..).unwrap_or("");
        if rest.starts_with('&')
            && let Some((ch, consumed)) = unescape_html_entity(rest)
        {
            len += ch.len_utf16();
            i += consumed;
            continue;
        }
        if rest.starts_with('<')
            && let Some(tag_len) = match_telegram_html_tag(rest)
        {
            i += tag_len;
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        len += ch.len_utf16();
        i += ch.len_utf8();
    }
    len
}

/// Formats and chunks `raw_text` according to `format`, enforcing UTF-16 and 16 KiB HTML caps.
pub fn prepare_telegram_chunks(raw_text: &str, format: TextFormat) -> Vec<(String, bool)> {
    if format == TextFormat::Plain {
        return split_telegram_chunks(raw_text, MAX_TELEGRAM_CHARS)
            .into_iter()
            .filter(|c| !c.trim().is_empty())
            .map(|c| (c, false))
            .collect();
    }
    let md_chunks = split_telegram_chunks(raw_text, SPLIT_MD_BUDGET_CHARS);
    let mut out = Vec::with_capacity(md_chunks.len());
    for md in md_chunks {
        let html = markdown_to_telegram_html(&md);
        let visible_utf16 = telegram_html_visible_utf16_len(&html);
        if visible_utf16 > 0
            && html_has_visible_text(&html)
            && visible_utf16 <= MAX_TELEGRAM_CHARS
            && html.len() <= MAX_TELEGRAM_HTML_BYTES
        {
            out.push((html, true));
        } else {
            for plain in split_telegram_chunks(&md, MAX_TELEGRAM_CHARS) {
                if !plain.trim().is_empty() {
                    out.push((plain, false));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_converts_upgrades_and_preserves_snake_case() {
        let md = "# H1\n## Title\n> Quoted **note**\n> second line\n- item\n---\nLook at `foo_bar` and **bold** + *italic* + ~~del~~ + ||secret|| + snake_case_var\n[link](https://example.com/a?x=1&y=2)\n![pic](https://cdn.example.com/p.png)\n```rust\nlet x = a < b;\n```\n| A | B |\n| - | - |\n| 1 | 2 |";
        let html = markdown_to_telegram_html(md);
        assert!(html.contains("<b><u>H1</u></b>"));
        assert!(html.contains("<b>Title</b>"));
        assert!(html.contains("<blockquote>Quoted <b>note</b>\nsecond line</blockquote>"));
        assert!(html.contains("• item"));
        assert!(html.contains(HR_LINE));
        assert!(html.contains("<code>foo_bar</code>"));
        assert!(html.contains("<b>bold</b>"));
        assert!(html.contains("<i>italic</i>"));
        assert!(html.contains("<s>del</s>"));
        assert!(html.contains("<tg-spoiler>secret</tg-spoiler>"));
        assert!(html.contains("snake_case_var"));
        assert!(html.contains("<a href=\"https://example.com/a?x=1&amp;y=2\">link</a>"));
        assert!(html.contains("<a href=\"https://cdn.example.com/p.png\">pic</a>"));
        assert!(html.contains("<pre><code class=\"language-rust\">let x = a &lt; b;</code></pre>"));
        assert!(html.contains("<pre>A │ B\n──┼──\n1 │ 2</pre>"));
        assert!(html_has_visible_text(&html));

        let long_quote = "> line 1\n> line 2\n> line 3\n> line 4";
        assert!(markdown_to_telegram_html(long_quote).contains("<blockquote expandable>"));
    }

    #[test]
    fn plain_format_skips_html_and_html_byte_cap_falls_back() {
        assert_eq!(
            prepare_telegram_chunks("keep **raw** <tag>", TextFormat::Plain),
            vec![("keep **raw** <tag>".to_string(), false)]
        );
        assert_eq!(
            prepare_telegram_chunks("```\n```", TextFormat::Markdown),
            vec![("```\n```".to_string(), false)]
        );
        // Heavy escaping (`&` -> `&amp;`, 5x bytes) triggers HTML cap fallback cleanly.
        let escaped_heavy = "&".repeat(3400);
        let chunks = prepare_telegram_chunks(&escaped_heavy, TextFormat::Markdown);
        assert_ne!(chunks.len(), 0);
        assert!(!chunks[0].1, "expected plain fallback when HTML > 16 KiB");
    }

    #[test]
    fn split_and_inline_edge_cases_and_anchor_plain_text() {
        let emoji_chunks = split_telegram_chunks(&"🤖".repeat(3000), MAX_TELEGRAM_CHARS);
        assert_eq!(emoji_chunks.len(), 2);
        assert!(
            emoji_chunks
                .iter()
                .all(|c| rb_core::media::utf16_len(c) <= MAX_TELEGRAM_CHARS)
        );

        let path = format!(
            "{} {} {}",
            "[".repeat(4000),
            "** ".repeat(4000),
            "*a ".repeat(4000)
        );
        assert_ne!(markdown_to_telegram_html(&path), "");

        assert_eq!(
            markdown_to_telegram_html("**Run `cargo *test*` now**"),
            "<b>Run <code>cargo *test*</code> now</b>"
        );
        assert_eq!(
            markdown_to_telegram_html("````markdown\n```rust\nlet x = 1;\n```\n````"),
            "<pre><code class=\"language-markdown\">```rust\nlet x = 1;\n```</code></pre>"
        );
        assert_eq!(
            markdown_to_telegram_html("*a ***b*** c*"),
            "<i>a <b><i>b</i></b> c</i>"
        );
        assert_eq!(
            telegram_html_to_plain(
                r#"Check <a href="https://example.com/search?a=1&amp;b=2">Search &amp; Docs</a> now"#
            ),
            "Check Search & Docs (https://example.com/search?a=1&b=2) now"
        );
        assert_eq!(
            telegram_html_to_plain(r#"<a href="https://example.com"></a>"#),
            "https://example.com"
        );
    }

    #[test]
    fn telegram_visible_utf16_excludes_href_urls_and_strips_table_md() {
        let table = "| **Name** | Info |\n| - | - |\n| `foo` | bar |";
        let html = markdown_to_telegram_html(table);
        assert!(html.contains("<pre>"));
        assert!(!html.contains("**Name**"));
        assert!(html.contains("Name"));

        let link_heavy = (0..40)
            .map(|i| {
                format!(
                    "[item{i}](https://example.com/very/long/path/{})",
                    "x".repeat(120)
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        let chunks = prepare_telegram_chunks(&link_heavy, TextFormat::Markdown);
        assert_ne!(chunks.len(), 0);
        assert!(chunks.iter().all(|(_, is_html)| *is_html));
    }
}
