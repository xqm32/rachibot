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
