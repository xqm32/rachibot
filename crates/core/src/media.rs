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
            declared_mime = seg.to_string();
        } else if seg.eq_ignore_ascii_case("base64") {
            is_base64 = true;
        }
    }

    let data = if is_base64 {
        if max_bytes > 0 {
            let mut non_ws = 0usize;
            for b in payload.bytes() {
                if !matches!(b, b'\r' | b'\n' | b' ' | b'\t') {
                    non_ws += 1;
                    // Conservative upper bound before allocating cleaned buffer.
                    if (non_ws / 4) * 3 > max_bytes.saturating_add(4) {
                        return Err(DomainError::bad_input(format!(
                            "data url exceeds {max_bytes} bytes"
                        )));
                    }
                }
            }
        }
        let cleaned: Cow<'_, str> = if payload.contains(['\r', '\n', ' ', '\t']) {
            Cow::Owned(
                payload
                    .chars()
                    .filter(|c| !matches!(c, '\r' | '\n' | ' ' | '\t'))
                    .collect(),
            )
        } else {
            Cow::Borrowed(payload)
        };
        if max_bytes > 0 && (cleaned.len() / 4) * 3 > max_bytes.saturating_add(4) {
            return Err(DomainError::bad_input(format!(
                "data url exceeds {max_bytes} bytes"
            )));
        }

        STANDARD
            .decode(cleaned.as_bytes())
            .or_else(|_| STANDARD_NO_PAD.decode(cleaned.as_bytes()))
            .or_else(|_| URL_SAFE.decode(cleaned.as_bytes()))
            .or_else(|_| URL_SAFE_NO_PAD.decode(cleaned.as_bytes()))
            .map_err(|e| {
                DomainError::wrap(
                    crate::error::ErrorKind::InvalidInput,
                    format!("decode data url base64: {e}"),
                    e,
                )
            })?
    } else {
        if max_bytes > 0 {
            if payload.len().div_ceil(3) > max_bytes {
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
        }
        percent_decode(payload)
    };

    if max_bytes > 0 && data.len() > max_bytes {
        return Err(DomainError::bad_input(format!(
            "data url exceeds {max_bytes} bytes"
        )));
    }
    Ok((data, declared_mime))
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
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

/// Strips ANSI CSI escape sequences (`ESC [ params cmd`), borrowing zero-copy when absent.
pub fn strip_ansi(s: &str) -> Cow<'_, str> {
    let Some(first) = s.find('\x1b') else {
        return Cow::Borrowed(s);
    };
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last_copy = 0;
    let mut i = first;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                j += 1;
            }
            if j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                out.push_str(&s[last_copy..i]);
                i = j + 1;
                last_copy = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&s[last_copy..]);
    Cow::Owned(out)
}

/// Truncates `s` to at most `max_chars` Unicode scalar values without heap allocation.
pub fn truncate_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Truncates `s` to at most `max_bytes` along a valid UTF-8 character boundary without heap allocation.
pub fn truncate_bytes_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    &s[..s.floor_char_boundary(max_bytes)]
}

/// Generates an RFC 9562 `UUIDv4` random string.
pub fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Generates a random 128-bit unsigned integer via `UUIDv4` entropy.
pub fn random_u128() -> u128 {
    uuid::Uuid::new_v4().as_u128()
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
        Some(idx) => (&trimmed[..idx], trimmed[idx..].trim_start()),
        None => (trimmed, ""),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn mime_and_truncation() {
        assert_eq!(normalize_mime("IMAGE/JPG; charset=utf-8"), "image/jpeg");
        assert_eq!(normalize_mime("image/x-png"), "image/png");
        assert_eq!(truncate_chars("你好世界", 2), "你好");
        assert_eq!(truncate_bytes_utf8("你好世界", 4), "你");
        assert_eq!(truncate_bytes_utf8("你好", 10), "你好");
    }

    #[test]
    fn strip_ansi_zero_alloc_when_clean() {
        assert!(matches!(strip_ansi("hello"), Cow::Borrowed("hello")));
        assert_eq!(strip_ansi("\x1b[31;1merr\x1b[0m ok"), "err ok");
    }

    #[test]
    fn decode_data_urls() {
        let (bytes, mime) = decode_data_url("data:image/png;base64,aGVsbG8=", 1024).unwrap();
        assert_eq!(bytes, b"hello");
        assert_eq!(mime, "image/png");

        let (plain, mime2) = decode_data_url("data:text/plain,hello%20world", 1024).unwrap();
        assert_eq!(plain, b"hello world");
        assert_eq!(mime2, "text/plain");

        assert!(decode_data_url("data:image/png;base64,aGVsbG8=", 3).is_err());
        assert_eq!(strip_data_url_prefix("未找到图片"), None);
        assert!(decode_data_url("未找到图片", 1024).is_err());
        assert_eq!(
            strip_data_url_prefix("DATA:text/plain,hi"),
            Some("text/plain,hi")
        );
        assert_eq!(uuid_v4().len(), 36);
        assert_eq!(uuid_v7().len(), 36);
        assert!(random_u128() != 0 || random_u128() != 0);
        assert_eq!(random_usize(0), 0);
        assert!(random_usize(5) < 5);
        assert_eq!(encode_hex_lower(&[0x0f, 0xa5]), "0fa5");
        assert_eq!(collapse_whitespace("  a \t b\n\n c  "), "a b c");
        assert_eq!(split_first_word("  ping  ok "), ("ping", "ok "));
        assert_eq!(split_first_word("   "), ("", ""));
    }
}
