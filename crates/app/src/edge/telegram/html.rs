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
        out.push_str(&s[last..idx]);
        out.push_str(repl);
        last = idx + 1;
    }
    out.push_str(&s[last..]);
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
    let mut fence_lang = String::new();
    let mut code_buf = String::new();
    let mut in_quote = false;
    let mut quote_buf = String::new();

    for line in normalized.split('\n') {
        if !in_fence {
            if let Some(lang) = parse_fence_open(line) {
                flush_blockquote(&mut out, &mut in_quote, &mut quote_buf);
                in_fence = true;
                fence_lang = lang.to_string();
                code_buf.clear();
                continue;
            }
            if let Some(qline) = parse_blockquote_line(line) {
                in_quote = true;
                if !quote_buf.is_empty() {
                    quote_buf.push('\n');
                }
                quote_buf.push_str(&render_inline_markdown(qline, true));
                continue;
            }
            flush_blockquote(&mut out, &mut in_quote, &mut quote_buf);
            if !out.is_empty() {
                out.push('\n');
            }
            if let Some(heading) = parse_atx_heading(line) {
                out.push_str("<b>");
                out.push_str(&render_inline_markdown(heading, true));
                out.push_str("</b>");
            } else {
                out.push_str(&render_inline_markdown(line, true));
            }
            continue;
        }

        if is_fence_close(line) {
            if !out.is_empty() {
                out.push('\n');
            }
            write_code_block(&mut out, &fence_lang, &code_buf);
            in_fence = false;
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
    let trimmed = trim_up_to_3_spaces(line);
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

fn trim_up_to_3_spaces(s: &str) -> &str {
    let spaces = s.bytes().take(3).take_while(|&b| b == b' ').count();
    &s[spaces..]
}

fn parse_fence_open(line: &str) -> Option<&str> {
    let rest = trim_up_to_3_spaces(line).strip_prefix("```")?.trim();
    if rest.contains('`') {
        return None;
    }
    if rest
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '+' | '.'))
    {
        Some(rest)
    } else {
        None
    }
}

fn is_fence_close(line: &str) -> bool {
    let Some(rest) = trim_up_to_3_spaces(line).strip_prefix("```") else {
        return false;
    };
    rest.bytes().all(|b| matches!(b, b'`' | b' ' | b'\t'))
}

fn parse_atx_heading(line: &str) -> Option<&str> {
    let trimmed = trim_up_to_3_spaces(line);
    let hashes = trimmed.bytes().take(7).take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let after = &trimmed[hashes..];
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let body = after.trim();
    (!body.is_empty()).then_some(body)
}

fn render_inline_markdown(s: &str, allow_links: bool) -> String {
    let mut b = String::with_capacity(s.len());
    let mut i = 0;
    let bytes = s.as_bytes();

    while i < bytes.len() {
        match bytes[i] {
            b'`' => {
                if let Some(rel_close) = s[i + 1..].find('`') {
                    let end = i + 1 + rel_close;
                    b.push_str("<code>");
                    b.push_str(&escape_html(&s[i + 1..end]));
                    b.push_str("</code>");
                    i = end + 1;
                    continue;
                }
                b.push('`');
                i += 1;
            }
            b'[' => {
                if allow_links && let Some((label, href, next)) = parse_inline_link(s, i) {
                    let _ = write!(
                        b,
                        "<a href=\"{}\">{}</a>",
                        escape_attr(href),
                        render_inline_markdown(label, false)
                    );
                    i = next;
                    continue;
                }
                b.push('[');
                i += 1;
            }
            b'*' => {
                if s[i..].starts_with("***")
                    && let Some((inner, next)) = find_delimited_span(s, i, "***")
                {
                    b.push_str("<b><i>");
                    b.push_str(&render_inline_markdown(inner, allow_links));
                    b.push_str("</i></b>");
                    i = next;
                    continue;
                }
                if s[i..].starts_with("**") {
                    if let Some((inner, next)) = find_delimited_span(s, i, "**") {
                        b.push_str("<b>");
                        b.push_str(&render_inline_markdown(inner, allow_links));
                        b.push_str("</b>");
                        i = next;
                        continue;
                    }
                    b.push_str("**");
                    i += 2;
                    continue;
                }
                if let Some((inner, next)) = find_single_star_span(s, i) {
                    b.push_str("<i>");
                    b.push_str(&render_inline_markdown(inner, allow_links));
                    b.push_str("</i>");
                    i = next;
                    continue;
                }
                b.push('*');
                i += 1;
            }
            b'~' => {
                if s[i..].starts_with("~~") {
                    if let Some((inner, next)) = find_delimited_span(s, i, "~~") {
                        b.push_str("<s>");
                        b.push_str(&render_inline_markdown(inner, allow_links));
                        b.push_str("</s>");
                        i = next;
                        continue;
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
                let ch = s[i..].chars().next().unwrap_or(' ');
                b.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    b
}

fn parse_inline_link(s: &str, start: usize) -> Option<(&str, &str, usize)> {
    let bytes = s.as_bytes();
    let mut depth = 1usize;
    let mut close_bracket = None;
    for (idx, &b) in bytes.iter().enumerate().skip(start + 1) {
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

    let mut paren_depth = 1usize;
    let mut close_paren = None;
    for (rel, ch) in s[close_bracket + 2..].char_indices() {
        match ch {
            '(' => paren_depth += 1,
            ')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    close_paren = Some(close_bracket + 2 + rel);
                    break;
                }
            }
            c if c.is_whitespace() => return None,
            _ => {}
        }
    }
    let close_paren = close_paren?;
    let label = &s[start + 1..close_bracket];
    let href = &s[close_bracket + 2..close_paren];
    if label.is_empty() || (!href.starts_with("http://") && !href.starts_with("https://")) {
        return None;
    }
    Some((label, href, close_paren + 1))
}

fn find_delimited_span<'a>(s: &'a str, start: usize, delim: &str) -> Option<(&'a str, usize)> {
    let body_start = start + delim.len();
    let rest = &s[body_start..];
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut offset = 0usize;
    while let Some(rel) = rest[offset..].find(delim) {
        let end = body_start + offset + rel;
        let inner = &s[body_start..end];
        if !inner.is_empty() && !inner.ends_with(char::is_whitespace) && !inner.contains('`') {
            return Some((inner, end + delim.len()));
        }
        offset += rel + delim.len();
    }
    None
}

fn find_single_star_span(s: &str, start: usize) -> Option<(&str, usize)> {
    let body_start = start + 1;
    let rest = &s[body_start..];
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = body_start;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            return None;
        }
        if bytes[i] == b'*' {
            if bytes.get(i + 1) == Some(&b'*') {
                i += 2;
                continue;
            }
            let inner = &s[body_start..i];
            if !inner.is_empty() && !inner.ends_with(char::is_whitespace) {
                return Some((inner, i + 1));
            }
            return None;
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        i += ch.len_utf8();
    }
    None
}

/// Splits `text` into Telegram-safe chunks of at most `max_chars` Unicode scalar values,
/// closing and re-opening fenced Markdown code blocks cleanly across chunk boundaries.
pub fn split_telegram_chunks(text: &str, max_chars: usize) -> Vec<String> {
    const CLOSE_MARKER: &str = "\n```";
    if text.trim().is_empty() {
        return Vec::new();
    }
    let limit = if max_chars == 0 {
        MAX_TELEGRAM_CHARS
    } else {
        max_chars
    };
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut rem = text;
    while rem.chars().count() > limit {
        let (mut split_at, mut chunk) = split_chunk_bounds(rem, limit);
        let (mut in_fence, mut fence_lang) = fence_state_at_end(chunk);
        let mut open_marker = format!("```{fence_lang}\n");
        let mut can_wrap = in_fence && limit > open_marker.chars().count() + 4;
        if can_wrap && chunk.chars().count() + 4 > limit && limit > 4 {
            (split_at, chunk) = split_chunk_bounds(rem, limit - 4);
            (in_fence, fence_lang) = fence_state_at_end(chunk);
            open_marker = format!("```{fence_lang}\n");
            can_wrap = in_fence && limit > open_marker.chars().count() + 4;
        }

        if can_wrap {
            if !chunk.is_empty() {
                chunks.push(format!("{chunk}{CLOSE_MARKER}"));
            }
            let mut after = rem[split_at..].trim_start_matches(['\r', '\n']);
            if let Some(nl) = after.find('\n') {
                if is_fence_close(&after[..nl]) {
                    after = after[nl + 1..].trim_start();
                    in_fence = false;
                }
            } else if is_fence_close(after) {
                after = "";
                in_fence = false;
            }
            if in_fence && !after.trim().is_empty() {
                let combined = format!("{open_marker}{after}");
                if combined.chars().count() <= limit {
                    chunks.push(combined);
                    return chunks;
                }
                // Fall back to un-wrapped remainder if recursion needs allocation.
                chunks.extend(split_telegram_chunks(&combined, limit));
                return chunks;
            }
            rem = after;
            continue;
        }

        if !chunk.is_empty() {
            chunks.push(chunk.to_string());
        }
        rem = rem[split_at..].trim_start();
    }

    if !rem.trim().is_empty() {
        chunks.push(rem.to_string());
    }
    chunks
}

fn split_chunk_bounds(rem: &str, budget: usize) -> (usize, &str) {
    let byte_cut = char_byte_offset(rem, budget);
    let half_cut = char_byte_offset(rem, (budget / 2).max(1));
    let window = &rem[..byte_cut];

    let mut split_at = byte_cut;
    if let Some(idx) = window.rfind("\n\n")
        && idx >= half_cut
    {
        split_at = idx + 2;
    } else if let Some(idx) = window.rfind('\n')
        && idx >= half_cut
    {
        split_at = idx + 1;
    } else if let Some((idx, ch)) = window.char_indices().rfind(|&(_, c)| c.is_whitespace())
        && idx >= half_cut
    {
        split_at = idx + ch.len_utf8();
    }

    (split_at, rem[..split_at].trim_end())
}

fn char_byte_offset(s: &str, max_chars: usize) -> usize {
    if max_chars == 0 {
        return 0;
    }
    s.char_indices()
        .nth(max_chars)
        .map_or(s.len(), |(idx, _)| idx)
}

fn fence_state_at_end(s: &str) -> (bool, String) {
    let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
    let mut in_fence = false;
    let mut lang = String::new();
    for line in normalized.split('\n') {
        if !in_fence {
            if let Some(l) = parse_fence_open(line) {
                in_fence = true;
                lang = l.to_string();
            }
        } else if is_fence_close(line) {
            in_fence = false;
            lang.clear();
        }
    }
    (in_fence, lang)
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
    }

    #[test]
    fn split_telegram_chunks_respects_unicode_char_budget() {
        let body = "你好世界".repeat(1500); // 6000 CJK chars (18000 bytes)
        let chunks = split_telegram_chunks(&body, MAX_TELEGRAM_CHARS);
        assert!(chunks.len() >= 2);
        for c in chunks {
            assert!(c.chars().count() <= MAX_TELEGRAM_CHARS);
        }
    }
}
