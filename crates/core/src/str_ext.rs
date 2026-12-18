//! Zero-panic, allocation-free UTF-8 string helpers (`clippy::string_slice` safe).

/// Strips `prefix` from `s` using ASCII case-insensitive comparison without slicing across UTF-8 boundaries.
pub fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if !prefix.is_ascii() {
        return None;
    }
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        s.get(prefix.len()..)
    } else {
        None
    }
}

/// Strips `suffix` from `s` using ASCII case-insensitive comparison without slicing across UTF-8 boundaries.
pub fn strip_ascii_suffix_ignore_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if !suffix.is_ascii() || s.len() < suffix.len() {
        return None;
    }
    let split = s.len() - suffix.len();
    let tail = s.get(split..)?;
    if tail.eq_ignore_ascii_case(suffix) {
        s.get(..split)
    } else {
        None
    }
}

/// Reports whether `s` starts with ASCII `prefix` (case-insensitive) without panicking on UTF-8.
pub fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    strip_ascii_prefix_ignore_case(s, prefix).is_some()
}

/// Reports whether `s` ends with ASCII `suffix` (case-insensitive) without panicking on UTF-8.
pub fn ends_with_ignore_ascii_case(s: &str, suffix: &str) -> bool {
    strip_ascii_suffix_ignore_case(s, suffix).is_some()
}

/// Splits `s` at `idx` only if `idx` is a valid UTF-8 character boundary within `0..=s.len()`.
pub fn split_at_boundary(s: &str, idx: usize) -> Option<(&str, &str)> {
    s.split_at_checked(idx)
}

fn percent_encode_bytes(input: &str) -> String {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX_UPPER[(b >> 4) as usize]));
            out.push(char::from(HEX_UPPER[(b & 0x0f) as usize]));
        }
    }
    out
}

/// Percent-encodes an arbitrary UTF-8 string per RFC 3986 unreserved characters (`A-Za-z0-9-._~`).
pub fn percent_encode_component(input: &str) -> String {
    percent_encode_bytes(input)
}

/// Percent-encodes a URL path segment, escaping bare `.` and `..` as `%2E` and `%2E%2E`.
pub fn percent_encode_path_segment(input: &str) -> String {
    if input == "." {
        return "%2E".to_string();
    }
    if input == ".." {
        return "%2E%2E".to_string();
    }
    percent_encode_bytes(input)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn ascii_case_insensitive_helpers_handle_multibyte_safely() {
        assert_eq!(strip_ascii_prefix_ignore_case("你好世界", "hi"), None);
        assert_eq!(
            strip_ascii_prefix_ignore_case("Bearer tok", "bearer "),
            Some("tok")
        );
        assert_eq!(
            strip_ascii_suffix_ignore_case("report.PDF", ".pdf"),
            Some("report")
        );
        assert_eq!(strip_ascii_suffix_ignore_case("你", ".pdf"), None);
        assert!(ends_with_ignore_ascii_case("2401.00001.Pdf", ".pdf"));
        assert!(!starts_with_ignore_ascii_case("你好", "hi"));
        assert_eq!(split_at_boundary("你好", 1), None);
        assert_eq!(split_at_boundary("你好", 3), Some(("你", "好")));
    }

    #[test]
    fn percent_encoding_handles_reserved_dots_and_utf8() {
        assert_eq!(percent_encode_component("abc-._~123"), "abc-._~123");
        assert_eq!(
            percent_encode_component("a/b?c=1&d #"),
            "a%2Fb%3Fc%3D1%26d%20%23"
        );
        assert_eq!(percent_encode_component("中"), "%E4%B8%AD");
        assert_eq!(percent_encode_path_segment("."), "%2E");
        assert_eq!(percent_encode_path_segment(".."), "%2E%2E");
        assert_eq!(percent_encode_path_segment("../secret"), "..%2Fsecret");
        assert_eq!(percent_encode_path_segment("gemini-2.5"), "gemini-2.5");
    }

    proptest! {
        #[test]
        fn str_ext_never_panics_on_arbitrary_utf8(s in "\\PC*", pat in "[a-zA-Z0-9._:/ -]{0,8}", idx in 0usize..64) {
            let _ = strip_ascii_prefix_ignore_case(&s, &pat);
            let _ = strip_ascii_suffix_ignore_case(&s, &pat);
            let _ = starts_with_ignore_ascii_case(&s, &pat);
            let _ = ends_with_ignore_ascii_case(&s, &pat);
            let _ = split_at_boundary(&s, idx);
            let _ = percent_encode_component(&s);
            let seg = percent_encode_path_segment(&s);
            prop_assert_ne!(seg.as_str(), ".");
            prop_assert_ne!(seg.as_str(), "..");
        }
    }
}
