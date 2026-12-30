//! Telegram Bot API Markdown -> HTML renderer with forward metrics and UTF-16 / byte-capped chunker.

use std::fmt::Write as _;

use rb_core::TextFormat;

use crate::common::{is_fence_close, parse_fence_open, split_fenced_chunks_utf16};
use crate::render::qq::format_for_qq;
use crate::render::table::{parse_pipe_table, render_table_aligned, render_table_cards};
use crate::render::{
    HR_LINE, InlineSink, InlineStyle, count_http_urls, is_hr_line, parse_atx_heading,
    parse_blockquote_line, parse_unordered_bullet, push_nl, scan_inline_markdown,
    strip_table_inline_md,
};

/// Telegram Bot API `sendMessage` / `editMessageText` limit in UTF-16 code units.
pub const MAX_TELEGRAM_CHARS: usize = 4096;
/// Safety ceiling on raw serialized HTML payload bytes to avoid entity-expansion rejections.
pub const MAX_TELEGRAM_HTML_BYTES: usize = 16 * 1024;
const TELEGRAM_TABLE_MAX_WIDTH: usize = 52;
const EXPANDABLE_QUOTE_LINES: usize = 4;
const EXPANDABLE_QUOTE_CHARS: usize = 240;
const SPLIT_MD_BUDGET_CHARS: usize = 3500;

/// Rendered Telegram chunk carrying forward-computed fallback text and link-preview policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TelegramChunk {
    pub text: String,
    pub parse_html: bool,
    pub plain_fallback: Option<String>,
    pub disable_link_preview: bool,
}

impl TelegramChunk {
    pub(crate) fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        let disable_link_preview = count_http_urls(&text) >= 2;
        Self {
            text,
            parse_html: false,
            plain_fallback: None,
            disable_link_preview,
        }
    }
}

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

#[derive(Default)]
struct HtmlMetrics {
    visible_utf16: usize,
    has_non_ws: bool,
    link_count: usize,
    plain_url_buf: String,
    in_link_label: bool,
}

impl HtmlMetrics {
    fn record_visible_str(&mut self, s: &str, scan_urls: bool) {
        for ch in s.chars() {
            self.visible_utf16 += ch.len_utf16();
            self.has_non_ws |= !ch.is_whitespace();
        }
        if scan_urls && !self.in_link_label {
            self.plain_url_buf.push_str(s);
        } else {
            self.flush_url_buf();
        }
    }

    fn record_visible_char(&mut self, ch: char) {
        self.visible_utf16 += ch.len_utf16();
        self.has_non_ws |= !ch.is_whitespace();
        if !self.in_link_label {
            self.plain_url_buf.push(ch);
        }
    }

    fn record_nl(&mut self) {
        self.visible_utf16 += 1;
        self.flush_url_buf();
    }

    fn flush_url_buf(&mut self) {
        if !self.plain_url_buf.is_empty() {
            self.link_count += count_http_urls(&self.plain_url_buf);
            self.plain_url_buf.clear();
        }
    }
}

struct TgHtmlSink {
    out: String,
    metrics: HtmlMetrics,
}

impl InlineSink for TgHtmlSink {
    const SUPPORTS_SPOILER: bool = true;

    fn write_code(&mut self, inner: &str) {
        self.out.push_str("<code>");
        self.out.push_str(&escape_html(inner));
        self.out.push_str("</code>");
        self.metrics.record_visible_str(inner, true);
    }

    fn write_link(&mut self, label: &str, href: &str, is_img: bool, depth: usize) {
        self.metrics.flush_url_buf();
        self.metrics.link_count += 1;
        let _ = write!(self.out, "<a href=\"{}\">", escape_attr(href));
        if is_img && label.trim().is_empty() {
            self.out.push_str(&escape_html(href));
            self.metrics.record_visible_str(href, false);
        } else {
            let prev = self.metrics.in_link_label;
            self.metrics.in_link_label = true;
            scan_inline_markdown(label, false, depth + 1, self);
            self.metrics.in_link_label = prev;
        }
        self.out.push_str("</a>");
    }

    fn write_styled(&mut self, style: InlineStyle, inner: &str, allow_links: bool, depth: usize) {
        let (open, close) = match style {
            InlineStyle::Spoiler => ("<tg-spoiler>", "</tg-spoiler>"),
            InlineStyle::BoldItalic => ("<b><i>", "</i></b>"),
            InlineStyle::Bold => ("<b>", "</b>"),
            InlineStyle::Italic => ("<i>", "</i>"),
            InlineStyle::Strike => ("<s>", "</s>"),
        };
        self.metrics.flush_url_buf();
        self.out.push_str(open);
        scan_inline_markdown(inner, allow_links, depth, self);
        self.metrics.flush_url_buf();
        self.out.push_str(close);
    }

    fn write_plain_char(&mut self, ch: char) {
        match ch {
            '&' => self.out.push_str("&amp;"),
            '<' => self.out.push_str("&lt;"),
            '>' => self.out.push_str("&gt;"),
            other => self.out.push(other),
        }
        self.metrics.record_visible_char(ch);
    }

    fn write_plain_str(&mut self, s: &str) {
        self.out.push_str(&escape_html(s));
        self.metrics.record_visible_str(s, true);
    }

    fn write_escaped_fallback(&mut self, s: &str) {
        self.out.push_str(&escape_html(s));
        self.metrics.record_visible_str(s, true);
    }
}

fn render_inline_to_html(s: &str, metrics: &mut HtmlMetrics) -> String {
    let mut sink = TgHtmlSink {
        out: String::with_capacity(s.len()),
        metrics: std::mem::take(metrics),
    };
    scan_inline_markdown(s, true, 0, &mut sink);
    sink.metrics.flush_url_buf();
    *metrics = sink.metrics;
    sink.out
}

/// Converts Markdown into Telegram Bot API HTML and returns forward-computed visibility/link metrics.
fn render_telegram_html_with_metrics(s: &str) -> (String, HtmlMetrics) {
    let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut out = String::with_capacity(normalized.len() + normalized.len() / 8);
    let mut metrics = HtmlMetrics::default();
    let mut i = 0usize;
    let mut in_fence = false;
    let mut fence_ticks = 0usize;
    let mut fence_lang = String::new();
    let mut code_buf = String::new();
    let mut quote_lines: Vec<String> = Vec::new();
    let mut quote_chars = 0usize;

    while let Some(&line) = lines.get(i) {
        if !in_fence {
            if let Some((ticks, lang)) = parse_fence_open(line) {
                flush_blockquote(&mut out, &mut quote_lines, &mut quote_chars, &mut metrics);
                in_fence = true;
                fence_ticks = ticks;
                fence_lang = lang.to_string();
                code_buf.clear();
                i += 1;
                continue;
            }
            if let Some(qline) = parse_blockquote_line(line) {
                let rendered = render_inline_to_html(qline, &mut metrics);
                quote_chars += qline.chars().count();
                if !quote_lines.is_empty() {
                    metrics.record_nl();
                }
                quote_lines.push(rendered);
                i += 1;
                continue;
            }
            flush_blockquote(&mut out, &mut quote_lines, &mut quote_chars, &mut metrics);
            if let Some((tbl, used)) = parse_pipe_table(lines.get(i..).unwrap_or(&[])) {
                push_nl_counted(&mut out, &mut metrics);
                let stripped = strip_table_inline_md(&tbl);
                if let Some(aligned) = render_table_aligned(&stripped, TELEGRAM_TABLE_MAX_WIDTH) {
                    out.push_str("<pre>");
                    out.push_str(&escape_html(&aligned));
                    out.push_str("</pre>");
                    metrics.record_visible_str(&aligned, true);
                } else {
                    let cards = render_table_cards(&tbl);
                    for (idx, l) in cards.split('\n').enumerate() {
                        if idx > 0 {
                            out.push('\n');
                            metrics.record_nl();
                        }
                        out.push_str(&render_inline_to_html(l, &mut metrics));
                    }
                }
                i += used;
                continue;
            }
            push_nl_counted(&mut out, &mut metrics);
            if is_hr_line(line) {
                out.push_str(HR_LINE);
                metrics.record_visible_str(HR_LINE, false);
            } else if let Some((level, heading)) = parse_atx_heading(line) {
                let rendered = render_inline_to_html(heading, &mut metrics);
                if level == 1 {
                    let _ = write!(out, "<b><u>{rendered}</u></b>");
                } else {
                    let _ = write!(out, "<b>{rendered}</b>");
                }
            } else if let Some((indent, body)) = parse_unordered_bullet(line) {
                out.push_str(indent);
                out.push_str("• ");
                metrics.record_visible_str(indent, false);
                metrics.record_visible_str("• ", false);
                out.push_str(&render_inline_to_html(body, &mut metrics));
            } else {
                out.push_str(&render_inline_to_html(line, &mut metrics));
            }
            i += 1;
            continue;
        }
        if is_fence_close(line, fence_ticks) {
            push_nl_counted(&mut out, &mut metrics);
            write_code_block(&mut out, &fence_lang, &code_buf, &mut metrics);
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

    flush_blockquote(&mut out, &mut quote_lines, &mut quote_chars, &mut metrics);
    if in_fence {
        push_nl_counted(&mut out, &mut metrics);
        write_code_block(&mut out, &fence_lang, &code_buf, &mut metrics);
    }
    metrics.flush_url_buf();
    (out, metrics)
}

#[cfg(test)]
pub(crate) fn markdown_to_telegram_html(s: &str) -> String {
    render_telegram_html_with_metrics(s).0
}

fn push_nl_counted(out: &mut String, metrics: &mut HtmlMetrics) {
    if !out.is_empty() {
        out.push('\n');
        metrics.record_nl();
    }
}

fn flush_blockquote(
    out: &mut String,
    lines: &mut Vec<String>,
    raw_chars: &mut usize,
    metrics: &mut HtmlMetrics,
) {
    if lines.is_empty() {
        return;
    }
    let body = lines.join("\n");
    let expandable = lines.len() >= EXPANDABLE_QUOTE_LINES
        || (*raw_chars + lines.len().saturating_sub(1)) >= EXPANDABLE_QUOTE_CHARS;
    push_nl_counted(out, metrics);
    if expandable {
        out.push_str("<blockquote expandable>");
    } else {
        out.push_str("<blockquote>");
    }
    out.push_str(&body);
    out.push_str("</blockquote>");
    lines.clear();
    *raw_chars = 0;
}

fn write_code_block(out: &mut String, lang: &str, code: &str, metrics: &mut HtmlMetrics) {
    if lang.is_empty() {
        out.push_str("<pre><code>");
    } else {
        let _ = write!(out, "<pre><code class=\"language-{}\">", escape_attr(lang));
    }
    out.push_str(&escape_html(code));
    out.push_str("</code></pre>");
    metrics.record_visible_str(code, true);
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

/// Formats and chunks `raw_text` according to `format`, enforcing UTF-16 and 16 KiB HTML caps.
pub(crate) fn prepare_telegram_chunks(raw_text: &str, format: TextFormat) -> Vec<TelegramChunk> {
    if format == TextFormat::Plain {
        return split_telegram_chunks(raw_text, MAX_TELEGRAM_CHARS)
            .into_iter()
            .filter(|c| !c.trim().is_empty())
            .map(TelegramChunk::plain)
            .collect();
    }
    let md_chunks = split_telegram_chunks(raw_text, SPLIT_MD_BUDGET_CHARS);
    let mut out = Vec::with_capacity(md_chunks.len());
    for md in md_chunks {
        let (html, metrics) = render_telegram_html_with_metrics(&md);
        if metrics.has_non_ws
            && metrics.visible_utf16 <= MAX_TELEGRAM_CHARS
            && html.len() <= MAX_TELEGRAM_HTML_BYTES
        {
            out.push(TelegramChunk {
                text: html,
                parse_html: true,
                plain_fallback: Some(format_for_qq(&md)),
                disable_link_preview: metrics.link_count >= 2,
            });
        } else {
            for plain in split_telegram_chunks(&md, MAX_TELEGRAM_CHARS) {
                if !plain.trim().is_empty() {
                    out.push(TelegramChunk::plain(plain));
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
        let (html, metrics) = render_telegram_html_with_metrics(md);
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
        assert!(metrics.has_non_ws);
        assert_eq!(metrics.link_count, 2);

        let (_, ws_metrics) = render_telegram_html_with_metrics(" ");
        assert_eq!(
            (ws_metrics.visible_utf16, ws_metrics.has_non_ws),
            (1, false)
        );

        let long_quote = "> line 1\n> line 2\n> line 3\n> line 4";
        assert!(markdown_to_telegram_html(long_quote).contains("<blockquote expandable>"));
    }

    #[test]
    fn self_referencing_markdown_link_counts_as_one_link_for_preview_policy() {
        let one = prepare_telegram_chunks("[https://a.com](https://a.com)", TextFormat::Markdown);
        assert_eq!(one.len(), 1);
        assert!(one[0].parse_html);
        assert!(!one[0].disable_link_preview);
        assert_eq!(one[0].plain_fallback.as_deref(), Some("https://a.com"));

        let two = prepare_telegram_chunks(
            "[https://a.com](https://a.com) [b](https://b.com)",
            TextFormat::Markdown,
        );
        assert_eq!(two.len(), 1);
        assert!(two[0].disable_link_preview);
    }

    #[test]
    fn plain_format_skips_html_and_html_byte_cap_falls_back() {
        assert_eq!(
            prepare_telegram_chunks("keep **raw** <tag>", TextFormat::Plain),
            vec![TelegramChunk::plain("keep **raw** <tag>")]
        );
        assert_eq!(
            prepare_telegram_chunks("```\n```", TextFormat::Markdown),
            vec![TelegramChunk::plain("```\n```")]
        );
        // Heavy escaping (`&` -> `&amp;`, 5x bytes) triggers HTML cap fallback cleanly.
        let escaped_heavy = "&".repeat(3400);
        let chunks = prepare_telegram_chunks(&escaped_heavy, TextFormat::Markdown);
        assert_ne!(chunks.len(), 0);
        assert!(
            !chunks[0].parse_html,
            "expected plain fallback when HTML > 16 KiB"
        );
    }

    #[test]
    fn split_and_inline_edge_cases() {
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
        assert!(chunks.iter().all(|c| c.parse_html));
    }
}
