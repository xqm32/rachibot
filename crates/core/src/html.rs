//! Streaming HTML5 text and metadata extraction via `html5gum` (zero DOM allocation).

use std::convert::Infallible;
use std::io::Read;

use html5gum::emitters::callback::{CallbackEmitter, CallbackEvent};
use html5gum::{IoReader, Span, Tokenizer};
use smallvec::SmallVec;

const MAX_HTML_STACK_DEPTH: usize = 64;
const MAX_HTML_OVERFLOW_DEPTH: usize = 64;
const MAX_HTML_TAG_BYTES: usize = 64;
const MAX_HTML_OUT_BYTES: usize = 1 << 20;
const MAX_OG_PROP_BYTES: usize = 64;
const MAX_OG_CONTENT_BYTES: usize = 8192;
const MAX_OG_HEADER_TOKENS: usize = 4096;
type TagName = SmallVec<[u8; 16]>;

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

fn push_compact_utf8_lossy(out: &mut String, bytes: &[u8]) {
    if out.len() >= MAX_HTML_OUT_BYTES {
        return;
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => {
            for ch in s.chars() {
                if !ch.is_whitespace() {
                    if out.len() + ch.len_utf8() > MAX_HTML_OUT_BYTES {
                        break;
                    }
                    out.push(ch);
                }
            }
        }
        Err(_) => {
            for ch in String::from_utf8_lossy(bytes).chars() {
                if !ch.is_whitespace() {
                    if out.len() + ch.len_utf8() > MAX_HTML_OUT_BYTES {
                        break;
                    }
                    out.push(ch);
                }
            }
        }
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

#[derive(Default)]
struct TextExtractState {
    out: String,
    cur_tag: TagName,
    tag_overflow: bool,
    skip_tag: Option<TagName>,
    skip_depth: usize,
    pending_break: bool,
    compact: bool,
}

impl TextExtractState {
    fn handle_event(&mut self, event: &CallbackEvent<'_>) {
        match event {
            CallbackEvent::OpenStartTag { name } => {
                self.tag_overflow = copy_bounded_tag(&mut self.cur_tag, name);
            }
            CallbackEvent::CloseStartTag { self_closing } => {
                // `html5gum` (`naive_next_state`) enters ScriptData/RawText/PlainText even on self-closing raw tags,
                // while `<template />` / `<noframes />` stays in `State::Data`.
                if let Some(active) = &self.skip_tag {
                    if !*self_closing
                        && !self.tag_overflow
                        && active.as_slice().eq_ignore_ascii_case(&self.cur_tag)
                    {
                        self.skip_depth += 1;
                    }
                } else if !self.tag_overflow
                    && is_non_visible_start_tag(&self.cur_tag, *self_closing)
                {
                    self.skip_tag = Some(self.cur_tag.clone());
                    self.skip_depth = 1;
                } else if !self.compact && !self.tag_overflow && is_block_break_tag(&self.cur_tag) {
                    self.pending_break = true;
                }
                self.cur_tag.clear();
                self.tag_overflow = false;
            }
            CallbackEvent::EndTag { name } => {
                if let Some(active) = &self.skip_tag {
                    if name.len() <= MAX_HTML_TAG_BYTES
                        && active.as_slice().eq_ignore_ascii_case(name)
                    {
                        self.skip_depth = self.skip_depth.saturating_sub(1);
                        if self.skip_depth == 0 {
                            self.skip_tag = None;
                        }
                    }
                } else if !self.compact && is_block_break_tag(name) {
                    self.pending_break = true;
                }
            }
            CallbackEvent::String { value } if self.skip_tag.is_none() => {
                if self.out.len() >= MAX_HTML_OUT_BYTES {
                    return;
                }
                if self.compact {
                    push_compact_utf8_lossy(&mut self.out, value);
                } else {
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
                }
            }
            _ => {}
        }
    }
}

/// Streams HTML from `html` and concatenates all visible text node contents without materializing a DOM tree.
pub fn extract_text(html: &str) -> String {
    let mut state = TextExtractState {
        out: String::with_capacity((html.len() / 4).min(64 * 1024)),
        compact: false,
        ..Default::default()
    };
    let mut emitter = CallbackEmitter::new(
        |event: CallbackEvent<'_>, _span: Span<()>| -> Option<Infallible> {
            state.handle_event(&event);
            None
        },
    );
    emitter.naively_switch_states(true);
    let _ = Tokenizer::new_with_emitter(html, emitter).finish();
    state.out
}

/// Streams HTML from a [`Read`] source and concatenates all visible text node contents.
pub fn extract_text_reader<R: Read>(reader: R) -> std::io::Result<String> {
    let mut state = TextExtractState::default();
    let mut emitter = CallbackEmitter::new(
        |event: CallbackEvent<'_>, _span: Span<()>| -> Option<Infallible> {
            state.handle_event(&event);
            None
        },
    );
    emitter.naively_switch_states(true);
    Tokenizer::new_with_emitter(IoReader::new(reader), emitter).finish()?;
    Ok(state.out)
}

/// Streams HTML from `html` and concatenates all visible non-whitespace characters directly during tokenization.
pub fn extract_compact_text(html: &str) -> String {
    let mut state = TextExtractState {
        out: String::with_capacity((html.len() / 4).min(64 * 1024)),
        compact: true,
        ..Default::default()
    };
    let mut emitter = CallbackEmitter::new(
        |event: CallbackEvent<'_>, _span: Span<()>| -> Option<Infallible> {
            state.handle_event(&event);
            None
        },
    );
    emitter.naively_switch_states(true);
    let _ = Tokenizer::new_with_emitter(html, emitter).finish();
    state.out
}

/// Streams HTML from a [`Read`] source and concatenates all visible non-whitespace characters.
pub fn extract_compact_text_reader<R: Read>(reader: R) -> std::io::Result<String> {
    let mut state = TextExtractState {
        compact: true,
        ..Default::default()
    };
    let mut emitter = CallbackEmitter::new(
        |event: CallbackEvent<'_>, _span: Span<()>| -> Option<Infallible> {
            state.handle_event(&event);
            None
        },
    );
    emitter.naively_switch_states(true);
    Tokenizer::new_with_emitter(IoReader::new(reader), emitter).finish()?;
    Ok(state.out)
}

#[derive(Default)]
struct ByIdState<'a> {
    target_id: &'a [u8],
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
    done: bool,
}

impl ByIdState<'_> {
    fn handle_event(&mut self, event: &CallbackEvent<'_>) {
        if self.done {
            return;
        }
        match event {
            CallbackEvent::OpenStartTag { name } => {
                self.tag_overflow = copy_bounded_tag(&mut self.cur_tag, name);
                self.reading_start_tag = true;
                self.attr_is_id = false;
                self.saw_id_attr = false;
                self.matched_id = false;
            }
            CallbackEvent::AttributeName { name } if self.reading_start_tag => {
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
                if *value == self.target_id {
                    self.matched_id = true;
                }
                self.attr_is_id = false;
            }
            CallbackEvent::CloseStartTag { self_closing } => {
                self.reading_start_tag = false;
                self.attr_is_id = false;
                if let Some(active) = &self.skip_tag {
                    if !*self_closing
                        && !self.tag_overflow
                        && active.as_slice().eq_ignore_ascii_case(&self.cur_tag)
                    {
                        self.skip_depth += 1;
                    }
                    return;
                }
                if !self.tag_overflow && is_non_visible_start_tag(&self.cur_tag, *self_closing) {
                    self.skip_tag = Some(self.cur_tag.clone());
                    self.skip_depth = 1;
                    return;
                }
                if self.stack.is_empty() {
                    if self.matched_id {
                        if *self_closing || (!self.tag_overflow && is_void_html_tag(&self.cur_tag))
                        {
                            self.done = true;
                        } else {
                            self.stack.push(self.cur_tag.clone());
                        }
                    }
                    return;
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

                if *self_closing || (!self.tag_overflow && is_void_html_tag(&self.cur_tag)) {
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
                if self.stack.is_empty()
                    || (name.len() <= MAX_HTML_TAG_BYTES && is_void_html_tag(name))
                {
                    return;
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
            CallbackEvent::String { value }
                if !self.stack.is_empty() && self.skip_tag.is_none() =>
            {
                push_utf8_lossy(&mut self.out, value);
                if self.out.len() >= MAX_HTML_OUT_BYTES {
                    self.done = true;
                }
            }
            _ => {}
        }
    }
}

fn should_implicit_close(top: &[u8], next_tag: &[u8]) -> bool {
    (top.eq_ignore_ascii_case(b"p") && is_block_closable_for_p(next_tag))
        || (top.eq_ignore_ascii_case(b"li") && next_tag.eq_ignore_ascii_case(b"li"))
}

/// Streams HTML from `html` and extracts text inside the first element with matching `id`,
/// using a bounded tag pushdown stack so stray closing tags or unclosed `<p>`/`<li>` do not prematurely truncate.
pub fn extract_element_text_by_id(html: &str, id: &str) -> String {
    let mut state = ByIdState {
        target_id: id.as_bytes(),
        stack: Vec::with_capacity(16),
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

/// Streams HTML from a [`Read`] source and extracts text inside the first element with matching `id`.
pub fn extract_element_text_by_id_reader<R: Read>(reader: R, id: &str) -> std::io::Result<String> {
    let mut state = ByIdState {
        target_id: id.as_bytes(),
        stack: Vec::with_capacity(16),
        ..Default::default()
    };
    let mut emitter =
        CallbackEmitter::new(|event: CallbackEvent<'_>, _span: Span<()>| -> Option<()> {
            state.handle_event(&event);
            state.done.then_some(())
        });
    emitter.naively_switch_states(true);
    if let Some(res) = Tokenizer::new_with_emitter(IoReader::new(reader), emitter).next() {
        res?;
    }
    Ok(state.out)
}

#[derive(Clone, Copy, Default)]
enum MetaAttr {
    #[default]
    None,
    Property,
    Name,
    Content,
}

#[derive(Default)]
struct OgImageState {
    in_meta: bool,
    cur_attr: MetaAttr,
    saw_prop: bool,
    saw_name: bool,
    saw_content: bool,
    prop_overflow: bool,
    name_overflow: bool,
    content_overflow: bool,
    prop: Vec<u8>,
    name: Vec<u8>,
    content: Vec<u8>,
    tokens: usize,
    result: Option<String>,
    done: bool,
}

impl OgImageState {
    fn handle_event(&mut self, event: &CallbackEvent<'_>) {
        if self.done {
            return;
        }
        match event {
            CallbackEvent::OpenStartTag { name } => {
                self.tokens += 1;
                if self.tokens > MAX_OG_HEADER_TOKENS {
                    self.done = true;
                    return;
                }
                self.in_meta = name.eq_ignore_ascii_case(b"meta");
                self.cur_attr = MetaAttr::None;
                self.saw_prop = false;
                self.saw_name = false;
                self.saw_content = false;
                self.prop_overflow = false;
                self.name_overflow = false;
                self.content_overflow = false;
                self.prop.clear();
                self.name.clear();
                self.content.clear();
            }
            CallbackEvent::AttributeName { name } if self.in_meta => {
                if name.eq_ignore_ascii_case(b"property") {
                    if self.saw_prop {
                        self.cur_attr = MetaAttr::None;
                    } else {
                        self.saw_prop = true;
                        self.cur_attr = MetaAttr::Property;
                    }
                } else if name.eq_ignore_ascii_case(b"name") {
                    if self.saw_name {
                        self.cur_attr = MetaAttr::None;
                    } else {
                        self.saw_name = true;
                        self.cur_attr = MetaAttr::Name;
                    }
                } else if name.eq_ignore_ascii_case(b"content") {
                    if self.saw_content {
                        self.cur_attr = MetaAttr::None;
                    } else {
                        self.saw_content = true;
                        self.cur_attr = MetaAttr::Content;
                    }
                } else {
                    self.cur_attr = MetaAttr::None;
                }
            }
            CallbackEvent::AttributeValue { value } if self.in_meta => {
                match self.cur_attr {
                    MetaAttr::Property => {
                        let avail = MAX_OG_PROP_BYTES.saturating_sub(self.prop.len());
                        if value.len() > avail {
                            self.prop_overflow = true;
                        } else if !self.prop_overflow {
                            self.prop.extend_from_slice(value);
                        }
                    }
                    MetaAttr::Name => {
                        let avail = MAX_OG_PROP_BYTES.saturating_sub(self.name.len());
                        if value.len() > avail {
                            self.name_overflow = true;
                        } else if !self.name_overflow {
                            self.name.extend_from_slice(value);
                        }
                    }
                    MetaAttr::Content => {
                        let avail = MAX_OG_CONTENT_BYTES.saturating_sub(self.content.len());
                        if value.len() > avail {
                            self.content_overflow = true;
                        } else if !self.content_overflow {
                            self.content.extend_from_slice(value);
                        }
                    }
                    MetaAttr::None => {}
                }
                self.cur_attr = MetaAttr::None;
            }
            CallbackEvent::CloseStartTag { .. } => {
                let matched_prop = !self.prop_overflow && self.prop == b"og:image";
                let matched_name = !self.name_overflow && self.name == b"og:image";
                if self.in_meta
                    && (matched_prop || matched_name)
                    && !self.content_overflow
                    && !self.content.is_empty()
                {
                    self.result = Some(String::from_utf8_lossy(&self.content).into_owned());
                    self.done = true;
                }
                self.in_meta = false;
                self.cur_attr = MetaAttr::None;
            }
            CallbackEvent::EndTag { name } if name.eq_ignore_ascii_case(b"head") => {
                self.done = true;
            }
            CallbackEvent::EndTag { .. } => {
                self.tokens += 1;
                if self.tokens > MAX_OG_HEADER_TOKENS {
                    self.done = true;
                }
            }
            _ => {}
        }
    }
}

/// Streams HTML from `html` and returns the `content` attribute of `<meta property="og:image" content="...">`,
/// stopping early on match or `</head>`.
pub fn extract_og_image(html: &str) -> Option<String> {
    let mut state = OgImageState::default();
    let mut emitter =
        CallbackEmitter::new(|event: CallbackEvent<'_>, _span: Span<()>| -> Option<()> {
            state.handle_event(&event);
            state.done.then_some(())
        });
    emitter.naively_switch_states(true);
    let _ = Tokenizer::new_with_emitter(html, emitter).next();
    state.result
}

/// Streams HTML from a [`Read`] source and returns the `og:image` content URL if found before `</head>`.
pub fn extract_og_image_reader<R: Read>(reader: R) -> std::io::Result<Option<String>> {
    let mut state = OgImageState::default();
    let mut emitter =
        CallbackEmitter::new(|event: CallbackEvent<'_>, _span: Span<()>| -> Option<()> {
            state.handle_event(&event);
            state.done.then_some(())
        });
    emitter.naively_switch_states(true);
    if let Some(res) = Tokenizer::new_with_emitter(IoReader::new(reader), emitter).next() {
        res?;
    }
    Ok(state.result)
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::Cursor;

    use proptest::prelude::*;

    use super::*;

    #[test]
    fn extract_text_and_compact() {
        let html = "<div>Hello <b>World</b>!\n<span>  你好 </span></div>";
        assert_eq!(extract_text(html), "Hello World!\n  你好 ");
        assert_eq!(extract_compact_text(html), "HelloWorld!你好");
        assert_eq!(
            extract_text_reader(Cursor::new(html.as_bytes())).unwrap(),
            "Hello World!\n  你好 "
        );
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
            "FirstSecondItem1Item2"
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
    fn extract_og_image_stops_at_head() {
        let html = r#"<html><head><meta property="og:image" content="https://imgs.xkcd.com/comics/test.png"></head><body><meta property="og:image" content="https://bad.example/x.png"></body></html>"#;
        assert_eq!(
            extract_og_image(html).as_deref(),
            Some("https://imgs.xkcd.com/comics/test.png")
        );

        let after_head = r#"<html><head></head><body><meta property="og:image" content="https://bad.example/x.png"></body></html>"#;
        assert_eq!(extract_og_image(after_head), None);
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
    fn extract_og_image_ignores_duplicate_empty_attrs() {
        assert_eq!(
            extract_og_image(
                r#"<html><head><meta property="" property="og:image" content="https://bad.example/x.png"></head></html>"#
            ),
            None
        );
        assert_eq!(
            extract_og_image(
                r#"<html><head><meta property="og:image" content="" content="https://bad.example/x.png"></head></html>"#
            ),
            None
        );
        assert_eq!(
            extract_og_image(
                r#"<html><head><meta name="og:image" content="https://example.com/name-og.png"></head></html>"#
            )
            .as_deref(),
            Some("https://example.com/name-og.png")
        );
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
            let _ = extract_compact_text(&html);
            let _ = extract_element_text_by_id(&html, &id);
            let _ = extract_og_image(&html);
        }
    }
}
