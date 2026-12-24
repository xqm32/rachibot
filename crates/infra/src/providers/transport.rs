//! Shared transcript normalization, SSE framing, streaming guards, and error helpers for AI providers.

use std::borrow::Cow;
use std::fmt;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use rb_core::error::extract_error_message_from_value;
use rb_core::media::normalize_mime;
use rb_core::str_ext::ends_with_ignore_ascii_case;
use rb_core::{DomainError, ErrorKind, Message, Part, Result, Role, Usage};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use smallvec::SmallVec;
use url::Url;

pub(crate) use crate::http::{HTTP_TEXT, map_decode_error, map_transport_error, missing_api_key};

pub(crate) fn estimate_base64_json_bytes(raw_bytes: usize) -> usize {
    if raw_bytes == 0 {
        return 0;
    }
    (raw_bytes / 3)
        .saturating_add(1)
        .saturating_mul(4)
        .saturating_add(64)
}

pub(crate) fn encode_json_with_capacity<T: Serialize>(
    val: &T,
    extra_capacity: usize,
    label: &str,
) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(1024usize.saturating_add(extra_capacity));
    serde_json::to_writer(&mut buf, val)
        .map_err(|e| DomainError::internal(format!("encode {label} request: {e}")))?;
    Ok(buf)
}

pub(crate) fn format_upstream_error_obj(service: &'static str, err_obj: &Value) -> DomainError {
    let msg = extract_error_message_from_value(err_obj);
    if msg.is_empty() {
        DomainError::i18n_tpl(
            ErrorKind::Unavailable,
            |loc| HTTP_TEXT.get(loc).upstream_request_failed,
            &[("service", service)],
        )
    } else {
        DomainError::unavailable(msg)
    }
}

/// Normalizes system instructions and multi-turn conversation messages into clean alternating turns:
/// - Hoists non-empty `instructions` and any `Role::System` text parts into returned system prompts.
/// - Drops `Role::Tool` and empty/whitespace-only turns with no valid media.
/// - Coalesces adjacent same-role (`User + User`, `Assistant + Assistant`) turns and adjacent text parts, joining them with `"\n\n"`.
pub(crate) fn normalize_transcript(
    instructions: &[String],
    messages: &[Message],
) -> (Vec<String>, Vec<Message>) {
    let mut sys: Vec<String> = instructions
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect();
    let mut turns: Vec<Message> = Vec::with_capacity(messages.len());

    for msg in messages {
        match msg.role {
            Role::System => {
                for part in &msg.parts {
                    if let Part::Text(t) = part
                        && !t.trim().is_empty()
                    {
                        sys.push(t.as_ref().to_string());
                    }
                }
            }
            Role::Tool => {}
            Role::User | Role::Assistant => {
                let mut kept: SmallVec<[Part; 1]> = SmallVec::with_capacity(msg.parts.len());
                for part in &msg.parts {
                    match part {
                        Part::Text(t) => {
                            if !t.trim().is_empty() {
                                if let Some(Part::Text(prev_t)) = kept.last_mut() {
                                    let merged = format!("{prev_t}\n\n{t}");
                                    *prev_t = std::sync::Arc::from(merged);
                                } else {
                                    kept.push(Part::Text(std::sync::Arc::clone(t)));
                                }
                            }
                        }
                        Part::File(file) => {
                            if !file.url.trim().is_empty() {
                                kept.push(part.clone());
                            }
                        }
                        Part::InlineFile(file) => {
                            if !file.data.is_empty() {
                                kept.push(part.clone());
                            }
                        }
                    }
                }
                if kept.is_empty() {
                    continue;
                }
                if let Some(prev) = turns.last_mut().filter(|p| p.role == msg.role) {
                    for part in kept {
                        match (prev.parts.last_mut(), part) {
                            (Some(Part::Text(prev_t)), Part::Text(next_t)) => {
                                let merged = format!("{prev_t}\n\n{next_t}");
                                *prev_t = std::sync::Arc::from(merged);
                            }
                            (_, other) => prev.parts.push(other),
                        }
                    }
                } else {
                    turns.push(Message {
                        role: msg.role,
                        parts: kept,
                    });
                }
            }
        }
    }

    (sys, turns)
}

pub(crate) fn default_filename_for_mime(mime: &str) -> &'static str {
    let norm = normalize_mime(mime);
    match norm.as_str() {
        "application/pdf" => "document.pdf",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => {
            "document.docx"
        }
        "application/msword" => "document.doc",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
            "document.pptx"
        }
        "application/vnd.ms-powerpoint" => "document.ppt",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "spreadsheet.xlsx",
        "application/vnd.ms-excel" => "spreadsheet.xls",
        "application/json" => "data.json",
        "text/csv" | "application/csv" => "data.csv",
        "text/markdown" => "document.md",
        "application/epub+zip" => "book.epub",
        "application/x-mobipocket-ebook" => "book.mobi",
        "image/jpeg" => "image.jpg",
        "image/png" => "image.png",
        "image/gif" => "image.gif",
        "image/webp" => "image.webp",
        "image/bmp" => "image.bmp",
        "image/tiff" => "image.tiff",
        m if m.starts_with("text/") => "document.txt",
        _ => "document.bin",
    }
}

fn sanitize_url_basename(segment: &str) -> Option<String> {
    let cleaned: String = segment
        .trim()
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '"' | '\\' | '/' | '\r' | '\n'))
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return None;
    }
    Some(cleaned.to_string())
}

/// Resolves a safe upload filename for an external `http(s)` or `data:` attachment URL.
/// Never derives filenames from `data:` URLs and guarantees `.pdf` suffix for `application/pdf`.
pub(crate) fn resolve_upload_filename(raw_url: &str, mime: &str) -> String {
    let norm = normalize_mime(mime);
    let fallback = default_filename_for_mime(&norm);
    let expected_ext = fallback.rsplit_once('.').map(|(_, ext)| ext);

    let Some(parsed) = Url::parse(raw_url).ok() else {
        return fallback.to_string();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return fallback.to_string();
    }
    let Some(segment) = parsed.path().rsplit('/').next() else {
        return fallback.to_string();
    };
    let Some(base) = sanitize_url_basename(segment) else {
        return fallback.to_string();
    };

    if norm == "application/pdf" {
        if ends_with_ignore_ascii_case(&base, ".pdf") {
            return base;
        }
        return format!("{base}.pdf");
    }

    let has_ascii_ext = base.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && (1..=5).contains(&ext.len())
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    });
    if has_ascii_ext {
        base
    } else if let Some(ext) = expected_ext.filter(|&e| e != "bin") {
        format!("{base}.{ext}")
    } else {
        base
    }
}

/// Tracks streamed provider output visibility, terminal completion markers, and upstream safety
/// blocks so partial or truncated streams always fail cleanly instead of committing incomplete text.
#[derive(Debug, Default)]
pub(crate) struct StreamFinishGuard {
    saw_visible_output: bool,
    saw_terminal: bool,
    safety_block: Option<DomainError>,
}

impl StreamFinishGuard {
    pub(crate) fn record_text(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.saw_visible_output = true;
        }
    }

    pub(crate) const fn record_image(&mut self) {
        self.saw_visible_output = true;
    }

    pub(crate) const fn record_terminal(&mut self) {
        self.saw_terminal = true;
    }

    pub(crate) fn record_safety_block(&mut self, err: DomainError) {
        if self.safety_block.is_none() {
            self.safety_block = Some(err);
        }
    }

    pub(crate) fn finish(
        self,
        service: &'static str,
        empty_err: impl FnOnce() -> DomainError,
    ) -> Result<()> {
        if let Some(err) = self.safety_block {
            return Err(err);
        }
        if !self.saw_visible_output {
            return Err(empty_err());
        }
        if !self.saw_terminal {
            return Err(DomainError::i18n_tpl(
                ErrorKind::Unavailable,
                |loc| HTTP_TEXT.get(loc).upstream_truncated,
                &[("service", service)],
            ));
        }
        Ok(())
    }
}

const MAX_SSE_STREAM_BYTES: usize = 64 << 20;
const SSE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Incremental SSE batch reader driving `resp.chunk()` through [`SseFrameParser`] without boxing the stream.
pub(crate) struct SseBatchReader {
    service: &'static str,
    resp: reqwest::Response,
    sse: SseFrameParser,
    total_bytes: usize,
    finished: bool,
}

impl SseBatchReader {
    pub(crate) fn new(service: &'static str, resp: reqwest::Response) -> Self {
        Self {
            service,
            resp,
            sse: SseFrameParser::default(),
            total_bytes: 0,
            finished: false,
        }
    }

    pub(crate) async fn next_batch<T>(
        &mut self,
        batch: &mut Vec<T>,
        mut parse: impl FnMut(&str, &mut Vec<T>) -> Result<()>,
    ) -> Result<bool> {
        batch.clear();
        let idle = tokio::time::sleep(SSE_IDLE_TIMEOUT);
        tokio::pin!(idle);
        while !self.finished {
            let next_item = tokio::select! {
                chunk = self.resp.chunk() => chunk,
                () = &mut idle => {
                    self.finished = true;
                    return Err(DomainError::i18n_tpl(
                        ErrorKind::Unavailable,
                        |loc| HTTP_TEXT.get(loc).upstream_timeout,
                        &[("service", self.service)],
                    ));
                }
            };
            match next_item {
                Ok(Some(chunk)) => {
                    idle.as_mut()
                        .reset(tokio::time::Instant::now() + SSE_IDLE_TIMEOUT);
                    self.total_bytes = self.total_bytes.saturating_add(chunk.len());
                    if self.total_bytes > MAX_SSE_STREAM_BYTES {
                        self.finished = true;
                        return Err(DomainError::bad_input(format!(
                            "{} sse stream exceeds {MAX_SSE_STREAM_BYTES} bytes limit",
                            self.service
                        )));
                    }
                    self.sse.for_each_data(&chunk, |raw| parse(raw, batch))?;
                    if self.sse.is_done() {
                        self.finished = true;
                        return Ok(!batch.is_empty());
                    }
                    if !batch.is_empty() {
                        return Ok(true);
                    }
                }
                Ok(None) => {
                    self.finished = true;
                    std::mem::take(&mut self.sse).finish_with(|tail| parse(tail, batch))?;
                    return Ok(!batch.is_empty());
                }
                Err(e) => {
                    self.finished = true;
                    return Err(map_transport_error(self.service, &e));
                }
            }
        }
        Ok(false)
    }
}

/// Zero-allocation, `Send`-safe handler for [`drive_sse_stream`].
pub(crate) trait SseHandler: Send {
    type Item: Send;

    fn parse(&mut self, raw: &str, out: &mut Vec<Self::Item>) -> Result<()>;

    fn emit(
        &mut self,
        item: Self::Item,
        tx: &tokio::sync::mpsc::Sender<Result<crate::providers::ProviderEvent>>,
    ) -> impl std::future::Future<Output = std::ops::ControlFlow<Option<DomainError>>> + Send;
}

/// Shared SSE batch-pump driving [`SseBatchReader`] until EOF, error, or early break.
/// Returns `Some(saw_done)` when the stream reached EOF cleanly, or `None` on error/early break.
pub(crate) async fn drive_sse_stream<H: SseHandler>(
    service: &'static str,
    resp: reqwest::Response,
    tx: &tokio::sync::mpsc::Sender<Result<crate::providers::ProviderEvent>>,
    handler: &mut H,
) -> Option<bool> {
    let mut reader = SseBatchReader::new(service, resp);
    let mut batch: Vec<H::Item> = Vec::with_capacity(8);
    loop {
        match reader
            .next_batch(&mut batch, |raw, out| handler.parse(raw, out))
            .await
        {
            Ok(true) => {
                for item in batch.drain(..) {
                    if let std::ops::ControlFlow::Break(maybe_err) = handler.emit(item, tx).await {
                        if let Some(err) = maybe_err {
                            let _ = tx.send(Err(err)).await;
                        }
                        return None;
                    }
                }
            }
            Ok(false) => return Some(reader.sse.is_done()),
            Err(err) => {
                let _ = tx.send(Err(err)).await;
                return None;
            }
        }
    }
}

/// Incremental SIMD-accelerated SSE `data:` frame extractor operating over raw byte chunks.
///
/// Supports UTF-8 BOM stripping on the initial line, LF/CRLF/CR line endings split across chunks,
/// multi-line `data:` event accumulation dispatched on blank lines, immediate `[DONE]` stream
/// termination, zero-copy fast path for complete single-line events, `32 MiB` frame bounding,
/// and failing on unterminated partial lines on EOF.
#[derive(Debug, Default)]
pub(crate) struct SseFrameParser {
    line_buf: Vec<u8>,
    event_buf: Vec<u8>,
    has_event_data: bool,
    started: bool,
    done: bool,
    skip_lf: bool,
}

const MAX_SSE_FRAME_BYTES: usize = 32 << 20;
const MAX_RETAINED_SSE_BUF: usize = 256 * 1024;
const SHRINK_TO_SSE_BUF: usize = 8 * 1024;

fn dispatch_payload(payload: &[u8], f: &mut impl FnMut(&str) -> Result<()>) -> Result<()> {
    if let Ok(valid) = std::str::from_utf8(payload) {
        f(valid)
    } else {
        let owned = String::from_utf8_lossy(payload);
        f(owned.as_ref())
    }
}

impl SseFrameParser {
    pub(crate) const fn is_done(&self) -> bool {
        self.done
    }

    fn reset_buf(buf: &mut Vec<u8>) {
        buf.clear();
        if buf.capacity() > MAX_RETAINED_SSE_BUF {
            buf.shrink_to(SHRINK_TO_SSE_BUF);
        }
    }

    fn flush_event(&mut self, mut f: impl FnMut(&str) -> Result<()>) -> Result<()> {
        if !self.has_event_data {
            return Ok(());
        }
        let payload = self.event_buf.trim_ascii();
        let res = if payload == b"[DONE]" {
            self.done = true;
            Ok(())
        } else if payload.is_empty() {
            Ok(())
        } else {
            dispatch_payload(payload, &mut f)
        };
        self.has_event_data = false;
        Self::reset_buf(&mut self.event_buf);
        res
    }

    fn process_complete_line(
        &mut self,
        raw_line: &[u8],
        next_is_blank: bool,
        mut f: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        if self.done {
            return Ok(());
        }
        let mut line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if !self.started {
            self.started = true;
            if let Some(after_bom) = line.strip_prefix(b"\xef\xbb\xbf") {
                line = after_bom;
            }
        }
        if line.is_empty() {
            return self.flush_event(f);
        }
        let Some(raw_data) = line.strip_prefix(b"data:") else {
            return Ok(());
        };
        let field_val = raw_data.strip_prefix(b" ").unwrap_or(raw_data);
        if !self.has_event_data {
            let trimmed = field_val.trim_ascii();
            if trimmed == b"[DONE]" {
                self.done = true;
                return Ok(());
            }
            if next_is_blank {
                return if trimmed.is_empty() {
                    Ok(())
                } else {
                    dispatch_payload(trimmed, &mut f)
                };
            }
        }
        let extra = usize::from(self.has_event_data) + field_val.len();
        if self.event_buf.len().saturating_add(extra) > MAX_SSE_FRAME_BYTES {
            self.has_event_data = false;
            Self::reset_buf(&mut self.event_buf);
            return Err(DomainError::bad_input(format!(
                "sse frame exceeds {MAX_SSE_FRAME_BYTES} bytes limit"
            )));
        }
        if self.has_event_data {
            self.event_buf.push(b'\n');
        }
        self.event_buf.extend_from_slice(field_val);
        self.has_event_data = true;
        Ok(())
    }

    fn consume_eol(&mut self, slice: &[u8], eol_pos: usize) -> usize {
        let delim = slice[eol_pos];
        let mut next = eol_pos + 1;
        if delim == b'\r' {
            if slice.get(next) == Some(&b'\n') {
                next += 1;
            } else if next == slice.len() {
                self.skip_lf = true;
            }
        }
        next
    }

    fn process_zero_copy(
        &mut self,
        slice: &[u8],
        mut f: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        let mut cursor = 0;
        while !self.done
            && let Some(rel) = memchr::memchr2(b'\r', b'\n', &slice[cursor..])
        {
            let line_end = cursor + rel;
            let line = &slice[cursor..line_end];
            if line.len() > MAX_SSE_FRAME_BYTES {
                return Err(DomainError::bad_input(format!(
                    "sse frame exceeds {MAX_SSE_FRAME_BYTES} bytes limit"
                )));
            }
            cursor = self.consume_eol(slice, line_end);
            let next_is_blank = slice.get(cursor).is_some_and(|&b| b == b'\n' || b == b'\r');
            if let Err(e) = self.process_complete_line(line, next_is_blank, &mut f) {
                if !self.done && cursor < slice.len() {
                    let rem = slice.len() - cursor;
                    if rem <= MAX_SSE_FRAME_BYTES {
                        self.line_buf.extend_from_slice(&slice[cursor..]);
                    }
                }
                return Err(e);
            }
        }
        if !self.done && cursor < slice.len() {
            let tail = &slice[cursor..];
            if tail.len() > MAX_SSE_FRAME_BYTES {
                return Err(DomainError::bad_input(format!(
                    "sse frame exceeds {MAX_SSE_FRAME_BYTES} bytes limit"
                )));
            }
            self.line_buf.extend_from_slice(tail);
        }
        Ok(())
    }

    pub(crate) fn for_each_data(
        &mut self,
        chunk: &[u8],
        mut f: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        if self.done || chunk.is_empty() {
            return Ok(());
        }
        let mut slice = chunk;
        if self.skip_lf {
            self.skip_lf = false;
            if let Some(rest) = slice.strip_prefix(b"\n") {
                slice = rest;
                if slice.is_empty() {
                    return Ok(());
                }
            }
        }
        if self.line_buf.is_empty() {
            return self.process_zero_copy(slice, f);
        }

        let Some(eol) = memchr::memchr2(b'\r', b'\n', slice) else {
            if self.line_buf.len().saturating_add(slice.len()) > MAX_SSE_FRAME_BYTES {
                Self::reset_buf(&mut self.line_buf);
                return Err(DomainError::bad_input(format!(
                    "sse frame exceeds {MAX_SSE_FRAME_BYTES} bytes limit"
                )));
            }
            self.line_buf.extend_from_slice(slice);
            return Ok(());
        };

        if self.line_buf.len().saturating_add(eol) > MAX_SSE_FRAME_BYTES {
            Self::reset_buf(&mut self.line_buf);
            return Err(DomainError::bad_input(format!(
                "sse frame exceeds {MAX_SSE_FRAME_BYTES} bytes limit"
            )));
        }

        self.line_buf.extend_from_slice(&slice[..eol]);
        let next_cur = self.consume_eol(slice, eol);
        let mut owned_line = std::mem::take(&mut self.line_buf);
        let next_is_blank = slice
            .get(next_cur)
            .is_some_and(|&b| b == b'\n' || b == b'\r');
        let emit_res = self.process_complete_line(&owned_line, next_is_blank, &mut f);
        Self::reset_buf(&mut owned_line);
        self.line_buf = owned_line;
        if let Err(err) = emit_res {
            if !self.done
                && next_cur < slice.len()
                && (slice.len() - next_cur) <= MAX_SSE_FRAME_BYTES
            {
                self.line_buf.extend_from_slice(&slice[next_cur..]);
            }
            return Err(err);
        }

        if !self.done && next_cur < slice.len() {
            self.process_zero_copy(&slice[next_cur..], f)?;
        }
        Ok(())
    }

    pub(crate) fn finish_with(mut self, f: impl FnMut(&str) -> Result<()>) -> Result<()> {
        if self.done {
            return Ok(());
        }
        let has_unterminated = !self.line_buf.trim_ascii().is_empty();
        Self::reset_buf(&mut self.line_buf);
        if has_unterminated {
            return Err(DomainError::unavailable(
                "sse stream ended with unterminated frame",
            ));
        }
        self.flush_event(f)
    }
}

fn write_base64(f: &mut fmt::Formatter<'_>, data: &[u8]) -> fmt::Result {
    // 3072 is divisible by 3, so full chunks encode without '=' padding into 4096 bytes.
    let mut out = [0_u8; 4096];
    for chunk in data.chunks(3072) {
        let written = STANDARD
            .encode_slice(chunk, &mut out)
            .map_err(|_| fmt::Error)?;
        let encoded = std::str::from_utf8(&out[..written]).map_err(|_| fmt::Error)?;
        f.write_str(encoded)?;
    }
    Ok(())
}

/// Streams raw bytes as a single standard-Base64 JSON string without intermediate `String` allocation.
#[derive(Clone, Copy)]
pub(crate) struct Base64Json<'a>(pub(crate) &'a [u8]);

impl fmt::Display for Base64Json<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_base64(f, self.0)
    }
}

impl Serialize for Base64Json<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// Streams raw bytes as a `data:<mime>;base64,<data>` JSON string without intermediate `String`s.
#[derive(Clone, Copy)]
pub(crate) struct DataUrlBase64Json<'a> {
    pub(crate) media_type: &'a str,
    pub(crate) data: &'a [u8],
}

impl fmt::Display for DataUrlBase64Json<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "data:{};base64,", self.media_type)?;
        write_base64(f, self.data)
    }
}

impl Serialize for DataUrlBase64Json<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

pub(crate) enum MediaBytes<'a> {
    Borrowed(&'a [u8]),
    Owned(Bytes),
}

impl MediaBytes<'_> {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Borrowed(b) => b,
            Self::Owned(b) => b.as_ref(),
        }
    }
}

impl Serialize for MediaBytes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        Base64Json(self.as_slice()).serialize(serializer)
    }
}

pub(crate) enum MediaPayloadOut<'a> {
    Url(Cow<'a, str>),
    InlineDataUrl {
        media_type: String,
        data: MediaBytes<'a>,
    },
}

impl Serialize for MediaPayloadOut<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Url(u) => serializer.serialize_str(u.as_ref()),
            Self::InlineDataUrl { media_type, data } => DataUrlBase64Json {
                media_type,
                data: data.as_slice(),
            }
            .serialize(serializer),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct StreamOptionsOut {
    pub(crate) include_usage: bool,
}

rb_core::json_struct! {
    pub(crate) struct CompletionUsage {
        prompt_tokens: u64,
        completion_tokens: u64,
        total_tokens: u64,
        completion_tokens_details: Option<CompletionTokensDetails>,
        cost: Option<f64>,
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CompletionTokensDetails {
    reasoning_tokens: Option<u64>,
}

impl CompletionUsage {
    pub(crate) fn into_domain(self) -> Usage {
        Usage {
            input_tokens: self.prompt_tokens,
            output_tokens: self.completion_tokens,
            reasoning_tokens: self
                .completion_tokens_details
                .and_then(|d| d.reasoning_tokens)
                .unwrap_or(0),
            total_tokens: self.total_tokens,
            cost: self.cost,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_transcript_hoists_system_drops_empty_and_merges_same_role() {
        let inst = vec!["base inst".to_string(), "   ".to_string()];
        let msgs = vec![
            Message {
                role: Role::System,
                parts: smallvec::smallvec![Part::text("extra system")],
            },
            Message {
                role: Role::User,
                parts: smallvec::smallvec![Part::text("first user")],
            },
            Message {
                role: Role::Tool,
                parts: smallvec::smallvec![Part::text("ignored tool")],
            },
            Message {
                role: Role::Assistant,
                parts: smallvec::smallvec![Part::text("   \n  ")],
            },
            Message {
                role: Role::User,
                parts: smallvec::smallvec![Part::text("second user")],
            },
            Message {
                role: Role::Assistant,
                parts: smallvec::smallvec![Part::text("reply one")],
            },
            Message {
                role: Role::Assistant,
                parts: smallvec::smallvec![Part::text("reply two")],
            },
        ];

        let (sys, turns) = normalize_transcript(&inst, &msgs);
        assert_eq!(sys, vec!["base inst", "extra system"]);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].role, Role::User);
        assert_eq!(
            turns[0].parts.as_slice(),
            &[Part::text("first user\n\nsecond user")]
        );
        assert_eq!(turns[1].role, Role::Assistant);
        assert_eq!(
            turns[1].parts.as_slice(),
            &[Part::text("reply one\n\nreply two")]
        );
    }

    #[test]
    fn resolve_upload_filename_guards_data_urls_and_enforces_pdf_ext() {
        assert_eq!(
            resolve_upload_filename("https://arxiv.org/pdf/2401.00001v1", "application/pdf"),
            "2401.00001v1.pdf"
        );
        assert_eq!(
            resolve_upload_filename("https://arxiv.org/pdf/0601001", "application/pdf"),
            "0601001.pdf"
        );
        assert_eq!(
            resolve_upload_filename(
                "https://example.com/files/report.PDF?dl=1",
                "application/pdf"
            ),
            "report.PDF"
        );
        assert_eq!(
            resolve_upload_filename("data:application/pdf;base64,JVBERi0x", "application/pdf"),
            "document.pdf"
        );
        assert_eq!(
            resolve_upload_filename("data:text/plain,hello.world", "text/plain"),
            "document.txt"
        );
        assert_eq!(
            resolve_upload_filename("https://example.com/img?x=1", "image/png"),
            "img.png"
        );
    }

    #[test]
    fn stream_finish_guard_prioritizes_safety_block_over_partial_output() {
        let mut g = StreamFinishGuard::default();
        g.record_text("   ");
        assert!(
            g.finish("Test", || DomainError::unavailable("empty"))
                .is_err()
        );

        let mut g2 = StreamFinishGuard::default();
        g2.record_text("partial safe prefix");
        g2.record_safety_block(DomainError::bad_input("blocked mid-stream"));
        let err = g2
            .finish("Test", || DomainError::unavailable("empty"))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.user_message().contains("blocked mid-stream"));

        let mut g3 = StreamFinishGuard::default();
        g3.record_image();
        g3.record_terminal();
        assert!(
            g3.finish("Test", || DomainError::unavailable("empty"))
                .is_ok()
        );
    }

    #[test]
    fn sse_parser_handles_split_chunks_and_done() {
        let mut p = SseFrameParser::default();
        let mut events = Vec::new();
        p.for_each_data(b": keepalive\n\ndata: {\"a\":1", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, Vec::<String>::new());

        p.for_each_data(b"}\r\n\ndata: [DONE]\n", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        p.finish_with(|s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, vec![r#"{"a":1}"#.to_string()]);
    }

    #[test]
    fn sse_parser_handles_split_multibyte_utf8_chunks() {
        let mut p = SseFrameParser::default();
        let line = b"data: {\"text\":\"\xe4\xb8\xad\xe6\x96\x87\"}\n\n";
        let split = 17; // splits inside '中' (\xe4 \xb8 \xad)
        let mut events = Vec::new();
        p.for_each_data(&line[..split], |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, Vec::<String>::new());

        p.for_each_data(&line[split..], |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, vec![r#"{"text":"中文"}"#.to_string()]);
    }

    #[test]
    fn sse_parser_fast_path_and_shrinks_after_large_frame() {
        let mut p = SseFrameParser::default();
        let mut events = Vec::new();
        p.for_each_data(b"data: one\n\ndata: two\n\n", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, vec!["one", "two"]);
        assert_eq!(p.line_buf.capacity(), 0);
        assert_eq!(p.event_buf.capacity(), 0);

        let big_payload = "x".repeat(300 * 1024);
        let half = format!("data: {}", big_payload.get(..160 * 1024).unwrap());
        let rest = format!("{}\n\n", big_payload.get(160 * 1024..).unwrap());
        p.for_each_data(half.as_bytes(), |_| Ok(())).unwrap();
        assert!(p.line_buf.capacity() >= 160 * 1024);
        let mut got = String::new();
        p.for_each_data(rest.as_bytes(), |s| {
            got = s.to_string();
            Ok(())
        })
        .unwrap();
        assert_eq!(got.len(), 300 * 1024);
        assert!(p.line_buf.capacity() <= SHRINK_TO_SSE_BUF);
        assert!(p.event_buf.capacity() <= SHRINK_TO_SSE_BUF);
    }

    #[test]
    fn sse_parser_rejects_oversized_incomplete_frame() {
        let mut p = SseFrameParser::default();
        let chunk = vec![b'a'; 16 << 20];
        p.for_each_data(&chunk, |_| Ok(())).unwrap();
        p.for_each_data(&chunk, |_| Ok(())).unwrap();
        let err = p.for_each_data(b"overflow", |_| Ok(())).unwrap_err();
        assert!(err.user_message().contains("exceeds"));
    }

    #[test]
    fn streaming_base64_json_matches_standard_encoder() {
        for len in [0, 1, 2, 3, 3071, 3072, 3073, 10_000] {
            let input: Vec<u8> = (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect();
            let expected = serde_json::to_string(&STANDARD.encode(&input)).unwrap();
            let actual = serde_json::to_string(&Base64Json(&input)).unwrap();
            assert_eq!(actual, expected, "mismatch for Base64Json len={len}");

            let expected_data_url = serde_json::to_string(&format!(
                "data:image/png;base64,{}",
                STANDARD.encode(&input)
            ))
            .unwrap();
            let actual_data_url = serde_json::to_string(&DataUrlBase64Json {
                media_type: "image/png",
                data: &input,
            })
            .unwrap();
            assert_eq!(
                actual_data_url, expected_data_url,
                "mismatch for DataUrlBase64Json len={len}"
            );
        }
    }

    #[test]
    fn sse_parser_rejects_oversized_trailing_chunk_after_newline() {
        let mut p = SseFrameParser::default();
        let mut events = Vec::new();
        p.for_each_data(b"data: par", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, Vec::<String>::new());

        let mut chunk = b"tial\n\ndata: ".to_vec();
        chunk.resize(chunk.len() + (32 << 20) + 16, b'x');
        let err = p
            .for_each_data(&chunk, |s| {
                events.push(s.to_string());
                Ok(())
            })
            .unwrap_err();
        assert_eq!(events, vec!["partial"]);
        assert!(err.user_message().contains("exceeds"));
    }

    #[test]
    fn sse_parser_strips_utf8_bom_on_first_frame() {
        let mut p = SseFrameParser::default();
        let mut events = Vec::new();
        p.for_each_data(b"\xEF\xBB", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, Vec::<String>::new());

        p.for_each_data(b"\xBFdata: first\n\ndata: second\n\n", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, vec!["first", "second"]);
    }

    #[test]
    fn sse_parser_accumulates_multiline_data_events() {
        let mut p = SseFrameParser::default();
        let mut events = Vec::new();
        p.for_each_data(b"event: message\ndata: line1\ndata: line2\n\n", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        p.for_each_data(b"data: partA\n", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, vec!["line1\nline2"]);

        p.for_each_data(b"data: partB\n\n", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, vec!["line1\nline2", "partA\npartB"]);
    }

    #[tokio::test]
    async fn sse_batch_reader_terminates_immediately_on_done_without_eof() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut chunk = [0u8; 1024];
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
            }
            let payload = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"n\":1}\n\ndata: [DONE]\n\n";
            sock.write_all(payload).await.unwrap();
            sock.flush().await.unwrap();
            // Keep socket open without sending EOF until the client finishes.
            let _ = done_rx.await;
        });

        let resp = crate::test_support::shared_http()
            .unwrap()
            .trusted
            .get(format!("http://{addr}/stream"))
            .send()
            .await
            .unwrap();
        let mut reader = SseBatchReader::new("OpenAI", resp);
        let mut batch = Vec::new();
        let mut events = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while reader
                .next_batch(&mut batch, |raw, out| {
                    out.push(raw.to_string());
                    Ok(())
                })
                .await
                .unwrap()
            {
                events.append(&mut batch);
            }
        })
        .await
        .unwrap();

        let _ = done_tx.send(());
        srv.await.unwrap();
        assert_eq!(events, vec![r#"{"n":1}"#]);
    }

    #[test]
    fn completion_usage_tolerates_null_fields() {
        let parsed: CompletionUsage = serde_json::from_str(
            r#"{"prompt_tokens":null,"completion_tokens":null,"total_tokens":null}"#,
        )
        .unwrap();
        let domain = parsed.into_domain();
        assert_eq!(domain.input_tokens, 0);
        assert_eq!(domain.output_tokens, 0);
        assert_eq!(domain.total_tokens, 0);
    }

    #[test]
    fn sse_parser_handles_crlf_splits_bare_cr_and_unterminated_eof() {
        let mut p = SseFrameParser::default();
        let mut events = Vec::new();
        for chunk in [
            b"data: one\r".as_slice(),
            b"\n\r\n".as_slice(),
            b"data: two\r\rdata: thr".as_slice(),
            b"ee\n".as_slice(),
        ] {
            p.for_each_data(chunk, |s| {
                events.push(s.to_string());
                Ok(())
            })
            .unwrap();
        }
        // Completed newline-terminated `has_event_data` (`three`) flushes cleanly when `line_buf` is empty.
        p.finish_with(|s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, vec!["one", "two", "three"]);

        // Unterminated partial line at EOF must fail instead of silently truncating.
        let mut truncated = SseFrameParser::default();
        truncated
            .for_each_data(b"data: unterminated", |_| Ok(()))
            .unwrap();
        let err = truncated.finish_with(|_| Ok(())).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unavailable);
    }

    #[test]
    fn stream_finish_guard_rejects_missing_terminal_marker() {
        let mut g = StreamFinishGuard::default();
        g.record_text("partial reply");
        let err = g
            .finish("Test", || DomainError::unavailable("empty"))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unavailable);

        let mut g_ok = StreamFinishGuard::default();
        g_ok.record_text("complete reply");
        g_ok.record_terminal();
        g_ok.finish("Test", || DomainError::unavailable("empty"))
            .unwrap();
    }
}
