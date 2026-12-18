//! Zero-allocation text helpers, MIME normalization, RFC 2397 data-URL decoding, and `UUIDv7`.

use std::borrow::Cow;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};

use crate::error::DomainError;

/// Normalizes a MIME media type by stripping parameters (e.g., `; charset=utf-8`),
/// lowercasing, and canonicalizing common image aliases.
pub fn normalize_mime(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let media_type = trimmed
        .split(';')
        .next()
        .map_or("", str::trim)
        .to_ascii_lowercase();
    match media_type.as_str() {
        "image/jpg" | "image/pjpeg" => "image/jpeg".to_string(),
        "image/x-png" => "image/png".to_string(),
        _ => media_type,
    }
}

/// Strips an ASCII case-insensitive `"data:"` prefix without slicing across UTF-8 boundaries.
pub fn strip_data_url_prefix(raw: &str) -> Option<&str> {
    if raw
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
    {
        raw.get(5..)
    } else {
        None
    }
}

/// Decodes an RFC 2397 `data:` URL while enforcing an optional `max_bytes` decoded cap (`0` = unbounded).
/// Returns `(decoded_bytes, declared_mime)`.
pub fn decode_data_url(raw_url: &str, max_bytes: usize) -> Result<(Vec<u8>, String), DomainError> {
    let Some(rest) = strip_data_url_prefix(raw_url) else {
        return Err(DomainError::bad_input(
            "invalid data url: missing data: prefix",
        ));
    };
    let Some((meta, payload)) = rest.split_once(',') else {
        return Err(DomainError::bad_input("invalid data url: missing comma"));
    };

    let mut declared_mime = String::new();
    let mut is_base64 = false;
    for (idx, seg) in meta.split(';').enumerate() {
        let seg = seg.trim();
        if idx == 0 {
            if seg.contains('/') {
                declared_mime = seg.to_string();
            }
        } else if seg.eq_ignore_ascii_case("base64") {
            is_base64 = true;
        }
    }

    let data = if is_base64 {
        if max_bytes > 0 && payload.len() > max_bytes.saturating_mul(2).saturating_add(4096) {
            return Err(DomainError::bad_input(format!(
                "data url exceeds {max_bytes} bytes"
            )));
        }
        let has_ws = payload
            .as_bytes()
            .iter()
            .any(|b| matches!(b, b'\r' | b'\n' | b' ' | b'\t'));
        if max_bytes > 0 {
            let max_allowed = max_bytes.saturating_add(4);
            if !has_ws {
                if (payload.len() / 4) * 3 > max_allowed {
                    return Err(DomainError::bad_input(format!(
                        "data url exceeds {max_bytes} bytes"
                    )));
                }
            } else if (payload.len() / 4) * 3 > max_allowed {
                let mut non_ws = 0usize;
                for &b in payload.as_bytes() {
                    if !matches!(b, b'\r' | b'\n' | b' ' | b'\t') {
                        non_ws += 1;
                        if (non_ws / 4) * 3 > max_allowed {
                            return Err(DomainError::bad_input(format!(
                                "data url exceeds {max_bytes} bytes"
                            )));
                        }
                    }
                }
            }
        }
        let cleaned: Cow<'_, [u8]> = if has_ws {
            Cow::Owned(
                payload
                    .bytes()
                    .filter(|b| !matches!(b, b'\r' | b'\n' | b' ' | b'\t'))
                    .collect(),
            )
        } else {
            Cow::Borrowed(payload.as_bytes())
        };
        if max_bytes > 0 && (cleaned.len() / 4) * 3 > max_bytes.saturating_add(4) {
            return Err(DomainError::bad_input(format!(
                "data url exceeds {max_bytes} bytes"
            )));
        }

        let engine = {
            let is_url_safe = cleaned.iter().any(|&b| b == b'-' || b == b'_');
            let has_pad = cleaned.ends_with(b"=");
            match (is_url_safe, has_pad) {
                (false, true) => &STANDARD,
                (false, false) => &STANDARD_NO_PAD,
                (true, true) => &URL_SAFE,
                (true, false) => &URL_SAFE_NO_PAD,
            }
        };
        engine.decode(cleaned.as_ref()).map_err(|e| {
            DomainError::wrap(
                crate::error::ErrorKind::InvalidInput,
                format!("decode data url base64: {e}"),
                e,
            )
        })?
    } else {
        let cap_hint = if max_bytes > 0 {
            if payload.len() > max_bytes.saturating_mul(3).saturating_add(4096)
                || payload.len().div_ceil(3) > max_bytes
            {
                return Err(DomainError::bad_input(format!(
                    "data url exceeds {max_bytes} bytes"
                )));
            }
            let bytes = payload.as_bytes();
            let mut decoded_est = bytes.len();
            let mut i = 0;
            while i + 2 < bytes.len() {
                if bytes[i] == b'%'
                    && bytes[i + 1].is_ascii_hexdigit()
                    && bytes[i + 2].is_ascii_hexdigit()
                {
                    decoded_est = decoded_est.saturating_sub(2);
                    i += 3;
                } else {
                    i += 1;
                }
            }
            if decoded_est > max_bytes {
                return Err(DomainError::bad_input(format!(
                    "data url exceeds {max_bytes} bytes"
                )));
            }
            decoded_est.min(max_bytes)
        } else {
            payload.len()
        };
        percent_decode_with_cap(payload, cap_hint)
    };

    if max_bytes > 0 && data.len() > max_bytes {
        return Err(DomainError::bad_input(format!(
            "data url exceeds {max_bytes} bytes"
        )));
    }
    Ok((data, declared_mime))
}

/// Percent-decodes URL path/query segments into a UTF-8 lossy `String` (single workspace copy).
pub fn percent_decode(input: &str) -> String {
    String::from_utf8_lossy(&percent_decode_with_cap(input, input.len())).into_owned()
}

fn percent_decode_with_cap(input: &str, cap_hint: usize) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(cap_hint.min(bytes.len()));
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strips ANSI CSI (`ESC [ ...`) and OSC (`ESC ] ... BEL/ST`) sequences, borrowing zero-copy when absent.
pub fn strip_ansi(s: &str) -> Cow<'_, str> {
    let Some(first) = s.find('\x1b') else {
        return Cow::Borrowed(s);
    };
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last_copy = 0;
    let mut i = first;
    let mut osc_unterminated = false;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            if bytes[i + 1] == b'[' {
                let mut j = i + 2;
                while j < bytes.len() && (0x30..=0x3F).contains(&bytes[j]) {
                    j += 1;
                }
                while j < bytes.len() && (0x20..=0x2F).contains(&bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() && (0x40..=0x7E).contains(&bytes[j]) {
                    out.push_str(s.get(last_copy..i).unwrap_or(""));
                    i = j + 1;
                    last_copy = i;
                    continue;
                }
            } else if !osc_unterminated && bytes[i + 1] == b']' {
                let mut j = i + 2;
                let mut matched = false;
                while j < bytes.len() {
                    if bytes[j] == 0x07 {
                        out.push_str(s.get(last_copy..i).unwrap_or(""));
                        i = j + 1;
                        last_copy = i;
                        matched = true;
                        break;
                    }
                    if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                        out.push_str(s.get(last_copy..i).unwrap_or(""));
                        i = j + 2;
                        last_copy = i;
                        matched = true;
                        break;
                    }
                    j += 1;
                }
                if matched {
                    continue;
                }
                osc_unterminated = true;
            }
        }
        i += 1;
    }
    out.push_str(s.get(last_copy..).unwrap_or(""));
    Cow::Owned(out)
}

/// Counts UTF-16 code units in `s` (matching Telegram length limits).
pub fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().map(char::len_utf16).sum()
    }
}

/// Truncates `s` to at most `max_units` UTF-16 code units along a valid UTF-8 boundary.
pub fn truncate_utf16(s: &str, max_units: usize) -> &str {
    if max_units == 0 {
        return "";
    }
    if s.is_ascii() {
        return s.get(..s.len().min(max_units)).unwrap_or(s);
    }
    let mut units = 0usize;
    for (idx, ch) in s.char_indices() {
        let next = units + ch.len_utf16();
        if next > max_units {
            return s.get(..idx).unwrap_or("");
        }
        units = next;
    }
    s
}

/// Truncates `s` to at most `max_chars` Unicode scalar values without heap allocation.
pub fn truncate_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s.get(..idx).unwrap_or(""),
        None => s,
    }
}

/// Truncates `s` to at most `max_bytes` along a valid UTF-8 character boundary without heap allocation.
pub fn truncate_bytes_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let bound = s.floor_char_boundary(max_bytes);
    s.get(..bound).unwrap_or("")
}

/// Generates an RFC 9562 `UUIDv4` random string.
pub fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Generates a random 128-bit unsigned integer via `UUIDv4` entropy.
pub fn random_u128() -> u128 {
    uuid::Uuid::new_v4().as_u128()
}

/// Generates a random 64-bit unsigned integer via `UUIDv4` entropy.
#[allow(clippy::cast_possible_truncation)]
pub fn random_u64() -> u64 {
    random_u128() as u64
}

/// Returns a random [`std::time::Duration`] uniformly distributed in `[min, max]`.
pub fn jitter_duration(min: std::time::Duration, max: std::time::Duration) -> std::time::Duration {
    if max <= min {
        return min;
    }
    let span_ms = max.as_millis().saturating_sub(min.as_millis());
    if span_ms == 0 {
        return min;
    }
    let extra_ms = random_u128() % span_ms.saturating_add(1);
    min.saturating_add(std::time::Duration::from_millis(
        u64::try_from(extra_ms).unwrap_or(u64::MAX),
    ))
}

/// Returns `true` only for safe static/animated raster image MIME types (`svg+xml` / active docs rejected).
pub fn is_safe_raster_mime(mime: &str) -> bool {
    let core = mime.split(';').next().unwrap_or("").trim();
    core.eq_ignore_ascii_case("image/png")
        || core.eq_ignore_ascii_case("image/jpeg")
        || core.eq_ignore_ascii_case("image/jpg")
        || core.eq_ignore_ascii_case("image/pjpeg")
        || core.eq_ignore_ascii_case("image/x-png")
        || core.eq_ignore_ascii_case("image/webp")
        || core.eq_ignore_ascii_case("image/gif")
        || core.eq_ignore_ascii_case("image/avif")
}

/// Generates a random index in `0..bound` (returns `0` when `bound == 0`).
#[allow(clippy::cast_possible_truncation)]
pub fn random_usize(bound: usize) -> usize {
    if bound == 0 {
        0
    } else {
        (random_u128() % (bound as u128)) as usize
    }
}

/// Generates an RFC 9562 `UUIDv7` string.
pub fn uuid_v7() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// Encodes `bytes` as a lowercase hexadecimal string without extra dependencies.
pub fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX_LOWER[(b >> 4) as usize]));
        out.push(char::from(HEX_LOWER[(b & 0x0f) as usize]));
    }
    out
}

/// Collapses runs of whitespace into single ASCII spaces and trims ends in a single pass.
pub fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Splits leading whitespace, then returns `(first_word, remaining_trimmed)`.
pub fn split_first_word(s: &str) -> (&str, &str) {
    let trimmed = s.trim_start();
    if trimmed.is_empty() {
        return ("", "");
    }
    match trimmed.find(char::is_whitespace) {
        Some(idx) => {
            let head = trimmed.get(..idx).unwrap_or(trimmed);
            let tail = trimmed.get(idx..).unwrap_or("").trim_start();
            (head, tail)
        }
        None => (trimmed, ""),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn mime_and_truncation() {
        assert_eq!(normalize_mime("IMAGE/JPG; charset=utf-8"), "image/jpeg");
        assert_eq!(normalize_mime("image/x-png"), "image/png");
        assert!(is_safe_raster_mime("IMAGE/PNG; charset=utf-8"));
        assert!(is_safe_raster_mime("image/jpg"));
        assert!(!is_safe_raster_mime("image/svg+xml"));
        assert!(!is_safe_raster_mime("text/html"));
        assert_eq!(truncate_chars("你好世界", 2), "你好");
        assert_eq!(truncate_bytes_utf8("你好世界", 4), "你");
        assert_eq!(truncate_bytes_utf8("你好", 10), "你好");
    }

    #[test]
    fn strip_ansi_zero_alloc_when_clean() {
        assert!(matches!(strip_ansi("hello"), Cow::Borrowed("hello")));
        assert_eq!(strip_ansi("\x1b[31;1merr\x1b[0m ok"), "err ok");
        assert_eq!(
            strip_ansi("\x1b[?25l\x1b[38:2:255:0:0mhi\x1b]0;title\x07!"),
            "hi!"
        );
        assert_eq!(strip_ansi("\x1b]0;title\x1b\\hi"), "hi");
        assert_eq!(strip_ansi("\x1b]0;title"), "\x1b]0;title");
        assert_eq!(
            strip_ansi("ok\x1b[0m\x1b]unterminated"),
            "ok\x1b]unterminated"
        );
        let pathological_osc = "\x1b]".repeat(50_000);
        assert_eq!(strip_ansi(&pathological_osc), pathological_osc);
        assert_eq!(utf16_len("a🎉b"), 4);
        assert_eq!(truncate_utf16("a🎉b", 2), "a");
        assert_eq!(truncate_utf16("a🎉b", 3), "a🎉");
    }

    #[test]
    fn decode_data_urls() {
        let (bytes, mime) = decode_data_url("data:image/png;base64,aGVsbG8=", 1024).unwrap();
        assert_eq!(bytes, b"hello");
        assert_eq!(mime, "image/png");

        let (plain, mime2) = decode_data_url("data:text/plain,hello%20world", 1024).unwrap();
        assert_eq!(plain, b"hello world");
        assert_eq!(mime2, "text/plain");

        let (param_only, mime3) = decode_data_url("data:charset=utf-8,hello", 1024).unwrap();
        assert_eq!(param_only, b"hello");
        assert_eq!(mime3, "");

        assert!(decode_data_url("data:image/png;base64,aGVsbG8=", 3).is_err());
        let oversized_ws = format!("data:image/png;base64, {}", "A".repeat(16_384));
        assert!(decode_data_url(&oversized_ws, 64).is_err());
        let oversized_pct = format!("data:text/plain,{}", "%41".repeat(8_192));
        assert!(decode_data_url(&oversized_pct, 64).is_err());
        assert_eq!(strip_data_url_prefix("未找到图片"), None);
        assert!(decode_data_url("未找到图片", 1024).is_err());
        assert_eq!(
            strip_data_url_prefix("DATA:text/plain,hi"),
            Some("text/plain,hi")
        );
        assert_eq!(uuid_v4().len(), 36);
        assert_eq!(uuid_v7().len(), 36);
        assert!(random_u128() != 0 || random_u128() != 0);
        assert!(random_u64() != 0 || random_u64() != 0);
        let lo = std::time::Duration::from_millis(10);
        let hi = std::time::Duration::from_millis(50);
        let j = jitter_duration(lo, hi);
        assert!((lo..=hi).contains(&j));
        assert_eq!(jitter_duration(hi, lo), hi);
        assert_eq!(random_usize(0), 0);
        assert!(random_usize(5) < 5);
        assert_eq!(encode_hex_lower(&[0x0f, 0xa5]), "0fa5");
        assert_eq!(collapse_whitespace("  a \t b\n\n c  "), "a b c");
        assert_eq!(split_first_word("  ping  ok "), ("ping", "ok "));
        assert_eq!(split_first_word("   "), ("", ""));
    }

    proptest! {
        #[test]
        fn media_helpers_respect_bounds_on_arbitrary_utf8(s in "\\PC{0,128}", cap in 0usize..128) {
            let clean = strip_ansi(&s);
            prop_assert!(!clean.contains("\x1b["));

            let t_utf16 = truncate_utf16(&s, cap);
            prop_assert!(utf16_len(t_utf16) <= cap);

            let t_chars = truncate_chars(&s, cap);
            prop_assert!(t_chars.chars().count() <= cap);

            let t_bytes = truncate_bytes_utf8(&s, cap);
            prop_assert!(t_bytes.len() <= cap);

            let _ = decode_data_url(&s, cap);
        }

        #[test]
        fn strip_ansi_never_panics_with_escape_bytes(s in "[a-z0-9\x1b\x07\\[\\];m\u{4e2d}]{0,128}") {
            let _ = strip_ansi(&s);
        }
    }
}
