//! Multi-surface output formatters for QQ plain text, Telegram HTML, and Discord Markdown.

pub mod discord;
pub mod qq;
pub mod table;
pub mod telegram;

use crate::common::trim_up_to_3_spaces;

pub(crate) const HR_LINE: &str = "────────";

/// Appends `'\n'` when `out` is non-empty.
pub(crate) fn push_nl(out: &mut String) {
    if !out.is_empty() {
        out.push('\n');
    }
}

/// Strips inline Markdown formatting from every header and cell of `tbl`.
pub(crate) fn strip_table_inline_md(tbl: &table::PipeTable) -> table::PipeTable {
    table::PipeTable {
        headers: tbl.headers.iter().map(|c| qq::strip_inline_md(c)).collect(),
        rows: tbl
            .rows
            .iter()
            .map(|r| r.iter().map(|c| qq::strip_inline_md(c)).collect())
            .collect(),
    }
}

/// Parses an ATX Markdown heading (`#`..`######`), returning `(level, body)`.
pub(crate) fn parse_atx_heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = trim_up_to_3_spaces(line);
    let hashes = trimmed.bytes().take(7).take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let after = trimmed.get(hashes..)?;
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let trimmed_after = after.trim();
    let stripped_hashes = trimmed_after.trim_end_matches('#');
    let body = if stripped_hashes.is_empty() {
        ""
    } else if stripped_hashes.len() < trimmed_after.len() && stripped_hashes.ends_with([' ', '\t'])
    {
        stripped_hashes.trim_end()
    } else {
        trimmed_after
    };
    (!body.is_empty()).then_some((hashes, body))
}

/// Reports whether `line` is a Markdown thematic break (`---`, `***`, `___`).
pub(crate) fn is_hr_line(line: &str) -> bool {
    let trimmed = trim_up_to_3_spaces(line).trim_end();
    let Some(marker) = trimmed.bytes().next() else {
        return false;
    };
    if !matches!(marker, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0usize;
    for b in trimmed.bytes() {
        if b == marker {
            count += 1;
        } else if !matches!(b, b' ' | b'\t') {
            return false;
        }
    }
    count >= 3
}

/// Strips a Markdown blockquote prefix (`> ` or `>`).
pub(crate) fn parse_blockquote_line(line: &str) -> Option<&str> {
    let rest = trim_up_to_3_spaces(line).strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

/// Converts a leading unordered list marker (`- `, `* `, `+ `) into `(indent, item_body)`.
pub(crate) fn parse_unordered_bullet(line: &str) -> Option<(&str, &str)> {
    let indent_len = line.bytes().take_while(|&b| b == b' ').count();
    if indent_len > 8 {
        return None;
    }
    let indent = line.get(..indent_len)?;
    let rest = line.get(indent_len..)?;
    let after = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))?;
    Some((indent, after))
}

/// Counts `http://` / `https://` URL occurrences in `text` (used to disable multi-link previews).
pub fn count_http_urls(text: &str) -> usize {
    let mut count = 0usize;
    let mut rem = text;
    while let Some(pos) = rem.find("http") {
        let tail = rem.get(pos..).unwrap_or("");
        if tail.starts_with("https://") {
            count += 1;
            rem = tail.get(8..).unwrap_or("");
        } else if tail.starts_with("http://") {
            count += 1;
            rem = tail.get(7..).unwrap_or("");
        } else {
            rem = tail.get(4..).unwrap_or("");
        }
    }
    count
}

/// Parses `[label](url)` or `![alt](url)` starting at byte index `start` (pointing at `[` or `!`).
/// Returns `(label, href, next_byte_idx, is_image)`.
pub(crate) fn parse_inline_link(s: &str, start: usize) -> Option<(&str, &str, usize, bool)> {
    const MAX_LABEL: usize = 256;
    const MAX_HREF: usize = 2048;

    let bytes = s.as_bytes();
    let is_image = bytes.get(start) == Some(&b'!');
    let open = if is_image { start + 1 } else { start };
    if bytes.get(open) != Some(&b'[') {
        return None;
    }
    let limit = bytes.len().min(open + 1 + MAX_LABEL);
    let mut depth = 1usize;
    let mut close_bracket = None;
    for idx in (open + 1)..limit {
        match bytes.get(idx).copied()? {
            b'\n' => return None,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    close_bracket = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let close_bracket = close_bracket?;
    if bytes.get(close_bracket + 1) != Some(&b'(') {
        return None;
    }
    let href_start = close_bracket + 2;
    let mut paren_depth = 1usize;
    let mut close_paren = None;
    for (rel, ch) in s.get(href_start..)?.char_indices() {
        if rel >= MAX_HREF {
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
    let label = s.get(open + 1..close_bracket)?;
    let href = s.get(href_start..close_paren)?;
    if (!is_image && label.is_empty())
        || (!href.starts_with("http://") && !href.starts_with("https://"))
    {
        return None;
    }
    Some((label, href, close_paren + 1, is_image))
}

/// Finds a matching inline backtick code span starting at byte index `start`.
pub(crate) fn find_inline_code_span(s: &str, start: usize) -> Option<(&str, usize)> {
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
        if bytes.get(pos) == Some(&b'`') {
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

pub(crate) enum SpanScan<'a> {
    Matched(&'a str, usize),
    WhitespaceStart,
    DeadUntil(usize),
}

#[derive(Clone, Copy)]
pub(crate) enum InlineStyle {
    Spoiler,
    BoldItalic,
    Bold,
    Italic,
    Strike,
}

pub(crate) trait InlineSink {
    const SUPPORTS_SPOILER: bool;
    const MAX_DEPTH: usize = 16;

    fn write_code(&mut self, inner: &str);
    fn write_link(&mut self, label: &str, href: &str, is_img: bool, depth: usize);
    fn write_styled(&mut self, style: InlineStyle, inner: &str, allow_links: bool, depth: usize);
    fn write_plain_char(&mut self, ch: char);
    fn write_plain_str(&mut self, s: &str);
    fn write_escaped_fallback(&mut self, s: &str);
}

pub(crate) fn scan_inline_markdown<S: InlineSink>(
    s: &str,
    allow_links: bool,
    depth: usize,
    sink: &mut S,
) {
    if depth >= S::MAX_DEPTH {
        sink.write_escaped_fallback(s);
        return;
    }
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
                        sink.write_code(inner);
                        i = next;
                        continue;
                    }
                    if tick_len <= 64 {
                        dead_ticks_mask |= 1u64 << (tick_len - 1);
                    }
                }
                for _ in 0..tick_len {
                    sink.write_plain_char('`');
                }
                i += tick_len;
            }
            b'!' | b'[' => {
                if allow_links && let Some((label, href, next, is_img)) = parse_inline_link(s, i) {
                    sink.write_link(label, href, is_img, depth);
                    i = next;
                    continue;
                }
                sink.write_plain_char(if bytes.get(i) == Some(&b'!') {
                    '!'
                } else {
                    '['
                });
                i += 1;
            }
            b'|' if S::SUPPORTS_SPOILER && rest.starts_with("||") => {
                if i >= dead_spoiler {
                    match find_delimited_span(s, i, "||") {
                        SpanScan::Matched(inner, next) => {
                            sink.write_styled(InlineStyle::Spoiler, inner, allow_links, depth + 1);
                            i = next;
                            continue;
                        }
                        SpanScan::DeadUntil(u) => dead_spoiler = u,
                        SpanScan::WhitespaceStart => {}
                    }
                }
                sink.write_plain_str("||");
                i += 2;
            }
            b'*' => {
                if rest.starts_with("***") && i >= dead_triple {
                    match find_delimited_span(s, i, "***") {
                        SpanScan::Matched(inner, next) => {
                            sink.write_styled(
                                InlineStyle::BoldItalic,
                                inner,
                                allow_links,
                                depth + 1,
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
                                sink.write_styled(InlineStyle::Bold, inner, allow_links, depth + 1);
                                i = next;
                                continue;
                            }
                            SpanScan::DeadUntil(u) => dead_double = u,
                            SpanScan::WhitespaceStart => {}
                        }
                    }
                    sink.write_plain_str("**");
                    i += 2;
                    continue;
                }
                if i >= dead_single {
                    match find_single_star_span(s, i) {
                        SpanScan::Matched(inner, next) => {
                            sink.write_styled(InlineStyle::Italic, inner, allow_links, depth + 1);
                            i = next;
                            continue;
                        }
                        SpanScan::DeadUntil(u) => dead_single = u,
                        SpanScan::WhitespaceStart => {}
                    }
                }
                sink.write_plain_char('*');
                i += 1;
            }
            b'~' if rest.starts_with("~~") => {
                if i >= dead_tilde {
                    match find_delimited_span(s, i, "~~") {
                        SpanScan::Matched(inner, next) => {
                            sink.write_styled(InlineStyle::Strike, inner, allow_links, depth + 1);
                            i = next;
                            continue;
                        }
                        SpanScan::DeadUntil(u) => dead_tilde = u,
                        SpanScan::WhitespaceStart => {}
                    }
                }
                sink.write_plain_str("~~");
                i += 2;
            }
            _ => {
                let ch = rest.chars().next().unwrap_or(' ');
                sink.write_plain_char(ch);
                i += ch.len_utf8();
            }
        }
    }
}

pub(crate) fn find_delimited_span<'a>(s: &'a str, start: usize, delim: &str) -> SpanScan<'a> {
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

pub(crate) fn find_single_star_span(s: &str, start: usize) -> SpanScan<'_> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_atx_heading_follows_commonmark_closing_hashes() {
        assert_eq!(parse_atx_heading("## C#"), Some((2, "C#")));
        assert_eq!(parse_atx_heading("## Title ##"), Some((2, "Title")));
        assert_eq!(parse_atx_heading("## Title##"), Some((2, "Title##")));
        assert_eq!(parse_atx_heading("## ###"), None);
    }
}
