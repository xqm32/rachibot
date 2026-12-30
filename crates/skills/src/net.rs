//! Shared UA constants, limits, and safe slug/encoding helpers for skills.

use rb_core::APP_USER_AGENT;
pub(crate) use rb_core::str_ext::percent_encode_component;

/// Maximum response body read by utility skills (`4 MiB`).
pub(crate) const MAX_SKILL_RESP_BYTES: usize = 4 << 20;

/// Default request timeout for skill HTTP fetches (`20s`).
pub(crate) const SKILL_REQ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Default desktop browser User-Agent for upstream web APIs.
pub(crate) const BROWSER_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Default application User-Agent for REST APIs.
pub(crate) const APP_UA: &str = APP_USER_AGENT;

/// Checks whether a slug contains only safe path characters (`A-Za-z0-9._-`, non-empty, not `.` or `..`).
pub(crate) fn is_safe_slug(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
