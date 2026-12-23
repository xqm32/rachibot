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
/// Uses Howard Hinnant's `days_from_civil` algorithm with saturating bounds on extreme years.
pub const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let month = if month < 1 {
        1
    } else if month > 12 {
        12
    } else {
        month
    };
    let day = if day < 1 { 1 } else { day };
    let y = if month <= 2 {
        year.saturating_sub(1)
    } else {
        year
    };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400).cast_unsigned(); // [0, 399]
    let m = month as u64;
    let d = day as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 }; // [0, 11]
    let doy = (153 * mp + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    #[allow(
        clippy::cast_possible_wrap,
        reason = "doe is in [0, 146096] and yoe is in [0, 399]"
    )]
    let out = era
        .saturating_mul(146_097)
        .saturating_add(doe as i64)
        .saturating_sub(719_468);
    out
}

/// Returns `(0 = Sunday .. 6 = Saturday)` for Unix `days` since `1970-01-01` (Thursday = 4).
pub const fn weekday_from_days(days: i64) -> u32 {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rem_euclid yields non-negative bounded calendar units"
    )]
    let wd = (days.rem_euclid(7) + 4).rem_euclid(7) as u32;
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
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rem_euclid yields non-negative bounded calendar units"
    )]
    let (hour, minute, second) = {
        let h = (secs_of_day / 3_600) as u32;
        let m = ((secs_of_day % 3_600) / 60) as u32;
        let s = (secs_of_day % 60) as u32;
        (h, m, s)
    };

    // Shift epoch from 1970-01-01 to 0000-03-01 (proleptic Gregorian).
    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097).cast_unsigned(); // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    #[allow(
        clippy::cast_possible_wrap,
        reason = "doe is in [0, 146096] and yoe is in [0, 399]"
    )]
    let y = (yoe as i64).saturating_add(era.saturating_mul(400));
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y.saturating_add(if m <= 2 { 1 } else { 0 });

    #[allow(
        clippy::cast_possible_truncation,
        reason = "month is in 1..=12 and day is in 1..=31"
    )]
    (year, m as u32, d as u32, hour, minute, second)
}

fn write_year_4(out: &mut String, year: i64) {
    use std::fmt::Write as _;
    if year < 0 {
        let _ = write!(out, "-{:04}", year.unsigned_abs());
    } else {
        let _ = write!(out, "{year:04}");
    }
}

/// Formats `unix_secs` as an ISO-8601 UTC timestamp (`"YYYY-MM-DDTHH:MM:SSZ"`).
pub fn format_utc_iso8601(unix_secs: i64) -> String {
    use std::fmt::Write as _;
    let (year, month, day, hour, minute, second) = unix_secs_to_utc_parts(unix_secs);
    let mut out = String::with_capacity(20);
    write_year_4(&mut out, year);
    let _ = write!(
        out,
        "-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    );
    out
}

/// Formats `unix_secs` as `"YYYY-MM-DD"` in UTC.
pub fn format_utc_date(unix_secs: i64) -> String {
    use std::fmt::Write as _;
    let (year, month, day, ..) = unix_secs_to_utc_parts(unix_secs);
    let mut out = String::with_capacity(10);
    write_year_4(&mut out, year);
    let _ = write!(out, "-{month:02}-{day:02}");
    out
}

/// Formats `unix_secs` as `"YYYY-MM-DD HH:MM:SS"` in UTC+`offset_secs`.
pub fn format_offset_datetime(unix_secs: i64, offset_secs: i64) -> String {
    use std::fmt::Write as _;
    let adjusted = unix_secs.saturating_add(offset_secs);
    let (year, month, day, hour, minute, second) = unix_secs_to_utc_parts(adjusted);
    let mut out = String::with_capacity(19);
    write_year_4(&mut out, year);
    let _ = write!(
        out,
        "-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}"
    );
    out
}

/// Formats `unix_secs` as `"YYYY-MM-DD HH:MM:SS"` in `Asia/Shanghai` (UTC+8).
pub fn format_shanghai_datetime(unix_secs: i64) -> String {
    format_offset_datetime(unix_secs, SHANGHAI_OFFSET_SECS)
}

/// Formats `unix_secs` as `"YYYY-MM-DD"` in `Asia/Shanghai` (UTC+8).
pub fn format_shanghai_date(unix_secs: i64) -> String {
    use std::fmt::Write as _;
    let (year, month, day, ..) =
        unix_secs_to_utc_parts(unix_secs.saturating_add(SHANGHAI_OFFSET_SECS));
    let mut out = String::with_capacity(10);
    write_year_4(&mut out, year);
    let _ = write!(out, "-{month:02}-{day:02}");
    out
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
    use std::fmt::Write as _;
    let (year, month, day, hour, minute, second) = unix_secs_to_utc_parts(unix_secs);
    let mut date_stamp = String::with_capacity(8);
    write_year_4(&mut date_stamp, year);
    let _ = write!(date_stamp, "{month:02}{day:02}");
    let mut amz_date = String::with_capacity(16);
    amz_date.push_str(&date_stamp);
    let _ = write!(amz_date, "T{hour:02}{minute:02}{second:02}Z");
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
    let year: i64 = parse_ascii_digits(s.get(..4)?)?;
    let month: u32 = parse_ascii_digits(s.get(5..7)?)?;
    let day: u32 = parse_ascii_digits(s.get(8..10)?)?;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    Some((year, month, day))
}

/// Parses RFC3339 (with `Z`, `±HH:MM`, or `±HHMM`, optional fractional seconds) or `"YYYY-MM-DD[ HH:MM[:SS]]"`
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
    let (y, m, d) = parse_date_ymd(s.get(..10)?)?;
    let sep = *s.as_bytes().get(10)?;
    if !matches!(sep, b'T' | b't' | b' ') {
        return None;
    }
    let rest = s.get(11..)?;
    if rest.len() < 5 || *rest.as_bytes().get(2)? != b':' {
        return None;
    }
    let hour: i64 = parse_ascii_digits(rest.get(..2)?)?;
    let minute: i64 = parse_ascii_digits(rest.get(3..5)?)?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }

    let mut pos = 5;
    let mut second: i64 = 0;
    if matches!(rest.as_bytes().get(pos), Some(b':')) {
        let sec_str = rest.get(pos + 1..pos + 3)?;
        second = parse_ascii_digits(sec_str)?;
        if !(0..=60).contains(&second) {
            return None;
        }
        pos += 3;
    }
    let has_seconds = pos == 8;

    let tail = rest.get(pos..)?;
    let tail = if has_seconds && let Some(frac) = tail.strip_prefix('.') {
        let end = frac
            .bytes()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(frac.len());
        if end == 0 {
            return None;
        }
        frac.get(end..)?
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
    if !tail.is_ascii() {
        return None;
    }
    let sign = match *bytes.first()? {
        b'+' => 1_i64,
        b'-' => -1_i64,
        _ => return None,
    };
    let (h, m): (i64, i64) = match bytes.len() {
        6 if bytes[3] == b':' => (
            parse_ascii_digits(tail.get(1..3)?)?,
            parse_ascii_digits(tail.get(4..6)?)?,
        ),
        5 => (
            parse_ascii_digits(tail.get(1..3)?)?,
            parse_ascii_digits(tail.get(3..5)?)?,
        ),
        _ => return None,
    };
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
    dim.saturating_sub(last_wd)
}

#[derive(Clone, Copy)]
enum DstRule {
    Fixed,
    /// US/Canada: 2nd Sunday of March 02:00 local std -> 1st Sunday of November 02:00 local dst.
    NorthAmerica,
    /// EU/UK: Last Sunday of March 01:00 UTC -> Last Sunday of October 01:00 UTC.
    Europe,
    /// Southern Australia: 1st Sunday of October 02:00 local std -> 1st Sunday of April 03:00 local dst.
    AustraliaSouth,
    /// New Zealand: Last Sunday of September 02:00 NZST -> 1st Sunday of April 03:00 NZDT.
    NewZealand,
}

#[derive(Clone, Copy)]
struct ZoneEntry {
    name: &'static str,
    std_secs: i64,
    std_abbr: &'static str,
    dst_abbr: &'static str,
    rule: DstRule,
}

const fn fixed_zone(name: &'static str, half_hours: i64, abbr: &'static str) -> ZoneEntry {
    ZoneEntry {
        name,
        std_secs: half_hours * 1_800,
        std_abbr: abbr,
        dst_abbr: abbr,
        rule: DstRule::Fixed,
    }
}

const fn dst_zone(
    name: &'static str,
    half_hours: i64,
    std_abbr: &'static str,
    dst_abbr: &'static str,
    rule: DstRule,
) -> ZoneEntry {
    ZoneEntry {
        name,
        std_secs: half_hours * 1_800,
        std_abbr,
        dst_abbr,
        rule,
    }
}

static WORLD_ZONES: &[ZoneEntry] = &[
    fixed_zone("Africa/Accra", 0, "GMT"),
    fixed_zone("Africa/Addis_Ababa", 6, "EAT"),
    fixed_zone("Africa/Johannesburg", 4, "SAST"),
    fixed_zone("Africa/Lagos", 2, "WAT"),
    fixed_zone("Africa/Nairobi", 6, "EAT"),
    dst_zone(
        "America/Anchorage",
        -18,
        "AKST",
        "AKDT",
        DstRule::NorthAmerica,
    ),
    fixed_zone("America/Argentina/Buenos_Aires", -6, "ART"),
    fixed_zone("America/Bogota", -10, "COT"),
    fixed_zone("America/Buenos_Aires", -6, "ART"),
    fixed_zone("America/Caracas", -8, "VET"),
    dst_zone("America/Chicago", -12, "CST", "CDT", DstRule::NorthAmerica),
    dst_zone("America/Denver", -14, "MST", "MDT", DstRule::NorthAmerica),
    dst_zone("America/Detroit", -10, "EST", "EDT", DstRule::NorthAmerica),
    dst_zone("America/Edmonton", -14, "MST", "MDT", DstRule::NorthAmerica),
    dst_zone("America/Halifax", -8, "AST", "ADT", DstRule::NorthAmerica),
    fixed_zone("America/Lima", -10, "PET"),
    dst_zone(
        "America/Los_Angeles",
        -16,
        "PST",
        "PDT",
        DstRule::NorthAmerica,
    ),
    fixed_zone("America/Mexico_City", -12, "CST"),
    fixed_zone("America/Montevideo", -6, "UYT"),
    dst_zone("America/New_York", -10, "EST", "EDT", DstRule::NorthAmerica),
    fixed_zone("America/Phoenix", -14, "MST"),
    fixed_zone("America/Sao_Paulo", -6, "BRT"),
    dst_zone("America/St_Johns", -7, "NST", "NDT", DstRule::NorthAmerica),
    dst_zone("America/Toronto", -10, "EST", "EDT", DstRule::NorthAmerica),
    dst_zone(
        "America/Vancouver",
        -16,
        "PST",
        "PDT",
        DstRule::NorthAmerica,
    ),
    dst_zone("America/Winnipeg", -12, "CST", "CDT", DstRule::NorthAmerica),
    fixed_zone("Asia/Almaty", 10, "AQTT"),
    fixed_zone("Asia/Amman", 6, "EET"),
    fixed_zone("Asia/Baghdad", 6, "AST"),
    fixed_zone("Asia/Baku", 8, "AZT"),
    fixed_zone("Asia/Bangkok", 14, "ICT"),
    fixed_zone("Asia/Calcutta", 11, "IST"),
    fixed_zone("Asia/Chongqing", 16, "CST"),
    fixed_zone("Asia/Colombo", 11, "IST"),
    fixed_zone("Asia/Dhaka", 12, "BST"),
    fixed_zone("Asia/Dubai", 8, "GST"),
    fixed_zone("Asia/Harbin", 16, "CST"),
    fixed_zone("Asia/Ho_Chi_Minh", 14, "ICT"),
    fixed_zone("Asia/Hong_Kong", 16, "HKT"),
    fixed_zone("Asia/Irkutsk", 16, "IRKT"),
    fixed_zone("Asia/Jakarta", 14, "WIB"),
    fixed_zone("Asia/Jayapura", 18, "WIT"),
    fixed_zone("Asia/Kabul", 9, "AFT"),
    fixed_zone("Asia/Karachi", 10, "PKT"),
    fixed_zone("Asia/Kolkata", 11, "IST"),
    fixed_zone("Asia/Kuala_Lumpur", 16, "MYT"),
    fixed_zone("Asia/Kuwait", 6, "AST"),
    fixed_zone("Asia/Macau", 16, "MOP"),
    fixed_zone("Asia/Makassar", 16, "WITA"),
    fixed_zone("Asia/Manila", 16, "PHT"),
    fixed_zone("Asia/Muscat", 8, "GST"),
    fixed_zone("Asia/Novosibirsk", 14, "NOVT"),
    fixed_zone("Asia/Phnom_Penh", 14, "ICT"),
    fixed_zone("Asia/Pyongyang", 18, "KST"),
    fixed_zone("Asia/Qatar", 6, "AST"),
    fixed_zone("Asia/Rangoon", 13, "MMT"),
    fixed_zone("Asia/Riyadh", 6, "AST"),
    fixed_zone("Asia/Saigon", 14, "ICT"),
    fixed_zone("Asia/Seoul", 18, "KST"),
    fixed_zone("Asia/Shanghai", 16, "CST"),
    fixed_zone("Asia/Singapore", 16, "SGT"),
    fixed_zone("Asia/Taipei", 16, "CST"),
    fixed_zone("Asia/Tashkent", 10, "UZT"),
    fixed_zone("Asia/Tbilisi", 8, "GET"),
    fixed_zone("Asia/Tokyo", 18, "JST"),
    fixed_zone("Asia/Urumqi", 12, "XJT"),
    fixed_zone("Asia/Vientiane", 14, "ICT"),
    fixed_zone("Asia/Vladivostok", 20, "VLAT"),
    fixed_zone("Asia/Yangon", 13, "MMT"),
    fixed_zone("Asia/Yekaterinburg", 10, "YEKT"),
    fixed_zone("Asia/Yerevan", 8, "AMT"),
    dst_zone("Atlantic/Azores", -2, "AZOT", "AZOST", DstRule::Europe),
    dst_zone("Atlantic/Canary", 0, "WET", "WEST", DstRule::Europe),
    fixed_zone("Atlantic/Reykjavik", 0, "GMT"),
    dst_zone(
        "Australia/Adelaide",
        19,
        "ACST",
        "ACDT",
        DstRule::AustraliaSouth,
    ),
    fixed_zone("Australia/Brisbane", 20, "AEST"),
    fixed_zone("Australia/Darwin", 19, "ACST"),
    dst_zone(
        "Australia/Hobart",
        20,
        "AEST",
        "AEDT",
        DstRule::AustraliaSouth,
    ),
    dst_zone(
        "Australia/Melbourne",
        20,
        "AEST",
        "AEDT",
        DstRule::AustraliaSouth,
    ),
    fixed_zone("Australia/Perth", 16, "AWST"),
    dst_zone(
        "Australia/Sydney",
        20,
        "AEST",
        "AEDT",
        DstRule::AustraliaSouth,
    ),
    fixed_zone("Etc/GMT", 0, "GMT"),
    fixed_zone("Etc/UTC", 0, "UTC"),
    dst_zone("Europe/Amsterdam", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Athens", 4, "EET", "EEST", DstRule::Europe),
    dst_zone("Europe/Belgrade", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Berlin", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Brussels", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Bucharest", 4, "EET", "EEST", DstRule::Europe),
    dst_zone("Europe/Budapest", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Copenhagen", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Dublin", 0, "GMT", "IST", DstRule::Europe),
    dst_zone("Europe/Frankfurt", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Helsinki", 4, "EET", "EEST", DstRule::Europe),
    fixed_zone("Europe/Istanbul", 6, "TRT"),
    dst_zone("Europe/Kiev", 4, "EET", "EEST", DstRule::Europe),
    dst_zone("Europe/Kyiv", 4, "EET", "EEST", DstRule::Europe),
    dst_zone("Europe/Lisbon", 0, "WET", "WEST", DstRule::Europe),
    dst_zone("Europe/London", 0, "GMT", "BST", DstRule::Europe),
    dst_zone("Europe/Madrid", 2, "CET", "CEST", DstRule::Europe),
    fixed_zone("Europe/Minsk", 6, "MSK"),
    fixed_zone("Europe/Moscow", 6, "MSK"),
    dst_zone("Europe/Oslo", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Paris", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Prague", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Riga", 4, "EET", "EEST", DstRule::Europe),
    dst_zone("Europe/Rome", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Sofia", 4, "EET", "EEST", DstRule::Europe),
    dst_zone("Europe/Stockholm", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Tallinn", 4, "EET", "EEST", DstRule::Europe),
    dst_zone("Europe/Vienna", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Vilnius", 4, "EET", "EEST", DstRule::Europe),
    dst_zone("Europe/Warsaw", 2, "CET", "CEST", DstRule::Europe),
    dst_zone("Europe/Zurich", 2, "CET", "CEST", DstRule::Europe),
    fixed_zone("GMT", 0, "UTC"),
    dst_zone("Pacific/Auckland", 24, "NZST", "NZDT", DstRule::NewZealand),
    fixed_zone("Pacific/Fiji", 24, "FJT"),
    fixed_zone("Pacific/Guam", 20, "ChST"),
    fixed_zone("Pacific/Honolulu", -20, "HST"),
    fixed_zone("UTC", 0, "UTC"),
];

fn eval_zone_entry(entry: &ZoneEntry, unix_secs: i64) -> (i64, &'static str) {
    let (year, ..) = unix_secs_to_utc_parts(unix_secs);
    let dst_secs = entry.std_secs.saturating_add(3_600);
    let is_dst = match entry.rule {
        DstRule::Fixed => false,
        DstRule::NorthAmerica => {
            let start = days_from_civil(year, 3, nth_sunday_day(year, 3, 2))
                .saturating_mul(86_400)
                .saturating_add(2 * 3_600)
                .saturating_sub(entry.std_secs);
            let end = days_from_civil(year, 11, nth_sunday_day(year, 11, 1))
                .saturating_mul(86_400)
                .saturating_add(2 * 3_600)
                .saturating_sub(dst_secs);
            unix_secs >= start && unix_secs < end
        }
        DstRule::Europe => {
            let start = days_from_civil(year, 3, last_sunday_day(year, 3))
                .saturating_mul(86_400)
                .saturating_add(3_600);
            let end = days_from_civil(year, 10, last_sunday_day(year, 10))
                .saturating_mul(86_400)
                .saturating_add(3_600);
            unix_secs >= start && unix_secs < end
        }
        DstRule::AustraliaSouth => {
            let apr_end = days_from_civil(year, 4, nth_sunday_day(year, 4, 1))
                .saturating_mul(86_400)
                .saturating_add(3 * 3_600)
                .saturating_sub(dst_secs);
            let oct_start = days_from_civil(year, 10, nth_sunday_day(year, 10, 1))
                .saturating_mul(86_400)
                .saturating_add(2 * 3_600)
                .saturating_sub(entry.std_secs);
            unix_secs < apr_end || unix_secs >= oct_start
        }
        DstRule::NewZealand => {
            let apr_end = days_from_civil(year, 4, nth_sunday_day(year, 4, 1))
                .saturating_mul(86_400)
                .saturating_add(3 * 3_600)
                .saturating_sub(dst_secs);
            let sep_start = days_from_civil(year, 9, last_sunday_day(year, 9))
                .saturating_mul(86_400)
                .saturating_add(2 * 3_600)
                .saturating_sub(entry.std_secs);
            unix_secs < apr_end || unix_secs >= sep_start
        }
    };
    if is_dst {
        (dst_secs, entry.dst_abbr)
    } else {
        (entry.std_secs, entry.std_abbr)
    }
}

fn parse_etc_gmt(zone: &str) -> Option<(i64, &'static str)> {
    // IANA POSIX sign inversion: Etc/GMT-8 is UTC+8, Etc/GMT+5 is UTC-5.
    let rest = if zone.len() >= 7
        && zone
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("etc/gmt"))
    {
        zone.get(7..)?
    } else {
        return None;
    };
    if rest.is_empty() || rest == "+0" || rest == "-0" {
        return Some((0, "GMT"));
    }
    let hours: i64 = match rest {
        "-14" => 14,
        "-13" => 13,
        "-12" => 12,
        "-11" => 11,
        "-10" => 10,
        "-9" => 9,
        "-8" => 8,
        "-7" => 7,
        "-6" => 6,
        "-5" => 5,
        "-4" => 4,
        "-3" => 3,
        "-2" => 2,
        "-1" => 1,
        "+1" => -1,
        "+2" => -2,
        "+3" => -3,
        "+4" => -4,
        "+5" => -5,
        "+6" => -6,
        "+7" => -7,
        "+8" => -8,
        "+9" => -9,
        "+10" => -10,
        "+11" => -11,
        "+12" => -12,
        _ => return None,
    };
    Some((hours * 3_600, "GMT"))
}

/// Computes `(offset_secs, tz_abbr)` for supported city IANA zone names at `unix_secs`.
pub fn city_utc_offset_secs(zone: &str, unix_secs: i64) -> Option<(i64, &'static str)> {
    if let Ok(idx) = WORLD_ZONES.binary_search_by(|z| {
        z.name
            .bytes()
            .map(|b| b.to_ascii_lowercase())
            .cmp(zone.bytes().map(|b| b.to_ascii_lowercase()))
    }) {
        return Some(eval_zone_entry(&WORLD_ZONES[idx], unix_secs));
    }
    parse_etc_gmt(zone)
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

        // Northern winter (Dec) vs Northern summer (Jul)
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
            city_utc_offset_secs("America/Los_Angeles", winter),
            Some((-8 * 3_600, "PST"))
        );
        assert_eq!(
            city_utc_offset_secs("America/Los_Angeles", summer),
            Some((-7 * 3_600, "PDT"))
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
        assert_eq!(
            city_utc_offset_secs("Australia/Adelaide", winter),
            Some((10 * 3_600 + 1_800, "ACDT"))
        );
        assert_eq!(
            city_utc_offset_secs("Pacific/Auckland", winter),
            Some((13 * 3_600, "NZDT"))
        );
        assert_eq!(
            city_utc_offset_secs("Pacific/Auckland", summer),
            Some((12 * 3_600, "NZST"))
        );
        assert_eq!(
            city_utc_offset_secs("Europe/Moscow", winter),
            Some((3 * 3_600, "MSK"))
        );
        assert_eq!(
            city_utc_offset_secs("Asia/Kolkata", winter),
            Some((5 * 3_600 + 1_800, "IST"))
        );
        assert_eq!(
            city_utc_offset_secs("Asia/Dubai", winter),
            Some((4 * 3_600, "GST"))
        );
        assert_eq!(
            city_utc_offset_secs("Australia/Perth", winter),
            Some((8 * 3_600, "AWST"))
        );
        assert_eq!(
            city_utc_offset_secs("etc/gmt-8", winter),
            Some((8 * 3_600, "GMT"))
        );
        assert_eq!(
            city_utc_offset_secs("Etc/GMT+5", winter),
            Some((-5 * 3_600, "GMT"))
        );
        assert_eq!(parse_date_ymd("未找到日期测试"), None);
        assert_eq!(parse_date_ymd("+202-+1-+2"), None);
        assert_eq!(parse_flexible_utc_secs("今天下午三点开会啦测试时间"), None);
        assert_eq!(parse_flexible_utc_secs("2026-01-01 中文:中文"), None);
        assert_eq!(parse_flexible_utc_secs("2026-01-01 +8:+5:-0"), None);
        assert_eq!(parse_flexible_utc_secs("2026-01-01T00:00:00++8:+0"), None);
        assert_eq!(parse_flexible_utc_secs("2026-01-01T12:30.5Z"), None);
        assert_eq!(parse_flexible_utc_secs("2026-01-01 12:30.5"), None);

        // Numeric ±HHMM offset and leap second 60 support
        assert_eq!(
            parse_flexible_utc_secs("2026-12-11T08:00:00+0800"),
            Some(1_796_947_200)
        );
        assert!(parse_flexible_utc_secs("2016-12-31T23:59:60Z").is_some());
        assert_eq!(
            format_utc_iso8601(days_from_civil(-5, 1, 1) * 86_400),
            "-0005-01-01T00:00:00Z"
        );

        // Saturating extreme i64 inputs must never overflow/panic
        let _ = days_from_civil(i64::MIN, 1, 1);
        let _ = days_from_civil(i64::MAX, 12, 31);
        let _ = weekday_from_days(i64::MIN);
        let _ = weekday_from_days(i64::MAX);
        let _ = format_utc_iso8601(i64::MIN);
        let _ = format_utc_iso8601(i64::MAX);
        let _ = city_utc_offset_secs("America/New_York", i64::MIN);
        let _ = city_utc_offset_secs("America/New_York", i64::MAX);
        assert!(
            WORLD_ZONES.windows(2).all(|w| {
                w[0].name
                    .bytes()
                    .map(|b| b.to_ascii_lowercase())
                    .lt(w[1].name.bytes().map(|b| b.to_ascii_lowercase()))
            }),
            "WORLD_ZONES must remain strictly sorted for binary search"
        );
    }
}
