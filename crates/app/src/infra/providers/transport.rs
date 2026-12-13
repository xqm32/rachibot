//! Shared SSE framing and upstream error classification helpers for AI providers.

use std::fmt;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rb_core::{DomainError, Result};
use serde::{Serialize, Serializer};

pub(crate) use crate::infra::http::{
    map_decode_error, map_http_status_error, map_transport_error, missing_api_key,
};

/// Incremental SIMD-accelerated SSE `data:` frame extractor operating over raw byte chunks.
///
/// Uses a zero-copy fast path when `buf` is empty, scans buffered partial frames linearly via
/// `scanned_up_to`, caps buffered incomplete frames at `32 MiB`, and shrinks transient spike
/// buffers back down to `8 KiB` once a large inline-image frame finishes.
#[derive(Debug, Default)]
pub(crate) struct SseFrameParser {
    buf: Vec<u8>,
    scanned_up_to: usize,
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
    pub(crate) fn for_each_data(
        &mut self,
        chunk: &[u8],
        mut f: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        // Zero-copy fast path when no partial frame is buffered across chunks.
        if self.buf.is_empty() {
            let mut cursor = 0;
            while let Some(rel) = memchr::memchr(b'\n', &chunk[cursor..]) {
                let line_end = cursor + rel;
                let line = &chunk[cursor..line_end];
                cursor = line_end + 1;
                if let Err(e) = emit_sse_line(line, &mut f) {
                    if cursor < chunk.len() {
                        let rem = chunk.len() - cursor;
                        if rem <= MAX_SSE_FRAME_BYTES {
                            self.buf.extend_from_slice(&chunk[cursor..]);
                            self.scanned_up_to = 0;
                        }
                    }
                    return Err(e);
                }
            }
            if cursor < chunk.len() {
                let tail = &chunk[cursor..];
                if tail.len() > MAX_SSE_FRAME_BYTES {
                    return Err(DomainError::bad_input(format!(
                        "sse frame exceeds {MAX_SSE_FRAME_BYTES} bytes limit"
                    )));
                }
                self.buf.extend_from_slice(tail);
                self.scanned_up_to = self.buf.len();
            }
            return Ok(());
        }

        let first_nl = memchr::memchr(b'\n', chunk);
        if self
            .buf
            .len()
            .saturating_add(first_nl.unwrap_or(chunk.len()))
            > MAX_SSE_FRAME_BYTES
        {
            self.buf.clear();
            self.scanned_up_to = 0;
            return Err(DomainError::bad_input(format!(
                "sse frame exceeds {MAX_SSE_FRAME_BYTES} bytes limit"
            )));
        }

        self.buf.extend_from_slice(chunk);
        let mut cursor = 0;
        let mut scan_from = self.scanned_up_to.min(self.buf.len());
        let mut res = Ok(());
        while scan_from < self.buf.len() {
            let Some(rel) = memchr::memchr(b'\n', &self.buf[scan_from..]) else {
                break;
            };
            let line_end = scan_from + rel;
            let line = &self.buf[cursor..line_end];
            cursor = line_end + 1;
            scan_from = cursor;
            if let Err(e) = emit_sse_line(line, &mut f) {
                res = Err(e);
                break;
            }
        }
        if cursor >= self.buf.len() {
            self.buf.clear();
            self.scanned_up_to = 0;
            if self.buf.capacity() > MAX_RETAINED_SSE_BUF {
                self.buf.shrink_to(SHRINK_TO_SSE_BUF);
            }
        } else {
            if cursor > 0 {
                self.buf.drain(..cursor);
            }
            self.scanned_up_to = if res.is_err() { 0 } else { self.buf.len() };
            if self.buf.len() > MAX_SSE_FRAME_BYTES {
                self.buf.clear();
                self.scanned_up_to = 0;
                return Err(DomainError::bad_input(format!(
                    "sse frame exceeds {MAX_SSE_FRAME_BYTES} bytes limit"
                )));
            }
        }
        res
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
}
