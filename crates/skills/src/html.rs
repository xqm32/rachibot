//! Streaming HTML5 text extraction via `html5gum` (zero DOM allocation).

use html5gum::emitters::callback::{CallbackEmitter, CallbackEvent};
use html5gum::{Span, Tokenizer};

const MAX_HTML_STACK_DEPTH: usize = 64;
const MAX_HTML_OVERFLOW_DEPTH: usize = 64;
const MAX_HTML_TAG_BYTES: usize = 64;
const MAX_HTML_OUT_BYTES: usize = 1 << 20;
type TagName = Vec<u8>;

fn push_utf8_lossy(out: &mut String, bytes: &[u8]) {
    let avail = MAX_HTML_OUT_BYTES.saturating_sub(out.len());
    if avail == 0 {
        return;
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        let cap = s.floor_char_boundary(avail);
        out.push_str(s.get(..cap).unwrap_or(""));
    } else {
        let lossy = String::from_utf8_lossy(bytes);
        let cap = lossy.floor_char_boundary(avail);
        out.push_str(lossy.get(..cap).unwrap_or(""));
    }
}

fn is_raw_state_non_visible_tag(tag: &[u8]) -> bool {
    tag.eq_ignore_ascii_case(b"script")
        || tag.eq_ignore_ascii_case(b"style")
        || tag.eq_ignore_ascii_case(b"noscript")
        || tag.eq_ignore_ascii_case(b"iframe")
        || tag.eq_ignore_ascii_case(b"noembed")
        || tag.eq_ignore_ascii_case(b"noframe")
        || tag.eq_ignore_ascii_case(b"xmp")
        || tag.eq_ignore_ascii_case(b"plaintext")
}

fn is_data_state_non_visible_tag(tag: &[u8]) -> bool {
    tag.eq_ignore_ascii_case(b"template") || tag.eq_ignore_ascii_case(b"noframes")
}

fn is_non_visible_start_tag(tag: &[u8], self_closing: bool) -> bool {
    is_raw_state_non_visible_tag(tag) || (!self_closing && is_data_state_non_visible_tag(tag))
}

fn copy_bounded_tag(dst: &mut TagName, src: &[u8]) -> bool {
    dst.clear();
    let cap = src.len().min(MAX_HTML_TAG_BYTES);
    dst.extend_from_slice(src.get(..cap).unwrap_or(src));
    src.len() > MAX_HTML_TAG_BYTES
}

fn is_block_break_tag(tag: &[u8]) -> bool {
    let mut lower = [0u8; 10];
    if tag.len() > lower.len() {
        return false;
    }
    for (dst, &src) in lower.iter_mut().zip(tag) {
        *dst = src.to_ascii_lowercase();
    }
    matches!(
        lower.get(..tag.len()).unwrap_or(&[]),
        b"br"
            | b"hr"
            | b"p"
            | b"div"
            | b"li"
            | b"tr"
            | b"td"
            | b"th"
            | b"h1"
            | b"h2"
            | b"h3"
            | b"h4"
            | b"h5"
            | b"h6"
            | b"title"
            | b"section"
            | b"article"
            | b"blockquote"
            | b"pre"
            | b"header"
            | b"footer"
            | b"nav"
            | b"main"
            | b"aside"
            | b"ul"
            | b"ol"
            | b"table"
            | b"dd"
            | b"dt"
    )
}

fn should_implicit_close(top: &[u8], next_tag: &[u8]) -> bool {
    (top.eq_ignore_ascii_case(b"p") && is_block_closable_for_p(next_tag))
        || (top.eq_ignore_ascii_case(b"li") && next_tag.eq_ignore_ascii_case(b"li"))
}

fn is_block_closable_for_p(tag: &[u8]) -> bool {
    matches!(
        tag,
        b"p" | b"div"
            | b"section"
            | b"article"
            | b"ul"
            | b"ol"
            | b"table"
            | b"blockquote"
            | b"h1"
            | b"h2"
            | b"h3"
            | b"h4"
            | b"h5"
            | b"h6"
    )
}

fn is_void_html_tag(tag: &[u8]) -> bool {
    matches!(
        tag,
        b"area"
            | b"base"
            | b"br"
            | b"col"
            | b"embed"
            | b"hr"
            | b"img"
            | b"input"
            | b"link"
            | b"meta"
            | b"param"
            | b"source"
            | b"track"
            | b"wbr"
    )
}

#[derive(Default)]
struct HtmlExtractState<'a> {
    target_id: Option<&'a [u8]>,
    out: String,
    stack: Vec<TagName>,
    overflow: Vec<TagName>,
    overflow_depth: usize,
    cur_tag: TagName,
    tag_overflow: bool,
    skip_tag: Option<TagName>,
    skip_depth: usize,
    reading_start_tag: bool,
    attr_is_id: bool,
    saw_id_attr: bool,
    matched_id: bool,
    pending_break: bool,
    done: bool,
}

impl HtmlExtractState<'_> {
    fn handle_event(&mut self, event: &CallbackEvent<'_>) {
        if self.done {
            return;
        }
        match event {
            CallbackEvent::OpenStartTag { name } => {
                self.tag_overflow = copy_bounded_tag(&mut self.cur_tag, name);
                if self.target_id.is_some() {
                    self.reading_start_tag = true;
                    self.attr_is_id = false;
                    self.saw_id_attr = false;
                    self.matched_id = false;
                }
            }
            CallbackEvent::AttributeName { name }
                if self.target_id.is_some() && self.reading_start_tag =>
            {
                if name.eq_ignore_ascii_case(b"id") && !self.saw_id_attr {
                    self.attr_is_id = true;
                    self.saw_id_attr = true;
                } else {
                    self.attr_is_id = false;
                }
            }
            CallbackEvent::AttributeValue { value }
                if self.reading_start_tag && self.attr_is_id =>
            {
                if self.target_id == Some(*value) {
                    self.matched_id = true;
                }
                self.attr_is_id = false;
            }
            CallbackEvent::CloseStartTag { self_closing } => {
                self.reading_start_tag = false;
                self.attr_is_id = false;
                // `html5gum` (`naive_next_state`) enters ScriptData/RawText/PlainText even on self-closing raw tags,
                // while `<template />` / `<noframes />` stays in `State::Data`.
                if let Some(active) = &self.skip_tag {
                    if !*self_closing
                        && !self.tag_overflow
                        && active.as_slice().eq_ignore_ascii_case(&self.cur_tag)
                    {
                        self.skip_depth += 1;
                    }
                    self.reset_cur_tag();
                    return;
                }
                if !self.tag_overflow && is_non_visible_start_tag(&self.cur_tag, *self_closing) {
                    self.skip_tag = Some(self.cur_tag.clone());
                    self.skip_depth = 1;
                    self.reset_cur_tag();
                    return;
                }
                if self.target_id.is_none() {
                    if !self.tag_overflow && is_block_break_tag(&self.cur_tag) {
                        self.pending_break = true;
                    }
                    self.reset_cur_tag();
                    return;
                }
                self.push_target_start_tag(*self_closing);
                self.reset_cur_tag();
            }
            CallbackEvent::EndTag { name } => {
                self.reading_start_tag = false;
                if let Some(active) = &self.skip_tag {
                    if name.len() <= MAX_HTML_TAG_BYTES
                        && active.as_slice().eq_ignore_ascii_case(name)
                    {
                        self.skip_depth = self.skip_depth.saturating_sub(1);
                        if self.skip_depth == 0 {
                            self.skip_tag = None;
                        }
                    }
                    return;
                }
                if self.target_id.is_none() {
                    if is_block_break_tag(name) {
                        self.pending_break = true;
                    }
                    return;
                }
                self.pop_target_end_tag(name);
            }
            CallbackEvent::String { value }
                if self.skip_tag.is_none()
                    && (self.target_id.is_none() || !self.stack.is_empty()) =>
            {
                if self.pending_break {
                    self.pending_break = false;
                    let starts_ws = value.first().is_some_and(u8::is_ascii_whitespace);
                    if !starts_ws
                        && !self.out.is_empty()
                        && !self.out.ends_with(char::is_whitespace)
                        && self.out.len() < MAX_HTML_OUT_BYTES
                    {
                        self.out.push('\n');
                    }
                }
                push_utf8_lossy(&mut self.out, value);
                if self.out.len() >= MAX_HTML_OUT_BYTES {
                    self.done = true;
                }
            }
            _ => {}
        }
    }

    fn reset_cur_tag(&mut self) {
        self.cur_tag.clear();
        self.tag_overflow = false;
    }

    fn push_target_start_tag(&mut self, self_closing: bool) {
        if self.stack.is_empty() {
            if self.matched_id {
                if self_closing || (!self.tag_overflow && is_void_html_tag(&self.cur_tag)) {
                    self.done = true;
                } else {
                    self.stack.push(self.cur_tag.clone());
                }
            }
            return;
        }
        if !self.tag_overflow && is_block_break_tag(&self.cur_tag) {
            self.pending_break = true;
        }
        if !self.tag_overflow
            && self.overflow_depth == 0
            && let Some(top) = self.overflow.last()
            && should_implicit_close(top, &self.cur_tag)
        {
            self.overflow.pop();
        } else if !self.tag_overflow
            && self.overflow_depth == 0
            && self.overflow.is_empty()
            && let Some(top) = self.stack.last()
            && should_implicit_close(top, &self.cur_tag)
        {
            if self.stack.len() == 1 {
                self.stack.clear();
                self.done = true;
                return;
            }
            self.stack.pop();
        }

        if self_closing || (!self.tag_overflow && is_void_html_tag(&self.cur_tag)) {
            return;
        }
        if self.overflow_depth > 0 {
            self.overflow_depth = self.overflow_depth.saturating_add(1);
            return;
        }

        if self.stack.len() < MAX_HTML_STACK_DEPTH {
            self.stack.push(self.cur_tag.clone());
        } else if self.overflow.len() < MAX_HTML_OVERFLOW_DEPTH {
            self.overflow.push(self.cur_tag.clone());
        } else {
            self.overflow_depth = self.overflow_depth.saturating_add(1);
        }
    }

    fn pop_target_end_tag(&mut self, name: &[u8]) {
        if self.stack.is_empty() || (name.len() <= MAX_HTML_TAG_BYTES && is_void_html_tag(name)) {
            return;
        }
        if is_block_break_tag(name) {
            self.pending_break = true;
        }
        if self.overflow_depth > 0 {
            self.overflow_depth -= 1;
            return;
        }
        let match_name = name
            .get(..name.len().min(MAX_HTML_TAG_BYTES))
            .unwrap_or(name);
        if let Some(idx) = self
            .overflow
            .iter()
            .rposition(|t| t.as_slice() == match_name)
        {
            self.overflow.truncate(idx);
            return;
        }
        if let Some(idx) = self.stack.iter().rposition(|t| t.as_slice() == match_name) {
            self.stack.truncate(idx);
            self.overflow.clear();
            if self.stack.is_empty() {
                self.done = true;
            }
        }
    }
}

fn run_extract(html: &str, target_id: Option<&[u8]>) -> String {
    let mut state = HtmlExtractState {
        target_id,
        out: if target_id.is_none() {
            String::with_capacity((html.len() / 4).min(64 * 1024))
        } else {
            String::new()
        },
        stack: if target_id.is_some() {
            Vec::with_capacity(16)
        } else {
            Vec::new()
        },
        ..Default::default()
    };
    let mut emitter =
        CallbackEmitter::new(|event: CallbackEvent<'_>, _span: Span<()>| -> Option<()> {
            state.handle_event(&event);
            state.done.then_some(())
        });
    emitter.naively_switch_states(true);
    let _ = Tokenizer::new_with_emitter(html, emitter).next();
    state.out
}

/// Streams HTML from `html` and concatenates all visible text node contents without materializing a DOM tree.
pub(crate) fn extract_text(html: &str) -> String {
    run_extract(html, None)
}

/// Streams HTML from `html` and extracts text inside the first element with matching `id`,
/// using a bounded tag pushdown stack so stray closing tags or unclosed `<p>`/`<li>` do not prematurely truncate.
pub(crate) fn extract_element_text_by_id(html: &str, id: &str) -> String {
    run_extract(html, Some(id.as_bytes()))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn extract_text_handles_inline_and_cjk() {
        let html = "<div>Hello <b>World</b>!\n<span>  你好 </span></div>";
        assert_eq!(extract_text(html), "Hello World!\n  你好 ");
    }

    #[test]
    fn extract_by_id_handles_unclosed_p_and_stray_close_and_first_id() {
        let html = r#"
            <div>noise</div>
            <div id="js_content"><p>First<p>Second</span><ul><li>Item1<li>Item2</ul></div>
            <div>after</div>
        "#;
        assert_eq!(
            extract_element_text_by_id(html, "js_content"),
            "First\nSecond\nItem1\nItem2"
        );
        assert_eq!(
            extract_element_text_by_id(r#"<div id="js_content" />after"#, "js_content"),
            ""
        );
        assert_eq!(
            extract_element_text_by_id(r#"<p id="lead">Alpha<div>Beta</div></p>"#, "lead"),
            "Alpha"
        );
        assert_eq!(
            extract_element_text_by_id(r#"<ul><li id="x">One<li>Two</ul>"#, "x"),
            "One"
        );
        assert_eq!(
            extract_element_text_by_id(r#"<div id="first" id="second">Ignore</div>"#, "second"),
            ""
        );
    }

    #[test]
    fn extract_text_skips_non_visible_tags_and_self_closing_template() {
        let html = r#"
            <html>
                <head>
                    <style>body { color: red; }</style>
                    <script>window.__NEXT_DATA__ = {"secret": 1};</script>
                </head>
                <body>
                    <!-- hidden comment -->
                    <noscript>Enable JS</noscript>
                    <iframe src="x">fallback</iframe>
                    <noembed>no embed</noembed>
                    <xmp>raw xmp</xmp>
                    <template /><p>After self-closing template</p>
                    <template><template>nested</template>hidden</template>
                    <h1>Title</h1>
                    <p>Visible content</p>
                    <script type="application/json">{"more": true}</script>
                </body>
            </html>
        "#;
        let text = extract_text(html);
        assert!(text.contains("After self-closing template"));
        assert!(text.contains("Title"));
        assert!(text.contains("Visible content"));
        assert!(!text.contains("__NEXT_DATA__"));
        assert!(!text.contains("color: red"));
        assert!(!text.contains("Enable JS"));
        assert!(!text.contains("fallback"));
        assert!(!text.contains("no embed"));
        assert!(!text.contains("raw xmp"));
        assert!(!text.contains("nested"));
        assert!(!text.contains("hidden comment"));

        let self_closed = r#"<script src="app.js" /><div>hidden</div></script><p>Shown</p>"#;
        assert_eq!(extract_text(self_closed), "Shown");

        let minified = r"<h1>Heading</h1><p>First.</p><br><p>Second.</p>";
        assert_eq!(extract_text(minified), "Heading\nFirst.\nSecond.");

        let with_title =
            r"<html><head><title>Page Title</title></head><body><p>Body</p></body></html>";
        assert_eq!(extract_text(with_title), "Page Title\nBody");
    }

    #[test]
    fn html_extractors_enforce_nesting_tag_and_output_bounds() {
        let mut deep = String::from("<div id=\"root\">");
        for _ in 0..200 {
            deep.push_str("<span>");
        }
        deep.push_str("hello");
        for _ in 0..200 {
            deep.push_str("</span>");
        }
        deep.push_str("</div>");
        assert_eq!(extract_element_text_by_id(&deep, "root"), "hello");

        let giant_tag = format!("<{} id=\"x\">safe</{}>", "a".repeat(256), "a".repeat(256));
        assert_eq!(extract_element_text_by_id(&giant_tag, "x"), "safe");

        let huge_html = format!("<p>{}</p>", "x".repeat(MAX_HTML_OUT_BYTES + 4096));
        let extracted = extract_text(&huge_html);
        assert_eq!(extracted.len(), MAX_HTML_OUT_BYTES);
    }

    proptest! {
        #[test]
        fn html_extractors_never_panic_on_arbitrary_utf8(html in "\\PC{0,160}", id in "[a-z_]{1,8}") {
            let _ = extract_text(&html);
            let _ = extract_element_text_by_id(&html, &id);
        }
    }
}
