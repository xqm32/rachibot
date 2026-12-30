//! Clean plain-text Markdown formatter for QQ (`POST /` non-SSE when `Accept: text/markdown` is absent).

use std::fmt::Write as _;

use crate::common::{is_fence_close, parse_fence_open};
use crate::render::table::{parse_pipe_table, render_table_compact};
use crate::render::{
    HR_LINE, InlineSink, InlineStyle, is_hr_line, parse_atx_heading, parse_blockquote_line,
    parse_unordered_bullet, push_nl, scan_inline_markdown, strip_table_inline_md,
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
        if i == 0 && (line.starts_with("📝 http://") || line.starts_with("📝 https://")) {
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
                push_nl(&mut out);
                let cleaned = strip_table_inline_md(&tbl);
                out.push_str(&render_table_compact(&cleaned, QQ_TABLE_MAX_WIDTH));
                i += used;
                continue;
            }
            push_nl(&mut out);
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
            push_nl(&mut out);
            out.push_str(line);
        }
        i += 1;
    }
    out
}

struct QqPlainSink {
    out: String,
}

impl InlineSink for QqPlainSink {
    const SUPPORTS_SPOILER: bool = false;

    fn write_code(&mut self, inner: &str) {
        self.out.push_str(inner);
    }

    fn write_link(&mut self, label: &str, href: &str, is_img: bool, depth: usize) {
        if is_img || label.trim().is_empty() || label.contains(href) {
            self.out.push_str(href);
        } else {
            scan_inline_markdown(label, false, depth + 1, self);
            self.out.push_str(" (");
            self.out.push_str(href);
            self.out.push(')');
        }
    }

    fn write_styled(&mut self, _style: InlineStyle, inner: &str, allow_links: bool, depth: usize) {
        scan_inline_markdown(inner, allow_links, depth, self);
    }

    fn write_plain_char(&mut self, ch: char) {
        self.out.push(ch);
    }

    fn write_plain_str(&mut self, s: &str) {
        self.out.push_str(s);
    }

    fn write_escaped_fallback(&mut self, s: &str) {
        self.out.push_str(s);
    }
}

pub(crate) fn strip_inline_md(s: &str) -> String {
    let mut sink = QqPlainSink {
        out: String::with_capacity(s.len()),
    };
    scan_inline_markdown(s, true, 0, &mut sink);
    sink.out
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

    #[test]
    fn qq_strip_inline_md_handles_repeated_unclosed_delimiters_linearly() {
        let hostile = "**a ".repeat(10_000);
        let out = strip_inline_md(&hostile);
        assert_eq!(out.len(), hostile.len());
    }

    #[test]
    fn qq_formatter_strips_markdown_after_non_url_memo_emoji() {
        assert_eq!(format_for_qq("📝 **Summary**\nbody"), "📝 Summary\nbody");
        assert_eq!(
            format_for_qq("📝 https://memos.example.com/m/1\n\n**hi**"),
            "📝 https://memos.example.com/m/1\n\nhi"
        );
    }
}
