//! Open-Meteo geocoding & 3-day localized weather forecast (`weather`, `天气`).

use rb_core::Result;
use rb_core::i18n::{self, Locale, LocaleTable};
use serde::Deserialize;

use crate::skills::geo::geocode_place;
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
    current: ForecastCurrent,
    daily: ForecastDaily,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ForecastCurrent {
    temperature_2m: f64,
    relative_humidity_2m: i64,
    apparent_temperature: f64,
    weather_code: i64,
    wind_speed_10m: f64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ForecastDaily {
    time: Vec<String>,
    weather_code: Vec<i64>,
    temperature_2m_max: Vec<f64>,
    temperature_2m_min: Vec<f64>,
    precipitation_probability_max: Vec<i64>,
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

pub(crate) async fn run_weather(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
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

    let (emoji, desc) = wmo_desc(ctx.locale, fc.current.weather_code);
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

    for (i, date) in fc.daily.time.iter().take(3).enumerate() {
        let (Some(&dc), Some(&tmax), Some(&tmin)) = (
            fc.daily.weather_code.get(i),
            fc.daily.temperature_2m_max.get(i),
            fc.daily.temperature_2m_min.get(i),
        ) else {
            break;
        };
        let (de, dd) = wmo_desc(ctx.locale, dc);
        let prob = fc
            .daily
            .precipitation_probability_max
            .get(i)
            .copied()
            .filter(|&p| p > 0)
            .map_or_else(String::new, |p| format!(" ☔{p}%"));
        lines.push(format!("📅 {date} · {de} {dd} {tmin:.0}~{tmax:.0}°C{prob}"));
    }
    ctx.reply(lines.join("\n"))
}
