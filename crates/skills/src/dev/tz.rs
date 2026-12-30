//! Static IANA city timezone lookup table with pure-Rust DST transition rules.

use rb_core::time::{days_from_civil, days_in_month, unix_secs_to_utc_parts, weekday_from_days};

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
pub(super) fn city_utc_offset_secs(zone: &str, unix_secs: i64) -> Option<(i64, &'static str)> {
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
pub(super) fn format_utc_offset(offset_secs: i64) -> String {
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
    fn dst_offsets_and_world_zones_sort_order() {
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
        assert_eq!(format_utc_offset(8 * 3_600), "+08:00");
        assert_eq!(format_utc_offset(-5 * 3_600 - 1_800), "-05:30");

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
