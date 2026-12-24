//! Discord Markdown formatter (tables, heading clamp, multi-URL embed suppression, fence closing).

use rb_core::TextFormat;

use crate::common::{is_fence_close, parse_fence_open};
use crate::render::table::{parse_pipe_table, render_table_aligned, render_table_cards};
use crate::render::{
    HR_LINE, find_inline_code_span, is_hr_line, parse_atx_heading, parse_inline_link,
};

const DISCORD_TABLE_MAX_WIDTH: usize = 56;

/// Formats `text` for Discord delivery; leaves `TextFormat::Plain` verbatim.
pub fn format_for_discord(text: &str, format: TextFormat) -> String {
    if format == TextFormat::Plain {
        return text.to_string();
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut out = String::with_capacity(normalized.len());
    let mut i = 0usize;
    let mut in_fence = false;
    let mut fence_ticks = 0usize;

    while let Some(&line) = lines.get(i) {
        if !in_fence {
            if let Some((ticks, _)) = parse_fence_open(line) {
                push_nl(&mut out);
                out.push_str(line);
                in_fence = true;
                fence_ticks = ticks;
                i += 1;
                continue;
            }
            if let Some((tbl, used)) = parse_pipe_table(lines.get(i..).unwrap_or(&[])) {
                push_nl(&mut out);
                let stripped = strip_table_inline_md(&tbl);
                if let Some(aligned) = render_table_aligned(&stripped, DISCORD_TABLE_MAX_WIDTH) {
                    let ticks = max_backtick_run(&aligned).max(2) + 1;
                    for _ in 0..ticks {
                        out.push('`');
                    }
                    out.push('\n');
                    out.push_str(&aligned);
                    out.push('\n');
                    for _ in 0..ticks {
                        out.push('`');
                    }
                } else {
                    out.push_str(&render_table_cards(&tbl));
                }
                i += used;
                continue;
            }
            push_nl(&mut out);
            if is_hr_line(line) {
                out.push_str(HR_LINE);
            } else if let Some((level, body)) = parse_atx_heading(line)
                && level >= 4
            {
                out.push_str("### ");
                out.push_str(body);
            } else {
                out.push_str(line);
            }
            i += 1;
            continue;
        }
        push_nl(&mut out);
        out.push_str(line);
        if is_fence_close(line, fence_ticks) {
            in_fence = false;
            fence_ticks = 0;
        }
        i += 1;
    }

    suppress_multi_bare_urls(&out)
}

/// Closes an unclosed backtick code fence so progressive Discord preview edits render cleanly.
pub fn close_open_fences_for_preview(preview: &str) -> String {
    let mut open_ticks = 0usize;
    for line in preview.split('\n') {
        if open_ticks == 0 {
            if let Some((ticks, _)) = parse_fence_open(line) {
                open_ticks = ticks;
            }
        } else if is_fence_close(line, open_ticks) {
            open_ticks = 0;
        }
    }
    if open_ticks == 0 {
        return preview.to_string();
    }
    let mut out = String::with_capacity(preview.len() + open_ticks + 1);
    out.push_str(preview);
    out.push('\n');
    for _ in 0..open_ticks {
        out.push('`');
    }
    out
}

fn push_nl(out: &mut String) {
    if !out.is_empty() {
        out.push('\n');
    }
}

fn strip_table_inline_md(tbl: &crate::render::table::PipeTable) -> crate::render::table::PipeTable {
    crate::render::table::PipeTable {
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
    }
}

fn max_backtick_run(s: &str) -> usize {
    let mut best = 0usize;
    let mut cur = 0usize;
    for b in s.bytes() {
        if b == b'`' {
            cur += 1;
            if cur > best {
                best = cur;
            }
        } else {
            cur = 0;
        }
    }
    best
}

fn suppress_multi_bare_urls(text: &str) -> String {
    let mut bare_spans: Vec<(usize, usize)> = Vec::new();
    let mut offset = 0usize;
    let mut open_ticks = 0usize;
    for line in text.split('\n') {
        if open_ticks == 0 {
            if let Some((ticks, _)) = parse_fence_open(line) {
                open_ticks = ticks;
            } else {
                scan_line_bare_urls(line, offset, &mut bare_spans);
            }
        } else if is_fence_close(line, open_ticks) {
            open_ticks = 0;
        }
        offset += line.len() + 1;
    }
    if bare_spans.len() < 2 {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + bare_spans.len() * 2);
    let mut last = 0usize;
    for (start, end) in bare_spans {
        out.push_str(text.get(last..start).unwrap_or(""));
        out.push('<');
        out.push_str(text.get(start..end).unwrap_or(""));
        out.push('>');
        last = end;
    }
    out.push_str(text.get(last..).unwrap_or(""));
    out
}

fn scan_line_bare_urls(line: &str, base: usize, out: &mut Vec<(usize, usize)>) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = line.get(i..).unwrap_or("");
        if bytes.get(i) == Some(&b'`')
            && let Some((_, next)) = find_inline_code_span(line, i)
        {
            i = next;
            continue;
        }
        if matches!(bytes.get(i), Some(b'!' | b'['))
            && let Some((_, _, next, _)) = parse_inline_link(line, i)
        {
            i = next;
            continue;
        }
        if bytes.get(i) == Some(&b'<')
            && let Some(rel) = rest.find('>')
            && rest
                .get(1..rel)
                .is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"))
        {
            i += rel + 1;
            continue;
        }
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let mut paren_depth = 0usize;
            let mut end_rel = rest.len();
            for (rel, ch) in rest.char_indices() {
                match ch {
                    '(' => paren_depth += 1,
                    ')' => {
                        if paren_depth == 0 {
                            end_rel = rel;
                            break;
                        }
                        paren_depth -= 1;
                    }
                    c if c.is_whitespace() || matches!(c, '>' | ']') => {
                        end_rel = rel;
                        break;
                    }
                    _ => {}
                }
            }
            let trimmed_end = rest
                .get(..end_rel)
                .unwrap_or("")
                .trim_end_matches(['.', ',', ';', '!', '?'])
                .len();
            if trimmed_end > 8 {
                out.push((base + i, base + i + trimmed_end));
                i += end_rel;
                continue;
            }
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_formatter_clamps_headings_renders_tables_and_suppresses_multi_urls() {
        assert_eq!(
            format_for_discord(
                "#### Deep\n---\n| A | B |\n| - | - |\n| 1 | 2 |",
                TextFormat::Markdown
            ),
            format!("### Deep\n{HR_LINE}\n```\nA │ B\n──┼──\n1 │ 2\n```")
        );
        assert_eq!(
            format_for_discord("Check https://a.example", TextFormat::Markdown),
            "Check https://a.example"
        );
        assert_eq!(
            format_for_discord(
                "See https://a.example and https://b.example.",
                TextFormat::Markdown
            ),
            "See <https://a.example> and <https://b.example>."
        );
        assert_eq!(
            format_for_discord(
                "See https://en.wikipedia.org/wiki/Rust_(programming_language) and (https://b.example).",
                TextFormat::Markdown
            ),
            "See <https://en.wikipedia.org/wiki/Rust_(programming_language)> and (<https://b.example>)."
        );
        assert_eq!(
            format_for_discord("#### keep **raw**", TextFormat::Plain),
            "#### keep **raw**"
        );
        assert_eq!(
            close_open_fences_for_preview("```rust\nlet x = 1;"),
            "```rust\nlet x = 1;\n```"
        );
        assert_eq!(
            close_open_fences_for_preview("```rust\nlet x = 1;\n```"),
            "```rust\nlet x = 1;\n```"
        );
    }

    #[test]
    fn discord_table_strips_inline_md_and_uses_dynamic_fence() {
        let md = "| **Key** | Val |\n| - | - |\n| `a` | x```y |";
        let out = format_for_discord(md, TextFormat::Markdown);
        assert!(out.starts_with("````\n"));
        assert!(out.ends_with("\n````"));
        assert!(!out.contains("**Key**"));
        assert!(out.contains("Key"));
    }
}
