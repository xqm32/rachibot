//! World clock, epoch conversion, and Open-Meteo city timezone lookup (`time`).

use rb_core::Result;
use rb_core::i18n::{self, LocaleTable};
use rb_core::time::{
    SHANGHAI_OFFSET_SECS, city_utc_offset_secs, format_offset_datetime, format_shanghai_datetime,
    format_utc_iso8601, format_utc_offset, parse_datetime_with_default_offset,
    unix_secs_to_utc_parts, weekday_from_days,
};

use crate::skills::geo::geocode_place;
use crate::skills::{SkillContext, SkillOutcome};

struct TimeText {
    just_now: &'static str,
    rel_future: &'static str,
    rel_past: &'static str,
    clock_labels: [&'static str; 5],
    city_not_found: &'static str,
}

static TIME_TEXT: LocaleTable<TimeText> = LocaleTable {
    zh: &TimeText {
        just_now: "刚刚",
        rel_future: "{span}后",
        rel_past: "{span}前",
        clock_labels: ["🇨🇳 上海", "🇯🇵 东京", "🇺🇸 纽约", "🇬🇧 伦敦", "🌐 UTC"],
        city_not_found: "未找到城市或时区：{q}",
    },
    en: &TimeText {
        just_now: "just now",
        rel_future: "in {span}",
        rel_past: "{span} ago",
        clock_labels: [
            "🇨🇳 Shanghai",
            "🇯🇵 Tokyo",
            "🇺🇸 New York",
            "🇬🇧 London",
            "🌐 UTC",
        ],
        city_not_found: "City or timezone not found: {q}",
    },
};

static CITY_UTC: LocaleTable<&'static str> = LocaleTable {
    zh: &"UTC",
    en: &"UTC",
};
static CITY_SHANGHAI: LocaleTable<&'static str> = LocaleTable {
    zh: &"上海",
    en: &"Shanghai",
};
static CITY_BEIJING: LocaleTable<&'static str> = LocaleTable {
    zh: &"北京",
    en: &"Beijing",
};
static CITY_HK: LocaleTable<&'static str> = LocaleTable {
    zh: &"香港",
    en: &"Hong Kong",
};
static CITY_TAIPEI: LocaleTable<&'static str> = LocaleTable {
    zh: &"台北",
    en: &"Taipei",
};
static CITY_TOKYO: LocaleTable<&'static str> = LocaleTable {
    zh: &"东京",
    en: &"Tokyo",
};
static CITY_SEOUL: LocaleTable<&'static str> = LocaleTable {
    zh: &"首尔",
    en: &"Seoul",
};
static CITY_SINGAPORE: LocaleTable<&'static str> = LocaleTable {
    zh: &"新加坡",
    en: &"Singapore",
};
static CITY_NYC: LocaleTable<&'static str> = LocaleTable {
    zh: &"纽约",
    en: &"New York",
};
static CITY_LA: LocaleTable<&'static str> = LocaleTable {
    zh: &"洛杉矶",
    en: &"Los Angeles",
};
static CITY_LONDON: LocaleTable<&'static str> = LocaleTable {
    zh: &"伦敦",
    en: &"London",
};
static CITY_PARIS: LocaleTable<&'static str> = LocaleTable {
    zh: &"巴黎",
    en: &"Paris",
};
static CITY_BERLIN: LocaleTable<&'static str> = LocaleTable {
    zh: &"柏林",
    en: &"Berlin",
};
static CITY_SYDNEY: LocaleTable<&'static str> = LocaleTable {
    zh: &"悉尼",
    en: &"Sydney",
};

fn lookup_city_zone(raw: &str) -> Option<(&'static LocaleTable<&'static str>, &'static str)> {
    match raw.trim().to_ascii_lowercase().replace(' ', "").as_str() {
        "utc" | "gmt" => Some((&CITY_UTC, "UTC")),
        "shanghai" | "sh" | "上海" => Some((&CITY_SHANGHAI, "Asia/Shanghai")),
        "beijing" | "bj" | "北京" => Some((&CITY_BEIJING, "Asia/Shanghai")),
        "hk" | "hongkong" | "香港" => Some((&CITY_HK, "Asia/Hong_Kong")),
        "taipei" | "台北" => Some((&CITY_TAIPEI, "Asia/Taipei")),
        "tokyo" | "jp" | "东京" => Some((&CITY_TOKYO, "Asia/Tokyo")),
        "seoul" | "kr" | "首尔" => Some((&CITY_SEOUL, "Asia/Seoul")),
        "singapore" | "sg" | "新加坡" => Some((&CITY_SINGAPORE, "Asia/Singapore")),
        "nyc" | "ny" | "newyork" | "纽约" | "美东" => Some((&CITY_NYC, "America/New_York")),
        "sf" | "la" | "pt" | "pst" | "旧金山" | "洛杉矶" | "美西" => {
            Some((&CITY_LA, "America/Los_Angeles"))
        }
        "london" | "uk" | "伦敦" => Some((&CITY_LONDON, "Europe/London")),
        "paris" | "巴黎" => Some((&CITY_PARIS, "Europe/Paris")),
        "berlin" | "柏林" => Some((&CITY_BERLIN, "Europe/Berlin")),
        "sydney" | "悉尼" => Some((&CITY_SYDNEY, "Australia/Sydney")),
        _ => None,
    }
}

pub(crate) fn format_rel_time(
    txt_just_now: &str,
    txt_future: &str,
    txt_past: &str,
    delta_secs: i64,
) -> String {
    if delta_secs == 0 {
        return txt_just_now.to_string();
    }
    let future = delta_secs < 0;
    let abs = delta_secs.unsigned_abs();
    let span = if abs < 60 {
        format!("{abs}s")
    } else if abs >= 86_400 {
        let d = abs / 86_400;
        let h = (abs % 86_400) / 3_600;
        let m = (abs % 3_600) / 60;
        format!("{d}d{h}h{m}m")
    } else {
        let h = abs / 3_600;
        let m = (abs % 3_600) / 60;
        if h > 0 {
            format!("{h}h{m}m")
        } else {
            format!("{m}m")
        }
    };
    i18n::render(
        if future { txt_future } else { txt_past },
        &[("span", &span)],
    )
}

fn format_zone_clock(unix_secs: i64, offset_secs: i64, abbr: &str) -> String {
    const WDS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let adj = unix_secs.saturating_add(offset_secs);
    let wd = WDS[usize::try_from(weekday_from_days(adj.div_euclid(86_400))).unwrap_or(0)];
    let (yr, mo, dy, hr, min, sec) = unix_secs_to_utc_parts(adj);
    format!(
        "{yr:04}-{mo:02}-{dy:02} {hr:02}:{min:02}:{sec:02} {wd} {abbr} ({})",
        format_utc_offset(offset_secs)
    )
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct OpenMeteoTzResp {
    utc_offset_seconds: Option<i64>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    timezone_abbreviation: String,
}

pub(crate) async fn run_time(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TIME_TEXT);
    let arg_trimmed = ctx.arg().trim();
    if arg_trimmed.split_whitespace().count() > 3 {
        return Ok(SkillOutcome::Pass);
    }
    let ref_trimmed = ctx.inv.ref_text.trim();
    let trimmed = if arg_trimmed.is_empty()
        && !ref_trimmed.is_empty()
        && !ref_trimmed.contains('\n')
        && ref_trimmed.len() <= 64
    {
        ref_trimmed
    } else {
        arg_trimmed
    };
    if trimmed.is_empty() {
        const ZONES: [&str; 5] = [
            "Asia/Shanghai",
            "Asia/Tokyo",
            "America/New_York",
            "Europe/London",
            "UTC",
        ];
        let mut lines: Vec<String> = ZONES
            .iter()
            .zip(txt.clock_labels.iter())
            .filter_map(|(zone, label)| {
                let (off, abbr) = city_utc_offset_secs(zone, ctx.now_unix)?;
                let dt = format_offset_datetime(ctx.now_unix, off);
                let wd = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][usize::try_from(
                    weekday_from_days(ctx.now_unix.saturating_add(off).div_euclid(86_400)),
                )
                .unwrap_or(0)];
                Some(format!("{label} · {dt} ({wd} {abbr})"))
            })
            .collect();
        lines.push(format!(
            "⏱️ {} s | {} ms",
            ctx.now_unix,
            ctx.now_unix.saturating_mul(1000)
        ));
        return ctx.reply(lines.join("\n"));
    }

    if trimmed.eq_ignore_ascii_case("now") {
        let sh = format_shanghai_datetime(ctx.now_unix);
        return ctx.reply(format!(
            "⏱️ {} s | {} ms\n🇨🇳 {sh} CST (+08:00)\n🌐 {}",
            ctx.now_unix,
            ctx.now_unix.saturating_mul(1000),
            format_utc_iso8601(ctx.now_unix)
        ));
    }

    if let Ok(val) = trimmed.parse::<i64>() {
        let (secs, unit) = if val.unsigned_abs() >= 100_000_000_000 {
            (val.div_euclid(1000), "ms")
        } else {
            (val, "s")
        };
        let rel = format_rel_time(
            txt.just_now,
            txt.rel_future,
            txt.rel_past,
            ctx.now_unix.saturating_sub(secs),
        );
        let sh = format_shanghai_datetime(secs);
        return ctx.reply(format!(
            "⏱️ {val} ({unit}, {rel})\n🇨🇳 {sh} CST\n🌐 {}",
            format_utc_iso8601(secs)
        ));
    }

    if let Some(secs) = parse_datetime_with_default_offset(trimmed, SHANGHAI_OFFSET_SECS) {
        let sh = format_shanghai_datetime(secs);
        return ctx.reply(format!(
            "⏱️ {secs} s | {} ms\n🇨🇳 {sh} CST\n🌐 {}",
            secs.saturating_mul(1000),
            format_utc_iso8601(secs)
        ));
    }

    if let Some((label_table, zone)) = lookup_city_zone(trimmed)
        && let Some((off, abbr)) = city_utc_offset_secs(zone, ctx.now_unix)
    {
        let label = *ctx.text(label_table);
        return ctx.reply(format!(
            "🕒 {label} ({zone})\n{}",
            format_zone_clock(ctx.now_unix, off, abbr)
        ));
    }

    if let Some((off, abbr)) = city_utc_offset_secs(trimmed, ctx.now_unix) {
        return ctx.reply(format!(
            "🕒 {trimmed} ({trimmed})\n{}",
            format_zone_clock(ctx.now_unix, off, abbr)
        ));
    }

    if !arg_trimmed.is_empty() && is_english_time_prose(arg_trimmed) {
        return Ok(SkillOutcome::Pass);
    }

    if let Some(place) = geocode_place(ctx, trimmed).await? {
        if let Some((off, abbr)) = city_utc_offset_secs(&place.timezone, ctx.now_unix) {
            return ctx.reply(format!(
                "🕒 {} ({})\n{}",
                place.place,
                place.timezone,
                format_zone_clock(ctx.now_unix, off, abbr)
            ));
        }
        let tz_url = format!(
            "https://api.open-meteo.com/v1/forecast?latitude={:.4}&longitude={:.4}&current=temperature_2m&forecast_days=1&timezone=auto",
            place.latitude, place.longitude
        );
        if let Ok(tz) = ctx.get_json::<OpenMeteoTzResp>(&tz_url).await
            && let Some(off) = tz.utc_offset_seconds
        {
            let abbr = if tz.timezone_abbreviation.trim().is_empty() {
                "LOC"
            } else {
                tz.timezone_abbreviation.trim()
            };
            return ctx.reply(format!(
                "🕒 {} ({})\n{}",
                place.place,
                place.timezone,
                format_zone_clock(ctx.now_unix, off, abbr)
            ));
        }
    }

    Err(ctx.not_found(txt.city_not_found, &[("q", trimmed)]))
}

fn is_english_time_prose(raw: &str) -> bool {
    let mut words = raw.split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    let lower = first.to_ascii_lowercase();
    if words.next().is_some() {
        matches!(
            lower.as_str(),
            "to" | "is"
                | "was"
                | "were"
                | "are"
                | "for"
                | "of"
                | "in"
                | "on"
                | "at"
                | "with"
                | "by"
                | "from"
                | "that"
                | "this"
                | "these"
                | "those"
                | "it"
                | "my"
                | "your"
                | "our"
                | "their"
                | "a"
                | "an"
                | "the"
                | "does"
                | "did"
                | "do"
                | "can"
                | "could"
                | "will"
                | "would"
                | "should"
                | "has"
                | "have"
                | "had"
                | "not"
                | "no"
                | "and"
                | "or"
                | "but"
                | "if"
                | "when"
                | "while"
                | "before"
                | "after"
                | "until"
                | "since"
                | "about"
                | "out"
                | "up"
                | "off"
                | "down"
                | "back"
                | "left"
                | "spent"
        )
    } else {
        matches!(
            lower.as_str(),
            "out" | "up" | "off" | "flies" | "complexity" | "left" | "spent"
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_core::{Reply, Request};

    use crate::skills::SkillOutcome;
    use crate::skills::dispatch_message;
    use crate::testing::test_runtime;

    #[tokio::test]
    async fn time_handles_i64_min_and_extreme_now_without_panic() {
        let rt = test_runtime();
        let min_s = i64::MIN.to_string();
        let inv = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: format!("time {min_s}"),
            ..Default::default()
        })
        .unwrap();
        let res = dispatch_message(&rt, &inv, &inv.msg, Locale::En, 1_700_000_000)
            .await
            .unwrap();
        assert!(matches!(res, SkillOutcome::Reply(_)));

        let inv_now = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "time now".to_string(),
            ..Default::default()
        })
        .unwrap();
        let res_now = dispatch_message(&rt, &inv_now, &inv_now.msg, Locale::En, i64::MAX)
            .await
            .unwrap();
        assert!(matches!(res_now, SkillOutcome::Reply(_)));
    }

    #[tokio::test]
    async fn time_passes_english_prose_and_keeps_city_lookup() {
        let rt = test_runtime();
        for msg in ["time to sleep", "time is money", "time flies"] {
            let inv = parse(Request {
                qq: "u1".to_string(),
                group: "g1".to_string(),
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let res = dispatch_message(&rt, &inv, &inv.msg, Locale::En, 1_700_000_000)
                .await
                .unwrap();
            assert_eq!(res, SkillOutcome::Pass, "msg={msg}");
        }

        let inv_tokyo = parse(Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: "time Tokyo".to_string(),
            ..Default::default()
        })
        .unwrap();
        match dispatch_message(&rt, &inv_tokyo, &inv_tokyo.msg, Locale::En, 1_700_000_000)
            .await
            .unwrap()
        {
            SkillOutcome::Reply(Reply::Text { text, .. }) => {
                assert!(text.contains("Asia/Tokyo"), "got {text:?}");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
}
