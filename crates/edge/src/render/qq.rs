//! Clean plain-text Markdown formatter for QQ (`POST /` non-SSE when `Accept: text/markdown` is absent).

use std::fmt::Write as _;

use crate::common::{is_fence_close, parse_fence_open};
use crate::render::table::{parse_pipe_table, render_table_compact};
use crate::render::{
    HR_LINE, find_inline_code_span, is_hr_line, parse_atx_heading, parse_blockquote_line,
    parse_inline_link, parse_unordered_bullet,
};

const QQ_TABLE_MAX_WIDTH: usize = 44;

/// Converts Markdown text to crisp QQ plain text while preserving `#memo` line-1 URLs,
/// code block contents, and URLs verbatim.
pub fn format_for_qq(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut out = String::with_capacity(normalized.len());
    let mut i = 0usize;
    let mut in_fence = false;
    let mut fence_ticks = 0usize;

    while let Some(&line) = lines.get(i) {
        // Preserve leading `#memo` header line (`📝 <url>`) byte-for-byte.
        if i == 0 && line.starts_with("📝 ") {
            out.push_str(line);
            i += 1;
            continue;
        }
        if !in_fence {
            if let Some((ticks, _lang)) = parse_fence_open(line) {
                in_fence = true;
                fence_ticks = ticks;
                i += 1;
                continue;
            }
            if let Some((tbl, used)) = parse_pipe_table(lines.get(i..).unwrap_or(&[])) {
                push_newline_if_nonempty(&mut out);
                let mut cleaned = tbl;
                cleaned.headers = cleaned
                    .headers
                    .into_iter()
                    .map(|h| strip_inline_md(&h))
                    .collect();
                cleaned.rows = cleaned
                    .rows
                    .into_iter()
                    .map(|r| r.into_iter().map(|c| strip_inline_md(&c)).collect())
                    .collect();
                out.push_str(&render_table_compact(&cleaned, QQ_TABLE_MAX_WIDTH));
                i += used;
                continue;
            }
            push_newline_if_nonempty(&mut out);
            if is_hr_line(line) {
                out.push_str(HR_LINE);
            } else if let Some((level, body)) = parse_atx_heading(line) {
                let clean = strip_inline_md(body);
                if level <= 2 {
                    let _ = write!(out, "【{clean}】");
                } else {
                    let _ = write!(out, "▸ {clean}");
                }
            } else if let Some(q) = parse_blockquote_line(line) {
                out.push_str("│ ");
                out.push_str(&strip_inline_md(q));
            } else if let Some((indent, body)) = parse_unordered_bullet(line) {
                out.push_str(indent);
                out.push_str("• ");
                out.push_str(&strip_inline_md(body));
            } else {
                out.push_str(&strip_inline_md(line));
            }
            i += 1;
            continue;
        }
        if is_fence_close(line, fence_ticks) {
            in_fence = false;
            fence_ticks = 0;
        } else {
            push_newline_if_nonempty(&mut out);
            out.push_str(line);
        }
        i += 1;
    }
    out
}

fn push_newline_if_nonempty(out: &mut String) {
    if !out.is_empty() {
        out.push('\n');
    }
}

fn strip_inline_md(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = s.get(i..).unwrap_or("");
        match bytes.get(i).copied().unwrap_or(b' ') {
            b'`' => {
                if let Some((inner, next)) = find_inline_code_span(s, i) {
                    out.push_str(inner);
                    i = next;
                    continue;
                }
                out.push('`');
                i += 1;
            }
            b'!' | b'[' => {
                if let Some((label, href, next, is_img)) = parse_inline_link(s, i) {
                    if is_img || label.trim().is_empty() || label.contains(href) {
                        out.push_str(href);
                    } else {
                        let clean = strip_inline_md(label);
                        out.push_str(&clean);
                        out.push_str(" (");
                        out.push_str(href);
                        out.push(')');
                    }
                    i = next;
                    continue;
                }
                out.push(if bytes.get(i) == Some(&b'!') {
                    '!'
                } else {
                    '['
                });
                i += 1;
            }
            b'*' => {
                let delim = if rest.starts_with("***") {
                    "***"
                } else if rest.starts_with("**") {
                    "**"
                } else {
                    "*"
                };
                if let Some((inner, next)) = find_simple_pair(s, i, delim) {
                    out.push_str(&strip_inline_md(inner));
                    i = next;
                    continue;
                }
                out.push_str(delim);
                i += delim.len();
            }
            b'~' if rest.starts_with("~~") => {
                if let Some((inner, next)) = find_simple_pair(s, i, "~~") {
                    out.push_str(&strip_inline_md(inner));
                    i = next;
                    continue;
                }
                out.push_str("~~");
                i += 2;
            }
            _ => {
                let ch = rest.chars().next().unwrap_or(' ');
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

fn find_simple_pair<'a>(s: &'a str, start: usize, delim: &str) -> Option<(&'a str, usize)> {
    let body_start = start + delim.len();
    let tail = s.get(body_start..)?;
    if tail.is_empty() || tail.starts_with(char::is_whitespace) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut pos = body_start;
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
        let cur = s.get(pos..).unwrap_or("");
        if cur.starts_with(delim) {
            let inner = s.get(body_start..pos).unwrap_or("");
            if !inner.is_empty() && !inner.ends_with(char::is_whitespace) {
                return Some((inner, pos + delim.len()));
            }
            pos += delim.len();
            continue;
        }
        pos += cur.chars().next().map_or(1, char::len_utf8);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qq_formatter_strips_md_preserves_memo_code_and_urls() {
        let input = "📝 https://memos.example.com/memos/abc123\n\n# Title\n### Sub\n- **Bold** & `snake_case`\n> quote\n---\nSee [Docs](https://example.com/d?a=1&b=2) and ![img](https://cdn.example.com/a.png)\n```rust\nlet x = **raw**;\n```\n| A | B |\n| - | - |\n| 1 | 2 |";
        let out = format_for_qq(input);
        assert!(out.starts_with("📝 https://memos.example.com/memos/abc123\n\n"));
        assert!(out.contains("【Title】"));
        assert!(out.contains("▸ Sub"));
        assert!(out.contains("• Bold & snake_case"));
        assert!(out.contains("│ quote"));
        assert!(out.contains(HR_LINE));
        assert!(out.contains("Docs (https://example.com/d?a=1&b=2)"));
        assert!(out.contains("https://cdn.example.com/a.png"));
        assert!(out.contains("let x = **raw**;"));
        assert!(out.contains("A │ B"));
        assert_eq!(
            format_for_qq("**Run `cargo *test*` now**"),
            "Run cargo *test* now"
        );
        assert_eq!(format_for_qq("***bold italic***"), "bold italic");
    }
}
