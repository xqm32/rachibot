//! Zero-dependency, pure-Rust UTC, calendar, RFC3339 parsing, and DST timezone helpers.

use std::time::{SystemTime, UNIX_EPOCH};

/// Fixed UTC+8 offset for `Asia/Shanghai` (no DST transitions since 1991).
pub const SHANGHAI_OFFSET_SECS: i64 = 8 * 3_600;

/// Returns the current Unix timestamp in seconds (clamped to `0` if system clock precedes epoch).
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Converts `(year, month, day)` in the proleptic Gregorian calendar to days since `1970-01-01`.
///
/// Uses Howard Hinnant's `days_from_civil` algorithm.
pub const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400).cast_unsigned(); // [0, 399]
    let m = month as u64;
    let d = day as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 }; // [0, 11]
    let doy = (153 * mp + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    #[allow(clippy::cast_possible_wrap)]
    let out = era * 146_097 + (doe as i64) - 719_468;
    out
}

/// Returns `(0 = Sunday .. 6 = Saturday)` for Unix `days` since `1970-01-01` (Thursday = 4).
pub const fn weekday_from_days(days: i64) -> u32 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let wd = (days + 4).rem_euclid(7) as u32;
    wd
}

/// Returns the number of days in `(year, month)` (`month` in `1..=12`).
pub const fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Converts Unix epoch seconds into `(year, month, day, hour, minute, second)` in UTC.
///
/// Uses Howard Hinnant's `civil_from_days` integer calendar conversion.
pub const fn unix_secs_to_utc_parts(unix_secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let (hour, minute, second) = {
        let h = (secs_of_day / 3_600) as u32;
        let m = ((secs_of_day % 3_600) / 60) as u32;
        let s = (secs_of_day % 60) as u32;
        (h, m, s)
    };

    // Shift epoch from 1970-01-01 to 0000-03-01 (proleptic Gregorian).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned(); // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    #[allow(clippy::cast_possible_wrap)]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };

    #[allow(clippy::cast_possible_truncation)]
    (year, m as u32, d as u32, hour, minute, second)
}

/// Formats `unix_secs` as an ISO-8601 UTC timestamp (`"YYYY-MM-DDTHH:MM:SSZ"`).
pub fn format_utc_iso8601(unix_secs: i64) -> String {
    let (year, month, day, hour, minute, second) = unix_secs_to_utc_parts(unix_secs);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Formats `unix_secs` as `"YYYY-MM-DD"` in UTC.
pub fn format_utc_date(unix_secs: i64) -> String {
    let (year, month, day, ..) = unix_secs_to_utc_parts(unix_secs);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Formats `unix_secs` as `"YYYY-MM-DD HH:MM:SS"` in UTC+`offset_secs`.
pub fn format_offset_datetime(unix_secs: i64, offset_secs: i64) -> String {
    let adjusted = unix_secs.saturating_add(offset_secs);
    let (year, month, day, hour, minute, second) = unix_secs_to_utc_parts(adjusted);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// Formats `unix_secs` as `"YYYY-MM-DD HH:MM:SS"` in `Asia/Shanghai` (UTC+8).
pub fn format_shanghai_datetime(unix_secs: i64) -> String {
    format_offset_datetime(unix_secs, SHANGHAI_OFFSET_SECS)
}

/// Formats `unix_secs` as `"YYYY-MM-DD"` in `Asia/Shanghai` (UTC+8).
pub fn format_shanghai_date(unix_secs: i64) -> String {
    let (year, month, day, ..) =
        unix_secs_to_utc_parts(unix_secs.saturating_add(SHANGHAI_OFFSET_SECS));
    format!("{year:04}-{month:02}-{day:02}")
}

/// Formats `unix_secs` as `"MM-DD HH:MM"` in `Asia/Shanghai` (UTC+8).
pub fn format_shanghai_short(unix_secs: i64) -> String {
    let (_, month, day, hour, minute, _) =
        unix_secs_to_utc_parts(unix_secs.saturating_add(SHANGHAI_OFFSET_SECS));
    format!("{month:02}-{day:02} {hour:02}:{minute:02}")
}

/// Formats `unix_secs` into AWS `SigV4` `(x-amz-date, date_stamp)` strings:
/// `("YYYYMMDDTHHMMSSZ", "YYYYMMDD")`.
pub fn format_sigv4_timestamps(unix_secs: i64) -> (String, String) {
    let (year, month, day, hour, minute, second) = unix_secs_to_utc_parts(unix_secs);
    let date_stamp = format!("{year:04}{month:02}{day:02}");
    let amz_date = format!("{date_stamp}T{hour:02}{minute:02}{second:02}Z");
    (amz_date, date_stamp)
}

fn parse_ascii_digits<T: std::str::FromStr>(s: &str) -> Option<T> {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

/// Parses `"YYYY-MM-DD"` into validated `(year, month, day)`.
pub fn parse_date_ymd(s: &str) -> Option<(i64, u32, u32)> {
    let s = s.trim();
    if !s.is_ascii() || s.len() != 10 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i64 = parse_ascii_digits(&s[..4])?;
    let month: u32 = parse_ascii_digits(&s[5..7])?;
    let day: u32 = parse_ascii_digits(&s[8..10])?;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    Some((year, month, day))
}

/// Parses RFC3339 (with `Z` or `±HH:MM`, optional fractional seconds) or `"YYYY-MM-DD[ HH:MM[:SS]]"`
/// into Unix UTC seconds. When no timezone offset is present, `default_offset_secs` is subtracted.
pub fn parse_datetime_with_default_offset(s: &str, default_offset_secs: i64) -> Option<i64> {
    let s = s.trim();
    if !s.is_ascii() {
        return None;
    }
    if let Some((y, m, d)) = parse_date_ymd(s) {
        let secs = days_from_civil(y, m, d).saturating_mul(86_400);
        return Some(secs.saturating_sub(default_offset_secs));
    }
    if s.len() < 16 {
        return None;
    }
    let (y, m, d) = parse_date_ymd(&s[..10])?;
    let sep = s.as_bytes()[10];
    if !matches!(sep, b'T' | b't' | b' ') {
        return None;
    }
    let rest = &s[11..];
    if rest.len() < 5 || rest.as_bytes()[2] != b':' {
        return None;
    }
    let hour: i64 = parse_ascii_digits(&rest[..2])?;
    let minute: i64 = parse_ascii_digits(&rest[3..5])?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }

    let mut pos = 5;
    let mut second: i64 = 0;
    if pos < rest.len() && rest.as_bytes()[pos] == b':' {
        if pos + 3 > rest.len() {
            return None;
        }
        second = parse_ascii_digits(&rest[pos + 1..pos + 3])?;
        if !(0..=59).contains(&second) {
            return None;
        }
        pos += 3;
    }

    let tail = &rest[pos..];
    let tail = if let Some(frac) = tail.strip_prefix('.') {
        let end = frac
            .bytes()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(frac.len());
        if end == 0 {
            return None;
        }
        &frac[end..]
    } else {
        tail
    };

    let offset_secs = if tail.is_empty() {
        default_offset_secs
    } else if tail.eq_ignore_ascii_case("z") {
        0
    } else {
        parse_rfc3339_offset(tail)?
    };

    let day_secs = days_from_civil(y, m, d).saturating_mul(86_400);
    let total = day_secs
        .saturating_add(hour * 3_600)
        .saturating_add(minute * 60)
        .saturating_add(second)
        .saturating_sub(offset_secs);
    Some(total)
}

fn parse_rfc3339_offset(tail: &str) -> Option<i64> {
    let bytes = tail.as_bytes();
    if !tail.is_ascii() || bytes.len() != 6 || bytes[3] != b':' {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1_i64,
        b'-' => -1_i64,
        _ => return None,
    };
    let h: i64 = parse_ascii_digits(&tail[1..3])?;
    let m: i64 = parse_ascii_digits(&tail[4..6])?;
    if !(0..=23).contains(&h) || !(0..=59).contains(&m) {
        return None;
    }
    Some(sign * (h * 3_600 + m * 60))
}

/// Parses flexible timestamps (`RFC3339`, `"YYYY-MM-DD HH:MM:SS"`, `"YYYY-MM-DD"`), assuming UTC when omitted.
pub fn parse_flexible_utc_secs(s: &str) -> Option<i64> {
    parse_datetime_with_default_offset(s, 0)
}

const fn nth_sunday_day(year: i64, month: u32, nth: u32) -> u32 {
    let first_wd = weekday_from_days(days_from_civil(year, month, 1));
    let delta = (7 - first_wd) % 7;
    1 + delta + (nth - 1) * 7
}

const fn last_sunday_day(year: i64, month: u32) -> u32 {
    let dim = days_in_month(year, month);
    let last_wd = weekday_from_days(days_from_civil(year, month, dim));
    dim - last_wd
}

/// Computes `(offset_secs, tz_abbr)` for supported city IANA zone names at `unix_secs`.
pub fn city_utc_offset_secs(zone: &str, unix_secs: i64) -> Option<(i64, &'static str)> {
    let (year, ..) = unix_secs_to_utc_parts(unix_secs);
    match zone {
        "UTC" | "GMT" => Some((0, "UTC")),
        "Asia/Shanghai" | "Asia/Taipei" => Some((8 * 3_600, "CST")),
        "Asia/Hong_Kong" => Some((8 * 3_600, "HKT")),
        "Asia/Tokyo" => Some((9 * 3_600, "JST")),
        "Asia/Seoul" => Some((9 * 3_600, "KST")),
        "Asia/Singapore" => Some((8 * 3_600, "SGT")),
        // US Eastern: 2nd Sunday of March 02:00 EST (07:00 UTC) -> 1st Sunday of Nov 02:00 EDT (06:00 UTC)
        "America/New_York" => {
            let start = days_from_civil(year, 3, nth_sunday_day(year, 3, 2)) * 86_400 + 7 * 3_600;
            let end = days_from_civil(year, 11, nth_sunday_day(year, 11, 1)) * 86_400 + 6 * 3_600;
            if unix_secs >= start && unix_secs < end {
                Some((-4 * 3_600, "EDT"))
            } else {
                Some((-5 * 3_600, "EST"))
            }
        }
        // US Pacific: 2nd Sunday of March 02:00 PST (10:00 UTC) -> 1st Sunday of Nov 02:00 PDT (09:00 UTC)
        "America/Los_Angeles" => {
            let start = days_from_civil(year, 3, nth_sunday_day(year, 3, 2)) * 86_400 + 10 * 3_600;
            let end = days_from_civil(year, 11, nth_sunday_day(year, 11, 1)) * 86_400 + 9 * 3_600;
            if unix_secs >= start && unix_secs < end {
                Some((-7 * 3_600, "PDT"))
            } else {
                Some((-8 * 3_600, "PST"))
            }
        }
        // UK: Last Sunday of March 01:00 UTC -> Last Sunday of October 01:00 UTC
        "Europe/London" => {
            let start = days_from_civil(year, 3, last_sunday_day(year, 3)) * 86_400 + 3_600;
            let end = days_from_civil(year, 10, last_sunday_day(year, 10)) * 86_400 + 3_600;
            if unix_secs >= start && unix_secs < end {
                Some((3_600, "BST"))
            } else {
                Some((0, "GMT"))
            }
        }
        // Central European Time: Last Sunday of March 01:00 UTC -> Last Sunday of October 01:00 UTC
        "Europe/Paris" | "Europe/Berlin" => {
            let start = days_from_civil(year, 3, last_sunday_day(year, 3)) * 86_400 + 3_600;
            let end = days_from_civil(year, 10, last_sunday_day(year, 10)) * 86_400 + 3_600;
            if unix_secs >= start && unix_secs < end {
                Some((2 * 3_600, "CEST"))
            } else {
                Some((3_600, "CET"))
            }
        }
        // Australia/Sydney: 1st Sunday of Oct 02:00 AEST (prior day 16:00 UTC) -> 1st Sunday of Apr 03:00 AEDT (prior day 16:00 UTC)
        "Australia/Sydney" => {
            let apr_end =
                (days_from_civil(year, 4, nth_sunday_day(year, 4, 1)) - 1) * 86_400 + 16 * 3_600;
            let oct_start =
                (days_from_civil(year, 10, nth_sunday_day(year, 10, 1)) - 1) * 86_400 + 16 * 3_600;
            if unix_secs < apr_end || unix_secs >= oct_start {
                Some((11 * 3_600, "AEDT"))
            } else {
                Some((10 * 3_600, "AEST"))
            }
        }
        _ => None,
    }
}

/// Formats `offset_secs` as `+HH:MM` or `-HH:MM`.
pub fn format_utc_offset(offset_secs: i64) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = offset_secs.unsigned_abs();
    let h = abs / 3_600;
    let m = (abs % 3_600) / 60;
    format!("{sign}{h:02}:{m:02}")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn utc_calendar_formatting_handles_epoch_leap_days_and_offsets() {
        assert_eq!(format_utc_iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_sigv4_timestamps(0),
            ("19700101T000000Z".to_string(), "19700101".to_string())
        );

        // Leap day 2024-02-29T23:59:59Z
        assert_eq!(format_utc_iso8601(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(format_utc_iso8601(1_709_251_200), "2024-03-01T00:00:00Z");

        // 2023-11-14T22:13:20Z -> Asia/Shanghai (UTC+8) 2023-11-15 06:13:20
        assert_eq!(format_utc_iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(
            format_offset_datetime(1_700_000_000, SHANGHAI_OFFSET_SECS),
            "2023-11-15 06:13:20"
        );
        assert_eq!(
            format_shanghai_datetime(1_700_000_000),
            "2023-11-15 06:13:20"
        );
        assert_eq!(format_shanghai_date(1_700_000_000), "2023-11-15");
        assert_eq!(format_shanghai_short(1_700_000_000), "11-15 06:13");

        // 2026-12-11T00:00:00Z
        assert_eq!(format_utc_iso8601(1_796_947_200), "2026-12-11T00:00:00Z");
        assert_eq!(
            format_sigv4_timestamps(1_369_353_600),
            ("20130524T000000Z".to_string(), "20130524".to_string())
        );
    }

    #[test]
    fn parse_dates_rfc3339_and_dst_offsets() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(weekday_from_days(0), 4); // Thursday
        assert_eq!(
            parse_flexible_utc_secs("2026-12-11T08:00:00+08:00"),
            Some(1_796_947_200)
        );
        assert_eq!(
            parse_flexible_utc_secs("2026-12-11T00:00:00.123Z"),
            Some(1_796_947_200)
        );
        assert_eq!(parse_date_ymd("2024-02-29"), Some((2024, 2, 29)));
        assert_eq!(parse_date_ymd("2025-02-29"), None);

        // Winter (Dec) vs Summer (Jul)
        let winter = 1_796_947_200; // 2026-12-11
        let summer = days_from_civil(2026, 7, 15) * 86_400;
        assert_eq!(
            city_utc_offset_secs("America/New_York", winter),
            Some((-5 * 3_600, "EST"))
        );
        assert_eq!(
            city_utc_offset_secs("America/New_York", summer),
            Some((-4 * 3_600, "EDT"))
        );
        assert_eq!(
            city_utc_offset_secs("Europe/London", winter),
            Some((0, "GMT"))
        );
        assert_eq!(
            city_utc_offset_secs("Europe/London", summer),
            Some((3_600, "BST"))
        );
        assert_eq!(
            city_utc_offset_secs("Australia/Sydney", winter),
            Some((11 * 3_600, "AEDT"))
        );
        assert_eq!(
            city_utc_offset_secs("Australia/Sydney", summer),
            Some((10 * 3_600, "AEST"))
        );
        assert_eq!(parse_date_ymd("未找到日期测试"), None);
        assert_eq!(parse_date_ymd("+202-+1-+2"), None);
        assert_eq!(parse_flexible_utc_secs("今天下午三点开会啦测试时间"), None);
        assert_eq!(parse_flexible_utc_secs("2026-01-01 中文:中文"), None);
        assert_eq!(parse_flexible_utc_secs("2026-01-01 +8:+5:-0"), None);
        assert_eq!(parse_flexible_utc_secs("2026-01-01T00:00:00++8:+0"), None);
    }
}
