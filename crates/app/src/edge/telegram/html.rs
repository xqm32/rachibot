//! Telegram Markdown -> HTML converter & Unicode-scalar-aware 4096-char message splitter.

use std::fmt::Write as _;

/// Telegram Bot API `sendMessage` / `editMessageText` limit in Unicode scalar values.
pub const MAX_TELEGRAM_CHARS: usize = 4096;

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
    let mut last = 0;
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

/// Converts common Markdown (fenced code blocks, inline code, ATX headings, links, bold,
/// strikethrough, and asterisk italics) into Telegram Bot API HTML.
///
/// Underscores (`snake_case`) are preserved literally to avoid mangling code identifiers.
pub fn markdown_to_telegram_html(s: &str) -> String {
    let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len() + normalized.len() / 8);

    let mut in_fence = false;
    let mut fence_ticks = 0usize;
    let mut fence_lang = String::new();
    let mut code_buf = String::new();
    let mut in_quote = false;
    let mut quote_buf = String::new();

    for line in normalized.split('\n') {
        if !in_fence {
            if let Some((ticks, lang)) = crate::edge::common::parse_fence_open(line) {
                flush_blockquote(&mut out, &mut in_quote, &mut quote_buf);
                in_fence = true;
                fence_ticks = ticks;
                fence_lang = lang.to_string();
                code_buf.clear();
                continue;
            }
            if let Some(qline) = parse_blockquote_line(line) {
                in_quote = true;
                if !quote_buf.is_empty() {
                    quote_buf.push('\n');
                }
                quote_buf.push_str(&render_inline_markdown(qline, true, 0));
                continue;
            }
            flush_blockquote(&mut out, &mut in_quote, &mut quote_buf);
            if !out.is_empty() {
                out.push('\n');
            }
            if let Some(heading) = parse_atx_heading(line) {
                out.push_str("<b>");
                out.push_str(&render_inline_markdown(heading, true, 0));
                out.push_str("</b>");
            } else {
                out.push_str(&render_inline_markdown(line, true, 0));
            }
            continue;
        }

        if crate::edge::common::is_fence_close(line, fence_ticks) {
            if !out.is_empty() {
                out.push('\n');
            }
            write_code_block(&mut out, &fence_lang, &code_buf);
            in_fence = false;
            fence_ticks = 0;
            fence_lang.clear();
            code_buf.clear();
            continue;
        }
        if !code_buf.is_empty() {
            code_buf.push('\n');
        }
        code_buf.push_str(line);
    }

    flush_blockquote(&mut out, &mut in_quote, &mut quote_buf);
    if in_fence {
        if !out.is_empty() {
            out.push('\n');
        }
        write_code_block(&mut out, &fence_lang, &code_buf);
    }
    out
}

fn parse_blockquote_line(line: &str) -> Option<&str> {
    let trimmed = crate::edge::common::trim_up_to_3_spaces(line);
    let rest = trimmed.strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

fn flush_blockquote(out: &mut String, in_quote: &mut bool, quote_buf: &mut String) {
    if !*in_quote {
        return;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str("<blockquote>");
    out.push_str(quote_buf);
    out.push_str("</blockquote>");
    quote_buf.clear();
    *in_quote = false;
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

fn parse_atx_heading(line: &str) -> Option<&str> {
    let trimmed = crate::edge::common::trim_up_to_3_spaces(line);
    let hashes = trimmed.bytes().take(7).take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let after = trimmed.get(hashes..).unwrap_or("");
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let body = after.trim();
    (!body.is_empty()).then_some(body)
}

const MAX_INLINE_MD_DEPTH: usize = 16;
const MAX_LINK_LABEL_BYTES: usize = 256;
const MAX_LINK_HREF_BYTES: usize = 2048;

enum SpanScan<'a> {
    Matched(&'a str, usize),
    WhitespaceStart,
    DeadUntil(usize),
}

fn find_inline_code_span(s: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'`') {
        return None;
    }
    let tick_len = bytes
        .get(start..)?
        .iter()
        .take_while(|&&b| b == b'`')
        .count();
    let body_start = start + tick_len;
    let mut pos = body_start;
    while pos < bytes.len() {
        if bytes[pos] == b'`' {
            let run_len = bytes.get(pos..)?.iter().take_while(|&&b| b == b'`').count();
            if run_len == tick_len {
                let mut inner = s.get(body_start..pos).unwrap_or("");
                if inner.len() >= 2
                    && inner.starts_with(' ')
                    && inner.ends_with(' ')
                    && inner.bytes().any(|b| b != b' ')
                {
                    inner = inner.get(1..inner.len() - 1).unwrap_or(inner);
                }
                return Some((inner, pos + tick_len));
            }
            pos += run_len;
            continue;
        }
        pos += s.get(pos..)?.chars().next()?.len_utf8();
    }
    None
}

fn render_inline_markdown(s: &str, allow_links: bool, depth: usize) -> String {
    if depth >= MAX_INLINE_MD_DEPTH {
        return escape_html(s);
    }
    let mut b = String::with_capacity(s.len());
    let mut i = 0;
    let bytes = s.as_bytes();
    let mut dead_ticks_mask = 0u64;
    let mut triple_dead_until = 0usize;
    let mut double_dead_until = 0usize;
    let mut tilde_dead_until = 0usize;
    let mut single_dead_until = 0usize;

    while i < bytes.len() {
        let rest = s.get(i..).unwrap_or("");
        match bytes[i] {
            b'`' => {
                let tick_len = bytes
                    .get(i..)
                    .map_or(1, |tail| tail.iter().take_while(|&&ch| ch == b'`').count());
                let is_dead = tick_len <= 64 && (dead_ticks_mask & (1u64 << (tick_len - 1))) != 0;
                if !is_dead {
                    if let Some((inner, next)) = find_inline_code_span(s, i) {
                        b.push_str("<code>");
                        b.push_str(&escape_html(inner));
                        b.push_str("</code>");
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
            b'[' => {
                if allow_links && let Some((label, href, next)) = parse_inline_link(s, i) {
                    let _ = write!(
                        b,
                        "<a href=\"{}\">{}</a>",
                        escape_attr(href),
                        render_inline_markdown(label, false, depth + 1)
                    );
                    i = next;
                    continue;
                }
                b.push('[');
                i += 1;
            }
            b'*' => {
                if rest.starts_with("***") && i >= triple_dead_until {
                    match find_delimited_span(s, i, "***") {
                        SpanScan::Matched(inner, next) => {
                            b.push_str("<b><i>");
                            b.push_str(&render_inline_markdown(inner, allow_links, depth + 1));
                            b.push_str("</i></b>");
                            i = next;
                            continue;
                        }
                        SpanScan::DeadUntil(until) => triple_dead_until = until,
                        SpanScan::WhitespaceStart => {}
                    }
                }
                if rest.starts_with("**") {
                    if i >= double_dead_until {
                        match find_delimited_span(s, i, "**") {
                            SpanScan::Matched(inner, next) => {
                                b.push_str("<b>");
                                b.push_str(&render_inline_markdown(inner, allow_links, depth + 1));
                                b.push_str("</b>");
                                i = next;
                                continue;
                            }
                            SpanScan::DeadUntil(until) => double_dead_until = until,
                            SpanScan::WhitespaceStart => {}
                        }
                    }
                    b.push_str("**");
                    i += 2;
                    continue;
                }
                if i >= single_dead_until {
                    match find_single_star_span(s, i) {
                        SpanScan::Matched(inner, next) => {
                            b.push_str("<i>");
                            b.push_str(&render_inline_markdown(inner, allow_links, depth + 1));
                            b.push_str("</i>");
                            i = next;
                            continue;
                        }
                        SpanScan::DeadUntil(until) => single_dead_until = until,
                        SpanScan::WhitespaceStart => {}
                    }
                }
                b.push('*');
                i += 1;
            }
            b'~' => {
                if rest.starts_with("~~") {
                    if i >= tilde_dead_until {
                        match find_delimited_span(s, i, "~~") {
                            SpanScan::Matched(inner, next) => {
                                b.push_str("<s>");
                                b.push_str(&render_inline_markdown(inner, allow_links, depth + 1));
                                b.push_str("</s>");
                                i = next;
                                continue;
                            }
                            SpanScan::DeadUntil(until) => tilde_dead_until = until,
                            SpanScan::WhitespaceStart => {}
                        }
                    }
                    b.push_str("~~");
                    i += 2;
                    continue;
                }
                b.push('~');
                i += 1;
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

fn parse_inline_link(s: &str, start: usize) -> Option<(&str, &str, usize)> {
    let bytes = s.as_bytes();
    let label_limit = bytes.len().min(start + 1 + MAX_LINK_LABEL_BYTES);
    let mut depth = 1usize;
    let mut close_bracket = None;
    for (idx, &b) in bytes[..label_limit].iter().enumerate().skip(start + 1) {
        if b == b'\n' {
            return None;
        }
        if b == b'[' {
            depth += 1;
        } else if b == b']' {
            depth -= 1;
            if depth == 0 {
                close_bracket = Some(idx);
                break;
            }
        }
    }
    let close_bracket = close_bracket?;
    if bytes.get(close_bracket + 1).is_none_or(|&b| b != b'(') {
        return None;
    }

    let href_start = close_bracket + 2;
    let mut paren_depth = 1usize;
    let mut close_paren = None;
    for (rel, ch) in s.get(href_start..).unwrap_or("").char_indices() {
        if rel >= MAX_LINK_HREF_BYTES {
            return None;
        }
        match ch {
            '(' => paren_depth += 1,
            ')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    close_paren = Some(href_start + rel);
                    break;
                }
            }
            c if c.is_whitespace() => return None,
            _ => {}
        }
    }
    let close_paren = close_paren?;
    let label = s.get(start + 1..close_bracket).unwrap_or("");
    let href = s.get(href_start..close_paren).unwrap_or("");
    if label.is_empty() || (!href.starts_with("http://") && !href.starts_with("https://")) {
        return None;
    }
    Some((label, href, close_paren + 1))
}

fn find_delimited_span<'a>(s: &'a str, start: usize, delim: &str) -> SpanScan<'a> {
    let body_start = start + delim.len();
    let rest = s.get(body_start..).unwrap_or("");
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        return SpanScan::WhitespaceStart;
    }
    let bytes = s.as_bytes();
    let mut pos = body_start;
    let mut unmatched_single_star = false;
    let mut inner_triple = 0usize;
    while pos < bytes.len() {
        if bytes[pos] == b'`' {
            if let Some((_, next)) = find_inline_code_span(s, pos) {
                pos = next;
                continue;
            }
            let ticks = bytes
                .get(pos..)
                .map_or(1, |tail| tail.iter().take_while(|&&ch| ch == b'`').count());
            pos += ticks;
            continue;
        }
        let tail = s.get(pos..).unwrap_or("");
        if delim == "**" && bytes[pos] == b'*' {
            let run = bytes
                .get(pos..)
                .map_or(1, |b| b.iter().take_while(|&&ch| ch == b'*').count());
            let before_inner = s.get(body_start..pos).unwrap_or("");
            let after_run = s.get(pos + run..).unwrap_or("");
            match run {
                1 => {
                    if !unmatched_single_star {
                        if !after_run.is_empty() && !after_run.starts_with(char::is_whitespace) {
                            unmatched_single_star = true;
                        }
                    } else if !before_inner.ends_with(char::is_whitespace) {
                        unmatched_single_star = false;
                    }
                    pos += 1;
                    continue;
                }
                2 => {
                    if !before_inner.is_empty() && !before_inner.ends_with(char::is_whitespace) {
                        return SpanScan::Matched(before_inner, pos + 2);
                    }
                    pos += 2;
                    continue;
                }
                3 => {
                    if inner_triple > 0 && !before_inner.ends_with(char::is_whitespace) {
                        inner_triple -= 1;
                        pos += 3;
                        continue;
                    }
                    if unmatched_single_star
                        && !before_inner.is_empty()
                        && !before_inner.ends_with(char::is_whitespace)
                    {
                        return SpanScan::Matched(
                            s.get(body_start..pos + 1).unwrap_or(""),
                            pos + 3,
                        );
                    }
                    if (before_inner.is_empty() || before_inner.ends_with(char::is_whitespace))
                        && !after_run.is_empty()
                        && !after_run.starts_with(char::is_whitespace)
                    {
                        inner_triple += 1;
                        pos += 3;
                        continue;
                    }
                    if !before_inner.is_empty() && !before_inner.ends_with(char::is_whitespace) {
                        return SpanScan::Matched(before_inner, pos + 2);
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
        let step = tail.chars().next().map_or(1, char::len_utf8);
        pos += step;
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
    let mut in_inner_bold = false;
    let mut inner_triple = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            if let Some((_, next)) = find_inline_code_span(s, i) {
                i = next;
                continue;
            }
            let ticks = bytes
                .get(i..)
                .map_or(1, |tail| tail.iter().take_while(|&&ch| ch == b'`').count());
            i += ticks;
            continue;
        }
        if bytes[i] == b'*' {
            let run = bytes
                .get(i..)
                .map_or(1, |b| b.iter().take_while(|&&ch| ch == b'*').count());
            let inner = s.get(body_start..i).unwrap_or("");
            let after_run = s.get(i + run..).unwrap_or("");
            match run {
                1 => {
                    if !inner.is_empty() && !inner.ends_with(char::is_whitespace) {
                        return SpanScan::Matched(inner, i + 1);
                    }
                    return SpanScan::DeadUntil(i);
                }
                2 => {
                    if !in_inner_bold {
                        if !after_run.is_empty() && !after_run.starts_with(char::is_whitespace) {
                            in_inner_bold = true;
                        }
                    } else if !inner.ends_with(char::is_whitespace) {
                        in_inner_bold = false;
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
                    if in_inner_bold && !inner.ends_with(char::is_whitespace) {
                        return SpanScan::Matched(s.get(body_start..i + 2).unwrap_or(""), i + 3);
                    }
                    if !after_run.is_empty() && !after_run.starts_with(char::is_whitespace) {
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
        let ch = s.get(i..).and_then(|t| t.chars().next()).unwrap_or(' ');
        i += ch.len_utf8();
    }
    SpanScan::DeadUntil(s.len())
}

fn unescape_html_entity(s: &str) -> Option<(char, usize)> {
    if s.starts_with("&lt;") {
        Some(('<', 4))
    } else if s.starts_with("&gt;") {
        Some(('>', 4))
    } else if s.starts_with("&quot;") {
        Some(('"', 6))
    } else if s.starts_with("&amp;") {
        Some(('&', 5))
    } else {
        None
    }
}

fn unescape_html_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = s.get(i..).unwrap_or("");
        if bytes[i] == b'&'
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
    let mut i = 2;
    while i + 5 < tag.len() {
        let prev_is_ws = tag
            .get(..i)
            .and_then(|s| s.chars().next_back())
            .is_some_and(char::is_whitespace);
        let rest = tag.get(i..).unwrap_or("");
        if prev_is_ws
            && rest
                .get(..4)
                .is_some_and(|k| k.eq_ignore_ascii_case("href"))
            && rest.as_bytes().get(4) == Some(&b'=')
            && let Some(&quote) = rest.as_bytes().get(5)
            && (quote == b'"' || quote == b'\'')
        {
            let val_start = i + 6;
            if let Some(after_q) = tag.get(val_start..)
                && let Some(end_rel) = after_q.find(char::from(quote))
            {
                return Some(unescape_html_entities(after_q.get(..end_rel).unwrap_or("")));
            }
        }
        let ch = rest.chars().next().unwrap_or(' ');
        i += ch.len_utf8();
    }
    None
}

/// Converts Telegram Bot API HTML subset back into readable plain text for plaintext fallbacks.
pub fn telegram_html_to_plain(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0;
    let mut active_anchor: Option<(usize, String)> = None;
    while i < bytes.len() {
        let rest = html.get(i..).unwrap_or("");
        if bytes[i] == b'&'
            && let Some((ch, len)) = unescape_html_entity(rest)
        {
            out.push(ch);
            i += len;
            continue;
        }
        if bytes[i] == b'<'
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
                        out.push_str(" (");
                        out.push_str(&href);
                        out.push(')');
                    }
                }
            } else if tag.starts_with("<a ") {
                let inner = tag.strip_suffix('>').unwrap_or(tag);
                let href = extract_anchor_href(inner).unwrap_or_default();
                active_anchor = Some((out.len(), href));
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

/// Returns `true` when `html` contains at least one non-whitespace visible character after stripping tags.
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
        "</blockquote>",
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

/// Splits `text` into Telegram-safe chunks of at most `max_utf16` UTF-16 code units,
/// closing and re-opening fenced Markdown code blocks cleanly across chunk boundaries.
pub fn split_telegram_chunks(text: &str, max_utf16: usize) -> Vec<String> {
    let limit = if max_utf16 == 0 {
        MAX_TELEGRAM_CHARS
    } else {
        max_utf16
    };
    crate::edge::common::split_fenced_chunks_utf16(text, limit)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn markdown_converts_code_links_bold_and_preserves_snake_case() {
        let md = "## Title\n> Quoted **note**\n> second line\nLook at `foo_bar` and **bold** + *italic* + ~~del~~ + snake_case_var\n[link](https://example.com/a?x=1&y=2)\n```rust\nlet x = a < b;\n```";
        let html = markdown_to_telegram_html(md);
        assert!(html.contains("<b>Title</b>"));
        assert!(html.contains("<blockquote>Quoted <b>note</b>\nsecond line</blockquote>"));
        assert!(html.contains("<code>foo_bar</code>"));
        assert!(html.contains("<b>bold</b>"));
        assert!(html.contains("<i>italic</i>"));
        assert!(html.contains("<s>del</s>"));
        assert!(html.contains("snake_case_var"));
        assert!(html.contains("<a href=\"https://example.com/a?x=1&amp;y=2\">link</a>"));
        assert!(html.contains("<pre><code class=\"language-rust\">let x = a &lt; b;</code></pre>"));
        assert_eq!(
            telegram_html_to_plain(&html),
            "Title\nQuoted boldnote\nsecond line\nLook at foo_bar and bold + italic + del + snake_case_var\nlink (https://example.com/a?x=1&y=2)\nlet x = a < b;"
                .replace("boldnote", "note")
        );
    }

    #[test]
    fn split_telegram_chunks_respects_unicode_char_budget() {
        let body = "你好世界".repeat(1500); // 6000 CJK chars (18000 bytes)
        let chunks = split_telegram_chunks(&body, MAX_TELEGRAM_CHARS);
        assert!(chunks.len() >= 2);
        for c in chunks {
            assert!(rb_core::media::utf16_len(&c) <= MAX_TELEGRAM_CHARS);
        }

        let emoji_body = "🤖".repeat(3000); // 6000 UTF-16 units (> 4096 Telegram cap)
        let emoji_chunks = split_telegram_chunks(&emoji_body, MAX_TELEGRAM_CHARS);
        assert_eq!(emoji_chunks.len(), 2);
        for c in emoji_chunks {
            assert!(rb_core::media::utf16_len(&c) <= MAX_TELEGRAM_CHARS);
        }
    }

    #[test]
    fn inline_markdown_handles_pathological_unmatched_and_deeply_nested_inputs() {
        let deep = format!("{}text{}", "***".repeat(64), "***".repeat(64));
        let rendered_deep = markdown_to_telegram_html(&deep);
        assert!(rendered_deep.contains("text"));

        let pathological = format!(
            "{} {} {} {}",
            "[".repeat(5000),
            "** ".repeat(5000),
            "*a ".repeat(5000),
            "~~b ".repeat(5000)
        );
        let rendered = markdown_to_telegram_html(&pathological);
        assert_ne!(rendered, "");
    }

    #[test]
    fn split_telegram_chunks_preserves_indentation_inside_fences() {
        let mut big = String::from("```python\n");
        for i in 0..400 {
            let _ = writeln!(big, "    item_{i} = {i}");
        }
        big.push_str("```");
        let chunks = split_telegram_chunks(&big, 512);
        assert!(chunks.len() >= 2);
        assert!(chunks[1].starts_with("```python\n    item_"));
    }

    #[test]
    fn inline_code_spans_work_inside_bold_italic_and_multi_backtick_fences() {
        assert_eq!(
            markdown_to_telegram_html("**Run `cargo test` now**"),
            "<b>Run <code>cargo test</code> now</b>"
        );
        assert_eq!(
            markdown_to_telegram_html("**Run `cargo *test*` now**"),
            "<b>Run <code>cargo *test*</code> now</b>"
        );
        assert_eq!(
            markdown_to_telegram_html("*Use `a*b` here*"),
            "<i>Use <code>a*b</code> here</i>"
        );
        assert_eq!(
            markdown_to_telegram_html("**Use `` `cargo test` `` now**"),
            "<b>Use <code>`cargo test`</code> now</b>"
        );
        assert_eq!(
            markdown_to_telegram_html("**Use ``cargo `test` `` now**"),
            "<b>Use <code>cargo `test` </code> now</b>"
        );
        assert_eq!(
            markdown_to_telegram_html("```c#\nConsole.WriteLine(1);\n```"),
            "<pre><code class=\"language-c#\">Console.WriteLine(1);</code></pre>"
        );
        assert_eq!(
            markdown_to_telegram_html("```rust,no_run title=\"a.rs\"\nfn main() {}\n```"),
            "<pre><code class=\"language-rust,no_run\">fn main() {}</code></pre>"
        );
        assert_eq!(
            markdown_to_telegram_html("````markdown\n```rust\nlet x = 1;\n```\n````"),
            "<pre><code class=\"language-markdown\">```rust\nlet x = 1;\n```</code></pre>"
        );
        assert_eq!(
            markdown_to_telegram_html("**Note: *important***"),
            "<b>Note: <i>important</i></b>"
        );
        assert_eq!(
            markdown_to_telegram_html("*a ***b*** c*"),
            "<i>a <b><i>b</i></b> c</i>"
        );
        assert_eq!(
            markdown_to_telegram_html("**a ***b*** c**"),
            "<b>a <b><i>b</i></b> c</b>"
        );
        assert_eq!(
            markdown_to_telegram_html("*hello **world***"),
            "<i>hello <b>world</b></i>"
        );
        assert_eq!(
            markdown_to_telegram_html("**a *b* c**"),
            "<b>a <i>b</i> c</b>"
        );
    }

    #[test]
    fn telegram_html_to_plain_preserves_anchor_urls_cleanly() {
        assert_eq!(
            telegram_html_to_plain(
                r#"Check <a href="https://example.com/search?a=1&amp;b=2">Search &amp; Docs</a> now"#
            ),
            "Check Search & Docs (https://example.com/search?a=1&b=2) now"
        );
        assert_eq!(
            telegram_html_to_plain(
                r#"<a href="https://example.com/path?x=1&amp;y=2">https://example.com/path?x=1&amp;y=2</a>"#
            ),
            "https://example.com/path?x=1&y=2"
        );
        assert_eq!(
            telegram_html_to_plain(r#"<a href="https://example.com"></a>"#),
            "https://example.com"
        );
    }
}
