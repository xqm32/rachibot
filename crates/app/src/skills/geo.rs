//! Shared Open-Meteo geocoding primitive reused across weather and world-clock skills.

use rb_core::Result;
use serde::Deserialize;

use crate::skills::SkillContext;
use crate::skills::net::percent_encode_component;

const OPEN_METEO_GEO_URL: &str = "https://geocoding-api.open-meteo.com/v1/search";

#[derive(Debug, Clone)]
pub(crate) struct GeocodedPlace {
    pub place: String,
    pub timezone: String,
    pub latitude: f64,
    pub longitude: f64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GeoResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    results: Vec<GeoResult>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GeoResult {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    country: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    admin1: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    timezone: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    latitude: f64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    longitude: f64,
}

/// Resolves a city/place string via Open-Meteo geocoding.
pub(crate) async fn geocode_place(
    ctx: SkillContext<'_>,
    query: &str,
) -> Result<Option<GeocodedPlace>> {
    let url = format!(
        "{OPEN_METEO_GEO_URL}?name={}&count=1&language={}&format=json",
        percent_encode_component(query),
        ctx.locale.as_str()
    );
    let geo: GeoResp = ctx.get_json(&url).await?;
    let Some(res) = geo.results.into_iter().next() else {
        return Ok(None);
    };
    let mut place = res.name.clone();
    if !res.admin1.is_empty() && res.admin1 != res.name {
        place.push_str(", ");
        place.push_str(&res.admin1);
    } else if !res.country.is_empty() {
        place.push_str(", ");
        place.push_str(&res.country);
    }
    Ok(Some(GeocodedPlace {
        place,
        timezone: res.timezone,
        latitude: res.latitude,
        longitude: res.longitude,
    }))
}
