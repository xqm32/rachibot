//! Open-Meteo geocoding & 3-day localized weather forecast (`weather`, `天气`).

use rb_core::Result;
use rb_core::i18n::{self, Locale, LocaleTable};
use serde::Deserialize;

use crate::skills::geo::{GeocodedPlace, geocode_place};
use crate::skills::{SkillContext, SkillOutcome};

const OPEN_METEO_FORECAST_URL: &str = "https://api.open-meteo.com/v1/forecast";

struct WeatherText {
    syntax: &'static str,
    example: &'static str,
    city_not_found: &'static str,
    current_line: &'static str,
    humidity_line: &'static str,
    clear: &'static str,
    partly_cloudy: &'static str,
    overcast: &'static str,
    fog: &'static str,
    drizzle: &'static str,
    rain: &'static str,
    snow: &'static str,
    thunder: &'static str,
}

static WEATHER_TEXT: LocaleTable<WeatherText> = LocaleTable {
    zh: &WeatherText {
        syntax: "/x weather <城市名> 或 /x 天气 <城市名>",
        example: "/x 天气 上海",
        city_not_found: "未找到城市：{city}",
        current_line: "{emoji} {place} · {desc} {temp}°C（体感 {apparent}°C）",
        humidity_line: "💧 湿度 {hum}% · 💨 风速 {wind} km/h",
        clear: "晴",
        partly_cloudy: "多云",
        overcast: "阴",
        fog: "雾",
        drizzle: "毛毛雨",
        rain: "雨",
        snow: "雪",
        thunder: "雷暴",
    },
    en: &WeatherText {
        syntax: "/x weather <city>",
        example: "/x weather Tokyo",
        city_not_found: "City not found: {city}",
        current_line: "{emoji} {place} · {desc} {temp}°C (Feels {apparent}°C)",
        humidity_line: "💧 Humidity {hum}% · 💨 Wind {wind} km/h",
        clear: "Clear",
        partly_cloudy: "Partly Cloudy",
        overcast: "Overcast",
        fog: "Fog",
        drizzle: "Drizzle",
        rain: "Rain",
        snow: "Snow",
        thunder: "Thunderstorm",
    },
};

#[derive(Deserialize, Default)]
#[serde(default)]
struct ForecastResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    current: ForecastCurrent,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    daily: ForecastDaily,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ForecastCurrent {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    temperature_2m: f64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    relative_humidity_2m: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    apparent_temperature: f64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    weather_code: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    wind_speed_10m: f64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ForecastDaily {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    time: Vec<Option<String>>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    weather_code: Vec<Option<i64>>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    temperature_2m_max: Vec<Option<f64>>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    temperature_2m_min: Vec<Option<f64>>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    precipitation_probability_max: Vec<Option<i64>>,
}

fn wmo_desc(loc: Locale, code: i64) -> (&'static str, String) {
    let txt = WEATHER_TEXT.get(loc);
    match code {
        0 => ("☀️", txt.clear.to_string()),
        1 | 2 => ("⛅", txt.partly_cloudy.to_string()),
        3 => ("☁️", txt.overcast.to_string()),
        45 | 48 => ("🌫️", txt.fog.to_string()),
        51 | 53 | 55 | 56 | 57 => ("🌦️", txt.drizzle.to_string()),
        61 | 63 | 65 | 66 | 67 | 80..=82 => ("🌧️", txt.rain.to_string()),
        71 | 73 | 75 | 77 | 85 | 86 => ("❄️", txt.snow.to_string()),
        95 | 96 | 99 => ("⛈️", txt.thunder.to_string()),
        _ => ("🌡️", format!("WMO {code}")),
    }
}

fn format_weather_reply(loc: Locale, place: &GeocodedPlace, fc: &ForecastResp) -> String {
    let txt = WEATHER_TEXT.get(loc);
    let (emoji, desc) = wmo_desc(loc, fc.current.weather_code);
    let temp_s = format!("{:.1}", fc.current.temperature_2m);
    let app_s = format!("{:.1}", fc.current.apparent_temperature);
    let hum_s = fc.current.relative_humidity_2m.to_string();
    let wind_s = format!("{:.1}", fc.current.wind_speed_10m);

    let mut lines = vec![
        i18n::render(
            txt.current_line,
            &[
                ("emoji", emoji),
                ("place", &place.place),
                ("desc", &desc),
                ("temp", &temp_s),
                ("apparent", &app_s),
            ],
        ),
        i18n::render(txt.humidity_line, &[("hum", &hum_s), ("wind", &wind_s)]),
    ];

    for (i, date_opt) in fc.daily.time.iter().take(3).enumerate() {
        let (Some(date), Some(dc), Some(tmax), Some(tmin)) = (
            date_opt.as_deref().filter(|s| !s.is_empty()),
            fc.daily.weather_code.get(i).copied().flatten(),
            fc.daily.temperature_2m_max.get(i).copied().flatten(),
            fc.daily.temperature_2m_min.get(i).copied().flatten(),
        ) else {
            continue;
        };
        let (de, dd) = wmo_desc(loc, dc);
        let prob = fc
            .daily
            .precipitation_probability_max
            .get(i)
            .copied()
            .flatten()
            .filter(|&p| p > 0)
            .map_or_else(String::new, |p| format!(" ☔{p}%"));
        lines.push(format!("📅 {date} · {de} {dd} {tmin:.0}~{tmax:.0}°C{prob}"));
    }
    lines.join("\n")
}

fn is_english_weather_prose(raw: &str) -> bool {
    let mut words = raw.split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    if words.next().is_none() {
        return false;
    }
    if raw.split_whitespace().count() > 4 {
        return true;
    }
    if raw.eq_ignore_ascii_case("the hague") {
        return false;
    }
    matches!(
        first.to_ascii_lowercase().as_str(),
        "is" | "was"
            | "are"
            | "were"
            | "in"
            | "for"
            | "of"
            | "on"
            | "at"
            | "to"
            | "the"
            | "a"
            | "an"
            | "my"
            | "our"
            | "your"
            | "this"
            | "that"
            | "it"
            | "how"
            | "what"
            | "why"
            | "when"
            | "where"
            | "forecast"
            | "report"
            | "today"
            | "tomorrow"
            | "tonight"
            | "vs"
            | "versus"
            | "and"
            | "or"
            | "like"
            | "here"
            | "there"
            | "looks"
            | "seems"
            | "feels"
            | "has"
            | "have"
            | "will"
            | "would"
            | "can"
            | "could"
            | "should"
            | "getting"
            | "turning"
    )
}

pub(crate) async fn run_weather(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let arg_trimmed = ctx.arg().trim();
    if !arg_trimmed.is_empty() && is_english_weather_prose(arg_trimmed) {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&WEATHER_TEXT);
    let city = ctx.arg_or_ref();
    if city.is_empty() {
        return Err(ctx.usage(txt.syntax, txt.example));
    }
    let Some(place) = geocode_place(ctx, city).await? else {
        return Err(ctx.not_found(txt.city_not_found, &[("city", city)]));
    };

    let url = format!(
        "{OPEN_METEO_FORECAST_URL}?latitude={:.4}&longitude={:.4}&current=temperature_2m,relative_humidity_2m,apparent_temperature,weather_code,wind_speed_10m&daily=weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max&forecast_days=3&timezone=auto",
        place.latitude, place.longitude
    );
    let fc: ForecastResp = ctx.get_json(&url).await?;
    if ctx.has_tag("raw") {
        return ctx.reply_json(serde_json::json!({
            "place": place.place,
            "timezone": place.timezone,
            "latitude": place.latitude,
            "longitude": place.longitude,
            "current": {
                "temperatureC": fc.current.temperature_2m,
                "apparentTemperatureC": fc.current.apparent_temperature,
                "humidityPct": fc.current.relative_humidity_2m,
                "weatherCode": fc.current.weather_code,
                "windSpeedKmh": fc.current.wind_speed_10m,
            },
            "daily": {
                "dates": fc.daily.time,
                "weatherCodes": fc.daily.weather_code,
                "tempMaxC": fc.daily.temperature_2m_max,
                "tempMinC": fc.daily.temperature_2m_min,
                "precipProbPct": fc.daily.precipitation_probability_max,
            },
        }));
    }

    ctx.reply(format_weather_reply(ctx.locale, &place, &fc))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn decodes_and_formats_nullable_open_meteo_arrays() {
        let raw = r#"{
            "current": {
                "temperature_2m": 21.5,
                "relative_humidity_2m": 55,
                "apparent_temperature": 21.0,
                "weather_code": 1,
                "wind_speed_10m": 8.2
            },
            "daily": {
                "time": ["2026-12-14", "2026-12-15", "2026-12-16"],
                "weather_code": [1, null, 61],
                "temperature_2m_max": [23.0, 20.0, 18.0],
                "temperature_2m_min": [12.0, 11.0, 10.0],
                "precipitation_probability_max": [null, 20, 80]
            }
        }"#;
        let fc: ForecastResp = serde_json::from_str(raw).unwrap();
        let place = GeocodedPlace {
            place: "Tokyo".to_string(),
            timezone: "Asia/Tokyo".to_string(),
            latitude: 35.68,
            longitude: 139.76,
        };
        let rendered = format_weather_reply(Locale::En, &place, &fc);
        assert!(rendered.contains("2026-12-14"));
        assert!(!rendered.contains("2026-12-15"));
        assert!(rendered.contains("2026-12-16") && rendered.contains("☔80%"));

        assert!(!is_english_weather_prose("New York"));
        assert!(!is_english_weather_prose("Ho Chi Minh City"));
        assert!(!is_english_weather_prose("The Hague"));
    }

    #[tokio::test]
    async fn weather_english_prose_passes_through() {
        let rt = crate::testing::test_runtime();
        for msg in [
            "weather is nice today",
            "weather forecast for the weekend",
            "weather like in seattle",
        ] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let out = crate::skills::dispatch_message(
                &rt,
                &inv,
                &inv.msg,
                rb_core::i18n::Locale::En,
                1_796_947_200,
            )
            .await
            .unwrap();
            assert_eq!(out, crate::skills::SkillOutcome::Pass, "msg={msg}");
        }
    }
}
