//! Shared SSE framing and upstream error classification helpers for AI providers.

pub(crate) use crate::infra::http::{
    map_decode_error, map_http_status_error, map_transport_error, missing_api_key,
};

/// Incremental SIMD-accelerated SSE `data:` frame extractor operating over raw byte chunks.
///
/// Uses a zero-copy fast path when `buf` is empty and shrinks transient spike buffers back
/// down to `8 KiB` once a large inline-image frame finishes.
#[derive(Debug, Default)]
pub(crate) struct SseFrameParser {
    buf: Vec<u8>,
}

const MAX_RETAINED_SSE_BUF: usize = 64 * 1024;
const SHRINK_TO_SSE_BUF: usize = 8 * 1024;

fn emit_sse_line<E>(
    mut line: &[u8],
    f: &mut impl FnMut(&str) -> std::result::Result<(), E>,
) -> std::result::Result<(), E> {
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
    pub(crate) fn for_each_data<E>(
        &mut self,
        chunk: &[u8],
        mut f: impl FnMut(&str) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        // Zero-copy fast path when no partial frame is buffered across chunks.
        if self.buf.is_empty() {
            let mut cursor = 0;
            while let Some(rel) = memchr::memchr(b'\n', &chunk[cursor..]) {
                let line_end = cursor + rel;
                let line = &chunk[cursor..line_end];
                cursor = line_end + 1;
                if let Err(e) = emit_sse_line(line, &mut f) {
                    if cursor < chunk.len() {
                        self.buf.extend_from_slice(&chunk[cursor..]);
                    }
                    return Err(e);
                }
            }
            if cursor < chunk.len() {
                self.buf.extend_from_slice(&chunk[cursor..]);
            }
            return Ok(());
        }

        self.buf.extend_from_slice(chunk);
        let mut cursor = 0;
        let mut res = Ok(());
        while let Some(rel) = memchr::memchr(b'\n', &self.buf[cursor..]) {
            let line_end = cursor + rel;
            let line = &self.buf[cursor..line_end];
            cursor = line_end + 1;
            if let Err(e) = emit_sse_line(line, &mut f) {
                res = Err(e);
                break;
            }
        }
        if cursor >= self.buf.len() {
            self.buf.clear();
            if self.buf.capacity() > MAX_RETAINED_SSE_BUF {
                self.buf.shrink_to(SHRINK_TO_SSE_BUF);
            }
        } else if cursor > 0 {
            self.buf.drain(..cursor);
        }
        res
    }

    pub(crate) fn finish_with<E>(
        self,
        mut f: impl FnMut(&str) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        emit_sse_line(self.buf.trim_ascii(), &mut f)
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
        p.for_each_data::<std::convert::Infallible>(b": keepalive\n\ndata: {\"a\":1", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, Vec::<String>::new());

        p.for_each_data::<std::convert::Infallible>(b"}\r\n\ndata: [DONE]\n", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        p.finish_with::<std::convert::Infallible>(|s| {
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
        p.for_each_data::<std::convert::Infallible>(&line[..split], |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, Vec::<String>::new());

        p.for_each_data::<std::convert::Infallible>(&line[split..], |s| {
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
        p.for_each_data::<std::convert::Infallible>(b"data: one\n\ndata: two\n", |s| {
            events.push(s.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(events, vec!["one", "two"]);
        assert_eq!(p.buf.capacity(), 0);

        let big_payload = "x".repeat(96 * 1024);
        let half = format!("data: {}", &big_payload[..48 * 1024]);
        let rest = format!("{}\n", &big_payload[48 * 1024..]);
        p.for_each_data::<std::convert::Infallible>(half.as_bytes(), |_| Ok(()))
            .unwrap();
        assert!(p.buf.capacity() >= 48 * 1024);
        let mut got = String::new();
        p.for_each_data::<std::convert::Infallible>(rest.as_bytes(), |s| {
            got = s.to_string();
            Ok(())
        })
        .unwrap();
        assert_eq!(got.len(), 96 * 1024);
        assert!(p.buf.capacity() <= SHRINK_TO_SSE_BUF);
    }
}
