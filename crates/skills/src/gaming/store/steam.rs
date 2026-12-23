//! Steam storefront search, pricing, review summary, and live player counts.

use std::borrow::Cow;
use std::collections::HashMap;

use rb_core::ui::compact_count;
use rb_core::{Result, json_struct};
use url::Url;

use super::STORE_TEXT;
use crate::net::{BROWSER_UA, percent_encode_component};
use crate::{SkillContext, SkillOutcome};

const STEAM_SEARCH_URL: &str = "https://store.steampowered.com/api/storesearch/";
const STEAM_DETAILS_URL: &str = "https://store.steampowered.com/api/appdetails";
const STEAM_REVIEWS_URL: &str = "https://store.steampowered.com/appreviews";
const STEAM_PLAYERS_URL: &str =
    "https://api.steampowered.com/ISteamUserStats/GetNumberOfCurrentPlayers/v1/";

fn parse_steam_query(arg: &str) -> Option<(Option<i64>, &str)> {
    let s = arg.trim();
    if s.is_empty() {
        return None;
    }
    if s.contains("store.steampowered.com/app/") {
        let norm = if s.starts_with("http://") || s.starts_with("https://") {
            Cow::Borrowed(s)
        } else {
            Cow::Owned(format!("https://{}", s.trim_start_matches('/')))
        };
        if let Ok(u) = Url::parse(&norm) {
            let parts: Vec<&str> = u.path().trim_matches('/').split('/').collect();
            if let Some(id) = parts
                .windows(2)
                .find_map(|w| (w[0] == "app").then(|| w[1].parse::<i64>().ok()).flatten())
                .filter(|&id| id > 0)
            {
                return Some((Some(id), ""));
            }
        }
    }
    if let Ok(id) = s.parse::<i64>()
        && id > 0
    {
        return Some((Some(id), ""));
    }
    Some((None, s))
}

json_struct! { struct SteamSearchResp { items: Vec<SteamSearchItem> } }
json_struct! { struct SteamSearchItem { id: i64 } }
json_struct! { struct SteamAppDetailEntry { success: bool, data: SteamAppData } }
json_struct! { struct SteamAppData { name: String, is_free: bool, price_overview: Option<SteamPrice> } }
json_struct! { struct SteamPrice { initial_formatted: String, final_formatted: String, discount_percent: i64 } }
json_struct! { struct SteamReviewsResp { success: i64, query_summary: SteamReviewSummary } }
json_struct! { struct SteamReviewSummary { review_score_desc: String, total_positive: i64, total_reviews: i64 } }
json_struct! { struct SteamPlayersResp { response: SteamPlayersInner } }
json_struct! { struct SteamPlayersInner { player_count: i64, result: i64 } }

pub(crate) async fn run_steam(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&STORE_TEXT);
    let Some((maybe_id, term)) = parse_steam_query(ctx.arg_or_ref()) else {
        return Err(ctx.usage(txt.steam_syntax, txt.steam_example));
    };
    let hdrs = [("User-Agent", BROWSER_UA), ("Accept", "application/json")];
    let app_id = if let Some(id) = maybe_id {
        id
    } else {
        let url = format!(
            "{STEAM_SEARCH_URL}?term={}&l={}&cc={}",
            percent_encode_component(term),
            txt.steam_lang,
            txt.steam_cc
        );
        let sr: SteamSearchResp = ctx.get_json_with(&url, &hdrs).await?;
        sr.items
            .into_iter()
            .next()
            .filter(|it| it.id > 0)
            .map(|it| it.id)
            .ok_or_else(|| ctx.not_found(txt.steam_not_found, &[("term", term)]))?
    };

    let id_str = app_id.to_string();
    let detail_url = format!(
        "{STEAM_DETAILS_URL}?appids={id_str}&cc={}&l={}",
        txt.steam_cc, txt.steam_lang
    );
    let rev_url = format!(
        "{STEAM_REVIEWS_URL}/{id_str}?json=1&language=all&purchase_type=all&num_per_page=0"
    );
    let players_url = format!("{STEAM_PLAYERS_URL}?appid={id_str}");
    let (det_res, rev_res, pl_res) = tokio::join!(
        ctx.get_json_with::<HashMap<String, SteamAppDetailEntry>>(&detail_url, &hdrs),
        ctx.get_json_with::<SteamReviewsResp>(&rev_url, &hdrs),
        ctx.get_json_with::<SteamPlayersResp>(&players_url, &hdrs),
    );
    let entry = det_res?
        .remove(&id_str)
        .filter(|e| e.success && !e.data.name.is_empty())
        .ok_or_else(|| ctx.not_found(txt.steam_appid_not_found, &[("id", &id_str)]))?;

    if ctx.has_tag("raw") {
        let mut obj = serde_json::json!({
            "appId": app_id,
            "name": entry.data.name,
            "isFree": entry.data.is_free,
        });
        if let Some(p) = &entry.data.price_overview {
            obj["price"] = serde_json::json!({
                "initial": p.initial_formatted,
                "final": p.final_formatted,
                "discountPercent": p.discount_percent,
            });
        }
        if let Ok(rev) = &rev_res
            && rev.success == 1
        {
            obj["reviews"] = serde_json::json!({
                "summary": rev.query_summary.review_score_desc,
                "positive": rev.query_summary.total_positive,
                "total": rev.query_summary.total_reviews,
            });
        }
        if let Ok(pl) = &pl_res
            && pl.response.result == 1
        {
            obj["players"] = serde_json::json!(pl.response.player_count);
        }
        return ctx.reply_json(obj);
    }

    let mut lines = vec![format!("🎮 {} (AppID: {app_id})", entry.data.name)];
    if entry.data.is_free {
        lines.push(txt.steam_free.to_string());
    } else if let Some(p) = &entry.data.price_overview {
        if p.discount_percent > 0 && !p.final_formatted.is_empty() {
            lines.push(ctx.render_fmt(
                txt.steam_discount,
                &[
                    ("final_p", &p.final_formatted),
                    ("pct", &p.discount_percent),
                    ("init_p", &p.initial_formatted),
                ],
            ));
        } else if !p.final_formatted.is_empty() {
            lines.push(format!("💰 {}", p.final_formatted));
        } else if !p.initial_formatted.is_empty() {
            lines.push(format!("💰 {}", p.initial_formatted));
        }
    }

    let mut stats = Vec::new();
    if let Ok(rev) = rev_res
        && rev.success == 1
        && !rev.query_summary.review_score_desc.is_empty()
    {
        if rev.query_summary.total_reviews > 0 {
            #[allow(
                clippy::cast_precision_loss,
                reason = "Steam review percentage display"
            )]
            let pct = (rev.query_summary.total_positive as f64)
                / (rev.query_summary.total_reviews as f64)
                * 100.0;
            stats.push(ctx.render_fmt(
                txt.steam_reviews,
                &[
                    ("desc", &rev.query_summary.review_score_desc),
                    ("pct", &format_args!("{pct:.1}")),
                    (
                        "count",
                        &compact_count(ctx.locale, rev.query_summary.total_reviews),
                    ),
                ],
            ));
        } else {
            stats.push(format!("👍 {}", rev.query_summary.review_score_desc));
        }
    }
    if let Ok(pl) = pl_res
        && pl.response.result == 1
        && pl.response.player_count > 0
    {
        stats.push(ctx.render_fmt(
            txt.steam_online,
            &[(
                "count",
                &compact_count(ctx.locale, pl.response.player_count),
            )],
        ));
    }
    if !stats.is_empty() {
        lines.push(stats.join(" · "));
    }
    lines.push(format!("🔗 https://store.steampowered.com/app/{app_id}/"));
    ctx.reply(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::parse_steam_query;

    #[test]
    fn steam_query_parses_full_and_bare_urls_ids_and_keywords() {
        assert_eq!(
            parse_steam_query("https://store.steampowered.com/app/1245620/ELDEN_RING/"),
            Some((Some(1_245_620), ""))
        );
        assert_eq!(
            parse_steam_query("store.steampowered.com/app/1245620/ELDEN_RING/"),
            Some((Some(1_245_620), ""))
        );
        assert_eq!(parse_steam_query("1245620"), Some((Some(1_245_620), "")));
        assert_eq!(parse_steam_query("Elden Ring"), Some((None, "Elden Ring")));
    }
}
