//! Shared SSE framing and upstream error classification helpers for AI providers.

use std::borrow::Cow;
use std::fmt;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use rb_core::error::extract_error_message_from_value;
use rb_core::{DomainError, ErrorKind, Result, Usage};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

pub(crate) use crate::infra::http::{
    HTTP_TEXT, map_decode_error, map_http_status_error, map_transport_error, missing_api_key,
    read_bytes_limited,
};

pub(crate) const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

pub(crate) async fn read_error_body(resp: reqwest::Response) -> Bytes {
    read_bytes_limited(resp, MAX_ERROR_BODY_BYTES)
        .await
        .unwrap_or_default()
}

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

/// Incremental SIMD-accelerated SSE `data:` frame extractor operating over raw byte chunks.
///
/// Uses a zero-copy fast path when `buf` is empty, bounds any single SSE frame at `32 MiB`,
/// and shrinks transient spike buffers back down to `8 KiB` once a large inline-image frame finishes.
#[derive(Debug, Default)]
pub(crate) struct SseFrameParser {
    buf: Vec<u8>,
}

const MAX_SSE_FRAME_BYTES: usize = 32 << 20;
const MAX_RETAINED_SSE_BUF: usize = 256 * 1024;
const SHRINK_TO_SSE_BUF: usize = 8 * 1024;

fn emit_sse_line(mut line: &[u8], f: &mut impl FnMut(&str) -> Result<()>) -> Result<()> {
    if let Some(stripped) = line.strip_suffix(b"\r") {
        line = stripped;
    }
    let Some(raw_data) = line.strip_prefix(b"data:") else {
        return Ok(());
    };
    let payload = raw_data.trim_ascii();
    if payload.is_empty() || payload == b"[DONE]" {
        return Ok(());
    }
    if let Ok(valid) = std::str::from_utf8(payload) {
        f(valid)
    } else {
        let owned = String::from_utf8_lossy(payload);
        f(owned.as_ref())
    }
}

impl SseFrameParser {
    fn reset_buf(&mut self) {
        self.buf.clear();
        if self.buf.capacity() > MAX_RETAINED_SSE_BUF {
            self.buf.shrink_to(SHRINK_TO_SSE_BUF);
        }
    }

    fn process_zero_copy(
        &mut self,
        slice: &[u8],
        mut f: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        let mut cursor = 0;
        while let Some(rel) = memchr::memchr(b'\n', &slice[cursor..]) {
            let line_end = cursor + rel;
            let line = &slice[cursor..line_end];
            cursor = line_end + 1;
            if let Err(e) = emit_sse_line(line, &mut f) {
                if cursor < slice.len() {
                    let rem = slice.len() - cursor;
                    if rem <= MAX_SSE_FRAME_BYTES {
                        self.buf.extend_from_slice(&slice[cursor..]);
                    }
                }
                return Err(e);
            }
        }
        if cursor < slice.len() {
            let tail = &slice[cursor..];
            if tail.len() > MAX_SSE_FRAME_BYTES {
                return Err(DomainError::bad_input(format!(
                    "sse frame exceeds {MAX_SSE_FRAME_BYTES} bytes limit"
                )));
            }
            self.buf.extend_from_slice(tail);
        }
        Ok(())
    }

    pub(crate) fn for_each_data(
        &mut self,
        chunk: &[u8],
        mut f: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        if self.buf.is_empty() {
            return self.process_zero_copy(chunk, f);
        }

        let Some(nl) = memchr::memchr(b'\n', chunk) else {
            if self.buf.len().saturating_add(chunk.len()) > MAX_SSE_FRAME_BYTES {
                self.reset_buf();
                return Err(DomainError::bad_input(format!(
                    "sse frame exceeds {MAX_SSE_FRAME_BYTES} bytes limit"
                )));
            }
            self.buf.extend_from_slice(chunk);
            return Ok(());
        };

        if self.buf.len().saturating_add(nl) > MAX_SSE_FRAME_BYTES {
            self.reset_buf();
            return Err(DomainError::bad_input(format!(
                "sse frame exceeds {MAX_SSE_FRAME_BYTES} bytes limit"
            )));
        }

        self.buf.extend_from_slice(&chunk[..nl]);
        let emit_res = emit_sse_line(&self.buf, &mut f);
        self.reset_buf();
        if let Err(err) = emit_res {
            if nl + 1 < chunk.len() && (chunk.len() - (nl + 1)) <= MAX_SSE_FRAME_BYTES {
                self.buf.extend_from_slice(&chunk[nl + 1..]);
            }
            return Err(err);
        }

        if nl + 1 < chunk.len() {
            self.process_zero_copy(&chunk[nl + 1..], f)?;
        }
        Ok(())
    }

    pub(crate) fn finish_with(self, mut f: impl FnMut(&str) -> Result<()>) -> Result<()> {
        emit_sse_line(self.buf.trim_ascii(), &mut f)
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

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct CompletionUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    completion_tokens_details: Option<CompletionTokensDetails>,
    cost: Option<f64>,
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
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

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
        let line = b"data: {\"text\":\"\xe4\xb8\xad\xe6\x96\x87\"}\n";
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
        p.for_each_data(b"data: one\n\ndata: two\n", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, vec!["one", "two"]);
        assert_eq!(p.buf.capacity(), 0);

        let big_payload = "x".repeat(300 * 1024);
        let half = format!("data: {}", &big_payload[..160 * 1024]);
        let rest = format!("{}\n", &big_payload[160 * 1024..]);
        p.for_each_data(half.as_bytes(), |_| Ok(())).unwrap();
        assert!(p.buf.capacity() >= 160 * 1024);
        let mut got = String::new();
        p.for_each_data(rest.as_bytes(), |s| {
            got = s.to_string();
            Ok(())
        })
        .unwrap();
        assert_eq!(got.len(), 300 * 1024);
        assert!(p.buf.capacity() <= SHRINK_TO_SSE_BUF);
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
}
