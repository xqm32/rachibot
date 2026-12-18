//! Pure zero-I/O, zero-regex LL(1) DSL parser and URL extractor.

use std::collections::HashSet;
use std::fmt::Write as _;

use smallvec::{SmallVec, smallvec};
use url::Url;

use crate::error::{DomainError, ErrorKind, Result};
use crate::i18n::{Locale, LocaleTable};

struct DslText {
    context_format: &'static str,
    context_range: &'static str,
    header_too_long: &'static str,
    too_many_tags: &'static str,
}

static TEXT: LocaleTable<DslText> = LocaleTable {
    zh: &DslText {
        context_format: "上下文长度格式有误，请使用 <数字>（0~42）\n示例：/x/g<10> 总结一下",
        context_range: "上下文长度需在 0~42 之间\n示例：/x/g<10> 总结一下",
        header_too_long: "指令头过长（最多 4096 字节）\n示例：/x/g<10> 总结一下",
        too_many_tags: "指令标签过多（最多 64 个）\n示例：/x/g<10> 总结一下",
    },
    en: &DslText {
        context_format: "Invalid context length format; use <N> (0-42)\nExample: /x/g<10> summarize",
        context_range: "Context length must be between 0 and 42\nExample: /x/g<10> summarize",
        header_too_long: "Command header is too long (max 4096 bytes)\nExample: /x/g<10> summarize",
        too_many_tags: "Too many directive tags (max 64)\nExample: /x/g<10> summarize",
    },
};
use crate::media::{normalize_mime, strip_data_url_prefix};
use crate::types::{Part, Request};

/// Maximum persisted conversation turns `[0, 42]`.
pub const MAX_CONTEXT_LENGTH: u8 = 42;
/// Maximum byte length allowed for a parsed DSL header token.
pub const MAX_DSL_HEADER_BYTES: usize = 4096;
/// Maximum total tag segments/values allowed in a single DSL header.
pub const MAX_DSL_TAGS: usize = 64;
/// Maximum number of label values stored under a single tag key.
pub const MAX_TAG_VALUES_PER_KEY: usize = 16;

/// Canonical built-in DSL tags consumed by routing, locale resolution, arena mode, or context control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinTag {
    Locale(Locale),
    Lang,
    Vs,
    Judge,
    Context,
    Memo,
}

impl BuiltinTag {
    /// Parses a built-in DSL tag key (case-insensitive).
    pub fn parse(key: &str) -> Option<Self> {
        let trimmed = key.trim();
        if let Some(loc) = Locale::from_tag(trimmed) {
            return Some(Self::Locale(loc));
        }
        if trimmed.eq_ignore_ascii_case("lang") {
            Some(Self::Lang)
        } else if trimmed.eq_ignore_ascii_case("vs") {
            Some(Self::Vs)
        } else if trimmed.eq_ignore_ascii_case("judge") {
            Some(Self::Judge)
        } else if trimmed.eq_ignore_ascii_case("context") {
            Some(Self::Context)
        } else if trimmed.eq_ignore_ascii_case("memo") {
            Some(Self::Memo)
        } else {
            None
        }
    }

    /// Returns `true` when `key` is a reserved built-in tag that should never trigger `#prompt` or alias routing.
    pub fn is_reserved_key(key: &str) -> bool {
        Self::parse(key).is_some()
    }
}

/// Single parsed tag entry preserving last-seen order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagEntry {
    pub key: String,
    pub values: SmallVec<[String; 2]>,
    pub has_bare: bool,
}

/// Ordered collection of unique tag keys and optional `#key:value` parameters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagSet {
    entries: SmallVec<[TagEntry; 4]>,
}

impl TagSet {
    pub fn new() -> Self {
        Self {
            entries: SmallVec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn from_bare<I, S>(keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut b = TagSetBuilder::new();
        for k in keys {
            b.add_bare(k);
        }
        b.build()
    }

    pub fn has(&self, key: &str) -> bool {
        self.entries.iter().any(|e| e.key == key)
    }

    /// Checks for a reserved [`BuiltinTag`] (case-insensitive).
    pub fn has_builtin(&self, tag: BuiltinTag) -> bool {
        self.entries
            .iter()
            .any(|e| BuiltinTag::parse(&e.key) == Some(tag))
    }

    pub fn has_bare(&self, key: &str) -> bool {
        self.entries.iter().any(|e| e.key == key && e.has_bare)
    }

    pub fn has_ignore_ascii_case(&self, key: &str) -> bool {
        self.entries.iter().any(|e| e.key.eq_ignore_ascii_case(key))
    }

    pub fn values(&self, key: &str) -> &[String] {
        self.entries
            .iter()
            .find(|e| e.key == key)
            .map_or(&[], |e| e.values.as_slice())
    }

    pub fn values_ignore_ascii_case<'a>(&'a self, key: &str) -> impl Iterator<Item = &'a str> {
        self.entries
            .iter()
            .filter(move |e| e.key.eq_ignore_ascii_case(key))
            .flat_map(|e| e.values.iter().map(String::as_str))
    }

    pub fn first(&self, key: &str) -> Option<&str> {
        self.values(key).first().map(String::as_str)
    }

    pub fn first_ignore_ascii_case(&self, key: &str) -> Option<&str> {
        self.values_ignore_ascii_case(key).next()
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> + '_ {
        self.entries.iter().map(|e| e.key.as_str())
    }

    pub fn bare_keys(&self) -> impl Iterator<Item = &str> + '_ {
        self.entries
            .iter()
            .filter(|e| e.has_bare)
            .map(|e| e.key.as_str())
    }

    pub fn entries(&self) -> &[TagEntry] {
        &self.entries
    }

    /// Returns a new [`TagSet`] merging `self` and `other` without mutating either.
    pub fn merge(&self, other: &Self) -> Self {
        let mut b = TagSetBuilder::new();
        for src in [self, other] {
            for e in &src.entries {
                let promote = if e.key.eq_ignore_ascii_case("lang") {
                    e.values.iter().any(|v| Locale::parse(v).is_some())
                } else if Locale::from_tag(&e.key).is_some() {
                    e.has_bare
                } else {
                    true
                };
                let dst = b.ensure_entry(&e.key, promote);
                dst.has_bare = dst.has_bare || e.has_bare;
                dst.values.extend(e.values.iter().cloned());
            }
        }
        b.build()
    }

    /// Returns a new [`TagSet`] excluding any entries whose key appears in `omit`.
    pub fn without(&self, omit: &[&str]) -> Self {
        Self {
            entries: self
                .entries
                .iter()
                .filter(|e| !omit.contains(&e.key.as_str()))
                .cloned()
                .collect(),
        }
    }

    /// Resolves the last explicit locale tag (`#zh`, `#en`, or `#lang:<val>`) in order.
    pub fn locale(&self) -> Option<Locale> {
        let mut found = None;
        for entry in &self.entries {
            if entry.has_bare
                && let Some(loc) = Locale::from_tag(&entry.key)
            {
                found = Some(loc);
            } else if entry.key.eq_ignore_ascii_case("lang")
                && let Some(loc) = entry.values.iter().rev().find_map(|v| Locale::parse(v))
            {
                found = Some(loc);
            }
        }
        found
    }
}

/// Builder for constructing a [`TagSet`].
#[derive(Debug, Default)]
pub struct TagSetBuilder {
    entries: SmallVec<[TagEntry; 4]>,
}

impl TagSetBuilder {
    pub fn new() -> Self {
        Self {
            entries: SmallVec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn total_tags(&self) -> usize {
        self.entries
            .iter()
            .map(|e| usize::from(e.has_bare) + e.values.len())
            .sum()
    }

    fn ensure_entry(&mut self, key: &str, promote: bool) -> &mut TagEntry {
        if let Some(pos) = self.entries.iter().position(|e| e.key == key) {
            if promote && pos + 1 < self.entries.len() {
                let existing = self.entries.remove(pos);
                self.entries.push(existing);
                let last = self.entries.len() - 1;
                return &mut self.entries[last];
            }
            return &mut self.entries[pos];
        }
        self.entries.push(TagEntry {
            key: key.to_string(),
            values: SmallVec::new(),
            has_bare: false,
        });
        let last = self.entries.len() - 1;
        &mut self.entries[last]
    }

    pub fn add_bare(&mut self, key: impl AsRef<str>) -> &mut Self {
        let key_s = key.as_ref();
        let promote = !key_s.eq_ignore_ascii_case("lang");
        self.ensure_entry(key_s, promote).has_bare = true;
        self
    }

    /// Inserts a bare flag tag while enforcing [`MAX_DSL_TAGS`].
    pub fn try_add_bare(
        &mut self,
        key: impl AsRef<str>,
    ) -> std::result::Result<(), ParseErrorCode> {
        let key_s = key.as_ref();
        let already_bare = self.entries.iter().any(|e| e.key == key_s && e.has_bare);
        if !already_bare && self.total_tags() >= MAX_DSL_TAGS {
            return Err(ParseErrorCode::TooManyTags);
        }
        self.add_bare(key_s);
        Ok(())
    }

    pub fn add_label(&mut self, key: impl AsRef<str>, value: impl AsRef<str>) -> &mut Self {
        let key_s = key.as_ref();
        let val_s = value.as_ref();
        let promote = if key_s.eq_ignore_ascii_case("lang") {
            Locale::parse(val_s).is_some()
        } else {
            Locale::from_tag(key_s).is_none()
        };
        self.ensure_entry(key_s, promote)
            .values
            .push(val_s.to_string());
        self
    }

    /// Inserts a `key:value` tag while enforcing [`MAX_DSL_TAGS`] and [`MAX_TAG_VALUES_PER_KEY`].
    pub fn try_add_label(
        &mut self,
        key: impl AsRef<str>,
        value: impl AsRef<str>,
    ) -> std::result::Result<(), ParseErrorCode> {
        let key_s = key.as_ref();
        if self.total_tags() >= MAX_DSL_TAGS {
            return Err(ParseErrorCode::TooManyTags);
        }
        if self
            .entries
            .iter()
            .find(|e| e.key == key_s)
            .is_some_and(|e| e.values.len() >= MAX_TAG_VALUES_PER_KEY)
        {
            return Err(ParseErrorCode::TooManyTags);
        }
        self.add_label(key_s, value);
        Ok(())
    }

    pub fn build(self) -> TagSet {
        TagSet {
            entries: self.entries,
        }
    }
}

/// Tail context modifier of a DSL header: disabled, default length (`>`), or fixed length (`<N>`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ContextDirective {
    #[default]
    Off,
    Default,
    Fixed(u8),
}

impl ContextDirective {
    pub fn with_length(n: u8) -> Self {
        Self::Fixed(n.min(MAX_CONTEXT_LENGTH))
    }

    pub const fn enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub const fn length(self) -> Option<u8> {
        match self {
            Self::Fixed(n) => Some(n),
            Self::Off | Self::Default => None,
        }
    }
}

/// Parsed representation of an incoming request ("Parse, don't validate").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub qq: String,
    pub user_name: String,
    pub group: String,
    pub surface: crate::Surface,
    pub raw_msg: String,
    pub msg: String,
    pub ref_text: String,
    pub ref_author: String,
    pub image: String,
    pub attachment: Option<Part>,
    pub name: String,
    pub chain: SmallVec<[String; 2]>,
    pub tags: TagSet,
    pub context: ContextDirective,
    pub escaped: bool,
    pub trusted_cli: bool,
}

/// Lightweight value object unifying `(qq, group)` preference and board scoping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionKey<'a> {
    pub qq: &'a str,
    pub group: &'a str,
}

impl<'a> SessionKey<'a> {
    /// Returns `group` when non-empty, otherwise `"global"` (preference scoping).
    pub const fn pref_scope(self) -> &'a str {
        if self.group.is_empty() {
            "global"
        } else {
            self.group
        }
    }
}

impl Invocation {
    /// Returns the borrowed [`SessionKey`] identifying the sender and group scope.
    pub fn session(&self) -> SessionKey<'_> {
        SessionKey {
            qq: &self.qq,
            group: &self.group,
        }
    }
}

/// Typed DSL syntax failure codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseErrorCode {
    ContextFormat,
    ContextRange,
    HeaderTooLong,
    TooManyTags,
}

impl ParseErrorCode {
    /// Converts this syntax failure into a locale-deferred [`DomainError`].
    pub fn into_domain_error(self) -> DomainError {
        match self {
            Self::ContextFormat => {
                DomainError::i18n(ErrorKind::InvalidInput, |loc| TEXT.get(loc).context_format)
            }
            Self::ContextRange => {
                DomainError::i18n(ErrorKind::InvalidInput, |loc| TEXT.get(loc).context_range)
            }
            Self::HeaderTooLong => {
                DomainError::i18n(ErrorKind::InvalidInput, |loc| TEXT.get(loc).header_too_long)
            }
            Self::TooManyTags => {
                DomainError::i18n(ErrorKind::InvalidInput, |loc| TEXT.get(loc).too_many_tags)
            }
        }
    }
}

/// Scans the leading DSL header token in `msg` for an explicit `#zh`, `#en`, or `#lang:<val>`
/// tag even when `<N>` / `>` context syntax is malformed, so parse errors can be localized.
pub fn peek_raw_header_locale(msg: &str) -> Option<Locale> {
    let (head, _) = split_header(msg);
    if !is_header_token(head) || head.len() > MAX_DSL_HEADER_BYTES {
        return None;
    }
    let (_, tail) = head.split_once('#')?;
    let mut found = None;
    for seg in tail.split('#').take(MAX_DSL_TAGS) {
        let seg = seg.split_once(['<', '>']).map_or(seg, |(before, _)| before);
        if let Some(loc) = Locale::from_tag(seg) {
            found = Some(loc);
        } else if let Some((k, v)) = seg.split_once(':')
            && k.eq_ignore_ascii_case("lang")
            && let Some(loc) = Locale::parse(v)
        {
            found = Some(loc);
        }
    }
    found
}

/// Parses `req` into a typed [`Invocation`] (syntax errors carry deferred i18n selectors).
pub fn parse(req: Request) -> Result<Invocation> {
    let attachment = parse_attachment(
        &req.image,
        req.image_data,
        req.image_mime.as_deref().unwrap_or(""),
    );
    let raw_msg = req.msg;
    let mut inv = Invocation {
        qq: req.qq,
        user_name: req.user_name,
        group: req.group,
        surface: req.surface,
        raw_msg: String::new(),
        msg: String::new(),
        ref_text: req.ref_text,
        ref_author: req.ref_author,
        image: req.image,
        attachment,
        name: String::new(),
        chain: smallvec![String::new()],
        tags: TagSet::new(),
        context: ContextDirective::Off,
        escaped: false,
        trusted_cli: req.trusted_cli,
    };
    if raw_msg.is_empty() {
        return Ok(inv);
    }

    let (mut head, tail) = split_header(&raw_msg);
    if !is_header_token(head) {
        inv.raw_msg.clone_from(&raw_msg);
        inv.msg = raw_msg;
        return Ok(inv);
    }
    if head.len() > MAX_DSL_HEADER_BYTES {
        return Err(ParseErrorCode::HeaderTooLong.into_domain_error());
    }

    if let Some(stripped_gt) = head.strip_suffix('>') {
        if let Some((before_lt, num_str)) = stripped_gt.rsplit_once('<') {
            let Some(n) = parse_non_neg_digits(num_str) else {
                return Err(ParseErrorCode::ContextFormat.into_domain_error());
            };
            if n > u32::from(MAX_CONTEXT_LENGTH) {
                return Err(ParseErrorCode::ContextRange.into_domain_error());
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                inv.context = ContextDirective::with_length(n as u8);
            }
            head = before_lt;
        } else {
            inv.context = ContextDirective::Default;
            head = stripped_gt;
        }
    }

    if head.contains(['<', '>']) {
        return Err(ParseErrorCode::ContextFormat.into_domain_error());
    }

    if !head.is_empty() {
        let (route_part, tags_part) = match head.split_once('#') {
            Some((r, t)) => (r, Some(t)),
            None => (head, None),
        };
        if let Some(name) = route_part.strip_prefix('/') {
            inv.name = name.to_string();
        }
        if let Some(tags_str) = tags_part {
            let mut tb = TagSetBuilder::new();
            for (seg_idx, seg) in tags_str.split('#').enumerate() {
                if seg_idx >= MAX_DSL_TAGS {
                    return Err(ParseErrorCode::TooManyTags.into_domain_error());
                }
                let res = if let Some((k, v)) = seg.split_once(':') {
                    tb.try_add_label(k, v)
                } else {
                    tb.try_add_bare(seg)
                };
                if let Err(code) = res {
                    return Err(code.into_domain_error());
                }
            }
            inv.tags = tb.build();
        }
    }

    inv.escaped = inv.tags.has_bare("");
    inv.chain = smallvec![inv.name.clone()];
    inv.msg = tail.to_string();
    inv.raw_msg = raw_msg;
    Ok(inv)
}

fn parse_attachment(raw_url: &str, data: Option<bytes::Bytes>, mime_type: &str) -> Option<Part> {
    if let Some(bytes) = data
        && !bytes.is_empty()
    {
        let mut ct = normalize_mime(mime_type);
        if ct.is_empty() {
            ct = "application/octet-stream".to_string();
        }
        return Some(Part::InlineFile {
            data: bytes,
            media_type: ct,
        });
    }
    let img = raw_url.trim();
    if !img.is_empty()
        && let Some(media_type) = parse_supported_image_url(img, mime_type)
    {
        return Some(Part::File {
            url: img.to_string(),
            media_type,
        });
    }
    None
}

fn parse_supported_image_url(raw: &str, hint_mime: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    if let Some(rest) = strip_data_url_prefix(raw) {
        let (meta, _) = rest.split_once(',')?;
        let raw_mime = meta.split(';').next().unwrap_or("");
        let media_type = normalize_mime(raw_mime);
        if media_type
            .strip_prefix("image/")
            .is_some_and(|s| !s.is_empty())
        {
            return Some(media_type);
        }
        return None;
    }
    let parsed = Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    let hint = normalize_mime(hint_mime);
    if hint.strip_prefix("image/").is_some_and(|s| !s.is_empty()) {
        return Some(hint);
    }
    Some("image".to_string())
}

/// Renders the canonical whitespace-free DSL header for `inv`.
pub fn format_header(inv: &Invocation) -> String {
    let mut out = String::new();
    if !inv.name.is_empty() {
        out.push('/');
        out.push_str(&inv.name);
    }
    for entry in inv.tags.entries() {
        for val in &entry.values {
            let _ = write!(out, "#{}:{}", entry.key, val);
        }
        if entry.has_bare || entry.values.is_empty() {
            out.push('#');
            out.push_str(&entry.key);
        }
    }
    match inv.context {
        ContextDirective::Fixed(n) => {
            let _ = write!(out, "<{n}>");
        }
        ContextDirective::Default => out.push('>'),
        ContextDirective::Off => {}
    }
    out
}

/// Renders `inv` back into canonical DSL text satisfying `parse(format_invocation(inv)) == inv`.
pub fn format_invocation(inv: &Invocation) -> String {
    let hdr = format_header(inv);
    if hdr.is_empty() {
        if inv.msg.is_empty() {
            return String::new();
        }
        let (first, _) = split_header(&inv.msg);
        if is_header_token(first) {
            return format!("/ {}", inv.msg);
        }
        return inv.msg.clone();
    }
    if inv.msg.is_empty() {
        return hdr;
    }
    format!("{hdr} {}", inv.msg)
}

fn split_header(s: &str) -> (&str, &str) {
    match s.find(char::is_whitespace) {
        Some(idx) => {
            let head = s.get(..idx).unwrap_or(s);
            let tail = s.get(idx..).unwrap_or("").trim_start();
            (head, tail)
        }
        None => (s, ""),
    }
}

fn is_header_token(head: &str) -> bool {
    let Some(first) = head.as_bytes().first().copied() else {
        return false;
    };
    match first {
        b'/' | b'#' => true,
        b'>' => head == ">",
        b'<' => head
            .strip_prefix('<')
            .and_then(|s| s.strip_suffix('>'))
            .is_some_and(|n| parse_non_neg_digits(n).is_some()),
        _ => false,
    }
}

fn parse_non_neg_digits(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut n: u32 = 0;
    for b in s.bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        if n <= u32::from(MAX_CONTEXT_LENGTH) {
            n = n * 10 + u32::from(b - b'0');
        }
    }
    Some(n)
}

/// Extracts deduplicated `http://` / `https://` URLs from `ref_text` followed by `msg`,
/// balancing parentheses and trimming trailing sentence punctuation without regex.
pub fn extract_urls(ref_text: &str, msg: &str) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    let mut seen: Option<HashSet<String>> = None;
    for src in [ref_text, msg] {
        if src.is_empty() {
            continue;
        }
        scan_urls(src, |u| {
            if let Some(set) = seen.as_mut() {
                if set.insert(u.to_string()) {
                    urls.push(u.to_string());
                }
            } else if !urls.iter().any(|existing| existing == u) {
                urls.push(u.to_string());
                if urls.len() > 8 {
                    seen = Some(urls.iter().cloned().collect());
                }
            }
        });
    }
    urls
}

fn scan_urls(src: &str, mut emit: impl FnMut(&str)) {
    let mut i = 0;
    while let Some(rest_slice) = src.get(i..) {
        let Some(rel_http) = rest_slice.find(['h', 'H']) else {
            break;
        };
        i += rel_http;
        let Some(rest) = src.get(i..) else {
            break;
        };
        let scheme_len = if crate::str_ext::starts_with_ignore_ascii_case(rest, "https://") {
            "https://".len()
        } else if crate::str_ext::starts_with_ignore_ascii_case(rest, "http://") {
            "http://".len()
        } else {
            i += 1;
            continue;
        };

        let auth_start = i + scheme_len;
        let Some(after_scheme) = src.get(auth_start..) else {
            break;
        };
        let mut end = auth_start;
        let mut bracket_open = 0usize;
        let mut paren_open = 0usize;
        let mut saw_path_or_query = false;
        for (rel, ch) in after_scheme.char_indices() {
            if matches!(ch, '/' | '?' | '#') {
                saw_path_or_query = true;
            }
            if ch == '[' {
                let is_bbcode_close = after_scheme
                    .get(rel + 1..)
                    .is_some_and(|after| after.starts_with('/'));
                let after_userinfo = !saw_path_or_query
                    && rel > 0
                    && after_scheme.as_bytes().get(rel - 1) == Some(&b'@');
                if rel == 0 || after_userinfo || (saw_path_or_query && !is_bbcode_close) {
                    bracket_open += 1;
                } else {
                    end = auth_start + rel;
                    break;
                }
            } else if ch == ']' {
                if bracket_open > 0 {
                    bracket_open -= 1;
                } else {
                    end = auth_start + rel;
                    break;
                }
            } else if ch == '(' {
                if saw_path_or_query {
                    paren_open += 1;
                } else {
                    end = auth_start + rel;
                    break;
                }
            } else if ch == ')' {
                if paren_open > 0 {
                    paren_open -= 1;
                } else {
                    end = auth_start + rel;
                    break;
                }
            } else if (!saw_path_or_query && !ch.is_ascii())
                || is_url_stop_char(ch)
                || (ch == ','
                    && after_scheme.get(rel + 1..).is_some_and(|after| {
                        crate::str_ext::starts_with_ignore_ascii_case(after, "http://")
                            || crate::str_ext::starts_with_ignore_ascii_case(after, "https://")
                    }))
            {
                end = auth_start + rel;
                break;
            }
            end = auth_start + rel + ch.len_utf8();
        }
        if let Some(raw_slice) = src.get(i..end) {
            let candidate = trim_trailing_url_punct(raw_slice);
            if candidate.len() > scheme_len {
                emit(candidate);
            }
        }
        i = if end > i { end } else { i + scheme_len };
    }
}

fn is_url_stop_char(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '`' | '<'
                | '>'
                | '"'
                | '，'
                | '。'
                | '；'
                | '：'
                | '！'
                | '？'
                | '、'
                | '（'
                | '）'
                | '【'
                | '】'
                | '「'
                | '」'
                | '《'
                | '》'
        )
}

fn trim_trailing_url_punct(mut raw: &str) -> &str {
    let mut paren_open = 0usize;
    let mut paren_close = 0usize;
    let mut bracket_open = 0usize;
    let mut bracket_close = 0usize;
    let mut brace_open = 0usize;
    let mut brace_close = 0usize;
    for &b in raw.as_bytes() {
        match b {
            b'(' => paren_open += 1,
            b')' => paren_close += 1,
            b'[' => bracket_open += 1,
            b']' => bracket_close += 1,
            b'{' => brace_open += 1,
            b'}' => brace_close += 1,
            _ => {}
        }
    }

    while let Some(ch) = raw.chars().next_back() {
        let drop_last = match ch {
            '.' | ',' | ';' | ':' | '!' | '?' | '。' | '，' | '；' | '！' | '？' | '、' | '>'
            | '"' | '\'' => true,
            ')' if paren_close > paren_open => {
                paren_close -= 1;
                true
            }
            '(' if paren_open > paren_close => {
                paren_open -= 1;
                true
            }
            ']' if bracket_close > bracket_open => {
                bracket_close -= 1;
                true
            }
            '[' if bracket_open > bracket_close => {
                bracket_open -= 1;
                true
            }
            '}' if brace_close > brace_open => {
                brace_close -= 1;
                true
            }
            '{' if brace_open > brace_close => {
                brace_open -= 1;
                true
            }
            _ => false,
        };
        if drop_last {
            raw = raw.strip_suffix(ch).unwrap_or("");
        } else {
            break;
        }
    }
    raw
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn parse_route_tags_and_context() {
        let inv = parse(Request {
            msg: "/g#concise#vs:claude<12> summarize this".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(inv.name, "g");
        assert!(inv.tags.has_bare("concise"));
        assert_eq!(inv.tags.first("vs"), Some("claude"));
        assert_eq!(inv.context, ContextDirective::Fixed(12));
        assert_eq!(inv.msg, "summarize this");
        assert!(!inv.escaped);
    }

    #[test]
    fn parse_escape_locale_ordering_and_errors() {
        let esc = parse(Request {
            msg: "# ping".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(esc.escaped);
        assert_eq!(esc.msg, "ping");

        let inv_repeated = parse(Request {
            msg: "/g#zh#en#zh hi".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(inv_repeated.tags.locale(), Some(Locale::Zh));
        assert!(BuiltinTag::is_reserved_key("CONTEXT"));
        assert!(
            inv_repeated
                .tags
                .has_builtin(BuiltinTag::Locale(Locale::Zh))
        );

        let err_range = parse(Request {
            msg: "/g<43> hi".to_string(),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err_range.render(Locale::Zh).contains("0~42"));
        assert!(err_range.render(Locale::En).contains("between 0 and 42"));

        let err_fmt = parse(Request {
            msg: "/g#lang:english<abc> hi".to_string(),
            ..Default::default()
        })
        .unwrap_err();
        assert!(
            err_fmt
                .render(Locale::En)
                .contains("Invalid context length format")
        );

        assert_eq!(peek_raw_header_locale("/g#en<abc> hi"), Some(Locale::En));
        assert_eq!(peek_raw_header_locale("/g#en<10 hi"), Some(Locale::En));
        assert_eq!(peek_raw_header_locale("/g#en>> hi"), Some(Locale::En));
        assert_eq!(peek_raw_header_locale("/g#en<10>foo hi"), Some(Locale::En));
        assert_eq!(
            peek_raw_header_locale("/x#lang:zh-CN<99> hi"),
            Some(Locale::Zh)
        );
        assert_eq!(peek_raw_header_locale("plain text"), None);
    }

    #[test]
    fn non_ascii_image_fields_do_not_panic() {
        let inv = parse(Request {
            msg: "hello".to_string(),
            image: "未找到图片".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(inv.attachment.is_none());
    }

    #[test]
    fn extract_urls_balances_parens_brackets_and_cjk_authority() {
        let urls = extract_urls(
            "see https://en.wikipedia.org/wiki/Rust_(programming_language).",
            "and https://example.com/a, https://en.wikipedia.org/wiki/Rust_(programming_language)!",
        );
        assert_eq!(
            urls,
            vec![
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
                "https://example.com/a"
            ]
        );
        let huge = format!("https://example.com/(a){}", ")".repeat(20_000));
        assert_eq!(trim_trailing_url_punct(&huge), "https://example.com/(a)");

        assert_eq!(
            extract_urls(
                "[https://a.com](https://b.com) [url]https://c.com[/url]",
                ""
            ),
            vec!["https://a.com", "https://b.com", "https://c.com"]
        );
        assert_eq!(
            extract_urls("(https://a.com)(https://b.com)", ""),
            vec!["https://a.com", "https://b.com"]
        );
        assert_eq!(
            extract_urls("https://api.example.com/v1?filter[id]=1&tags[0]=rust", ""),
            vec!["https://api.example.com/v1?filter[id]=1&tags[0]=rust"]
        );
        assert_eq!(
            extract_urls(
                "https://example.com总结一下 https://example.com:8080总结一下",
                ""
            ),
            vec!["https://example.com", "https://example.com:8080"]
        );
        assert_eq!(
            extract_urls("https://zh.wikipedia.org/wiki/编程", ""),
            vec!["https://zh.wikipedia.org/wiki/编程"]
        );
        assert_eq!(
            extract_urls("http://[::1]:8080/path?q=1,https://next.example/ok", ""),
            vec!["http://[::1]:8080/path?q=1", "https://next.example/ok"]
        );

        let inv = parse(Request {
            msg: "/g#zh#lang:en hello".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(inv.tags.locale(), Some(Locale::En));

        let inv_bad_lang = parse(Request {
            msg: "/g#lang:en#lang:bogus hello".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(inv_bad_lang.tags.locale(), Some(Locale::En));

        let inv_labeled = parse(Request {
            msg: "/g#en#zh#en:foo hello".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(inv_labeled.tags.locale(), Some(Locale::Zh));
        assert_eq!(peek_raw_header_locale("/g#en>foo hi"), Some(Locale::En));
        assert_eq!(
            peek_raw_header_locale("/g#en#lang:zh>foo hi"),
            Some(Locale::Zh)
        );

        let inv_case = parse(Request {
            msg: "/g#VS:claude#Judge:gpt5 hello".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(inv_case.tags.has_ignore_ascii_case("vs"));
        assert_eq!(
            inv_case
                .tags
                .values_ignore_ascii_case("VS")
                .collect::<Vec<_>>(),
            vec!["claude"]
        );
        assert_eq!(inv_case.tags.first_ignore_ascii_case("judge"), Some("gpt5"));

        assert_eq!(
            extract_urls("", "Https://example.com/article"),
            vec!["Https://example.com/article"]
        );
        assert_eq!(
            extract_urls("", "https://a.com,Https://b.com"),
            vec!["https://a.com", "Https://b.com"]
        );
        assert_eq!(
            extract_urls("http://user:pass@[::1]:8080/path", ""),
            vec!["http://user:pass@[::1]:8080/path"]
        );
    }

    #[test]
    fn bare_lang_tag_does_not_promote_or_clobber_locale() {
        let bare = parse(Request {
            msg: "/g#lang hello".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(bare.tags.has("lang"));
        assert_eq!(bare.tags.locale(), None);

        let after_explicit = parse(Request {
            msg: "/g#en#lang hello".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(after_explicit.tags.has("lang"));
        assert_eq!(after_explicit.tags.locale(), Some(Locale::En));

        let before_explicit = parse(Request {
            msg: "/g#lang#zh hello".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(before_explicit.tags.locale(), Some(Locale::Zh));

        let merged = after_explicit.tags.merge(&bare.tags);
        assert_eq!(merged.locale(), Some(Locale::En));
    }

    #[test]
    fn peek_locale_and_extract_urls_handle_modifiers_and_parens() {
        assert_eq!(peek_raw_header_locale("/g<10>#en hi"), Some(Locale::En));
        assert_eq!(peek_raw_header_locale("/g>#en hi"), Some(Locale::En));
        assert_eq!(
            peek_raw_header_locale("/g<abc>#lang:en hi"),
            Some(Locale::En)
        );
        assert_eq!(peek_raw_header_locale("/g#zh<10>#en hi"), Some(Locale::En));

        assert_eq!(
            extract_urls("", "https://example.com(说明)"),
            vec!["https://example.com"]
        );
        assert_eq!(
            extract_urls("", "https://example.com(note)"),
            vec!["https://example.com"]
        );
        assert_eq!(
            extract_urls("", "https://a.com(https://b.com)"),
            vec!["https://a.com", "https://b.com"]
        );
        assert_eq!(extract_urls("", "https://("), Vec::<String>::new());
        assert_eq!(
            extract_urls("", "https://example.com/path( note)"),
            vec!["https://example.com/path"]
        );
    }

    #[test]
    fn dsl_header_and_tag_bounds() {
        // Oversized plain messages (non-DSL head) must pass without HeaderTooLong error.
        let huge_plain = "hello ".repeat(2000);
        let plain_inv = parse(Request {
            msg: huge_plain.clone(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(plain_inv.msg, huge_plain);

        // Oversized DSL header must return InvalidInput.
        let huge_hdr = format!("/{}", "a".repeat(MAX_DSL_HEADER_BYTES));
        assert_eq!(peek_raw_header_locale(&huge_hdr), None);
        let err_hdr = parse(Request {
            msg: huge_hdr,
            ..Default::default()
        })
        .unwrap_err();
        assert_eq!(err_hdr.kind(), ErrorKind::InvalidInput);

        // Excessive tags must return InvalidInput.
        let mut many_tags = String::from("/cmd");
        for i in 0..=100 {
            let _ = write!(many_tags, "#{i}");
        }
        let err_tags = parse(Request {
            msg: many_tags,
            ..Default::default()
        })
        .unwrap_err();
        assert_eq!(err_tags.kind(), ErrorKind::InvalidInput);

        // Excess label values under a single key must return InvalidInput.
        let mut many_vals = String::from("/cmd");
        for i in 0..=MAX_TAG_VALUES_PER_KEY {
            let _ = write!(many_vals, "#k:{i}");
        }
        assert_eq!(
            parse(Request {
                msg: many_vals,
                ..Default::default()
            })
            .unwrap_err()
            .kind(),
            ErrorKind::InvalidInput
        );

        let cli_inv = parse(Request {
            msg: "/ping".to_string(),
            trusted_cli: true,
            ..Default::default()
        })
        .unwrap();
        assert!(cli_inv.trusted_cli);
    }

    proptest! {
        #[test]
        fn parse_format_retract_invariant(
            name in "[a-z0-9_-]{0,8}",
            tag in "[a-z0-9]{1,6}",
            val in "[a-z0-9]{1,6}",
            ctx in 0u8..=42u8,
            use_ctx in any::<bool>(),
            msg in "[a-zA-Z0-9 \\u{4e00}-\\u{4e20}]{0,24}",
        ) {
            let mut tags = TagSetBuilder::new();
            tags.add_bare(&tag);
            tags.add_label("k", &val);
            let prefix = if name.is_empty() { String::new() } else { format!("/{name}") };
            let ctx_suffix = if use_ctx { format!("<{ctx}>") } else { String::new() };
            let req_msg = format!("{prefix}#{tag}#k:{val}{ctx_suffix}");
            let full = if msg.trim().is_empty() {
                req_msg
            } else {
                format!("{req_msg} {}", msg.trim_start())
            };
            let mut inv1 = parse(Request { msg: full, ..Default::default() }).unwrap();
            let rendered = format_invocation(&inv1);
            let inv2 = parse(Request { msg: rendered.clone(), ..Default::default() }).unwrap();
            inv1.raw_msg = rendered.clone();
            prop_assert_eq!(&inv1, &inv2);
            prop_assert_eq!(format_invocation(&inv2), rendered);
        }

        #[test]
        fn dsl_and_url_scanners_never_panic_on_arbitrary_utf8(
            ref_text in "\\PC{0,64}",
            msg in "\\PC{0,96}",
        ) {
            let _ = peek_raw_header_locale(&msg);
            let _ = parse(Request {
                msg: msg.clone(),
                ref_text: ref_text.clone(),
                ..Default::default()
            });
            let _ = extract_urls(&ref_text, &msg);
        }
    }
}
