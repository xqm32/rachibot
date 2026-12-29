//! Epic Games free promotions (`free`/`喜加一`) and Bangumi ACG search (`bgm`).

use std::fmt::Write as _;

use rb_core::i18n::{self, Locale};
use rb_core::media::{collapse_whitespace, truncate_chars};
use rb_core::time::{format_shanghai_short, parse_flexible_utc_secs};
use rb_core::{Result, json_struct};
use serde::Serialize;

use super::{STORE_TEXT, StoreText};
use crate::net::{APP_UA, BROWSER_UA};
use crate::{SkillContext, SkillOutcome};

const EPIC_FREE_BASE_URL: &str =
    "https://store-site-backend-static.ak.epicgames.com/freeGamesPromotions";
const BANGUMI_SEARCH_URL: &str = "https://api.bgm.tv/v0/search/subjects?limit=4";

json_struct! { struct EpicPayload { data: EpicData } }
json_struct! { struct EpicData { #[serde(rename = "Catalog")] catalog: EpicCatalog } }
json_struct! { #[serde(rename_all = "camelCase")] struct EpicCatalog { search_store: EpicSearchStore } }
json_struct! { struct EpicSearchStore { elements: Vec<EpicElement> } }
json_struct! {
    #[serde(rename_all = "camelCase")]
    struct EpicElement {
        title: String,
        product_slug: String,
        url_slug: String,
        catalog_ns: EpicCatalogNs,
        promotions: Option<EpicPromotions>,
    }
}
json_struct! { struct EpicCatalogNs { mappings: Vec<EpicMapping> } }
json_struct! { #[serde(rename_all = "camelCase")] struct EpicMapping { page_slug: String, page_type: String } }
json_struct! {
    #[serde(rename_all = "camelCase")]
    struct EpicPromotions {
        promotional_offers: Vec<EpicOfferGroup>,
        upcoming_promotional_offers: Vec<EpicOfferGroup>,
    }
}
json_struct! { #[serde(rename_all = "camelCase")] struct EpicOfferGroup { promotional_offers: Vec<EpicOffer> } }
json_struct! {
    #[serde(rename_all = "camelCase")]
    struct EpicOffer {
        start_date: String,
        end_date: String,
        discount_setting: EpicDiscount,
    }
}
json_struct! { #[serde(rename_all = "camelCase")] struct EpicDiscount { discount_percentage: Option<i64> } }

fn find_active_free_end(groups: &[EpicOfferGroup], now_unix: i64) -> Option<i64> {
    groups
        .iter()
        .flat_map(|g| g.promotional_offers.iter())
        .filter(|o| o.discount_setting.discount_percentage == Some(0))
        .filter_map(|o| {
            let (st, ed) = (
                parse_flexible_utc_secs(&o.start_date)?,
                parse_flexible_utc_secs(&o.end_date)?,
            );
            (st <= now_unix && ed > now_unix).then_some(ed)
        })
        .min()
}

fn find_upcoming_free_window(promos: &EpicPromotions, now_unix: i64) -> Option<(i64, i64)> {
    promos
        .upcoming_promotional_offers
        .iter()
        .chain(promos.promotional_offers.iter())
        .flat_map(|g| g.promotional_offers.iter())
        .filter(|o| o.discount_setting.discount_percentage == Some(0))
        .filter_map(|o| {
            let (st, ed) = (
                parse_flexible_utc_secs(&o.start_date)?,
                parse_flexible_utc_secs(&o.end_date)?,
            );
            (st > now_unix && ed > st).then_some((st, ed))
        })
        .min_by_key(|(st, _)| *st)
}

fn valid_epic_slug(s: &str) -> Option<&str> {
    let trimmed = s.trim();
    (!trimmed.is_empty() && trimmed != "[]").then_some(trimmed)
}

fn format_epic_free_games(loc: Locale, payload: EpicPayload, now_unix: i64) -> String {
    let txt = STORE_TEXT.get(loc);
    let (mut current, mut upcoming) = (Vec::new(), Vec::new());

    for el in payload.data.catalog.search_store.elements {
        let Some(promos) = el.promotions else {
            continue;
        };
        let mut slug = valid_epic_slug(&el.product_slug).map_or_default(str::to_string);
        for mp in el.catalog_ns.mappings {
            if let Some(page_slug) = valid_epic_slug(&mp.page_slug) {
                slug = page_slug.to_string();
                if mp.page_type == "productHome" {
                    break;
                }
            }
        }
        if slug.is_empty()
            && let Some(url_slug) = valid_epic_slug(&el.url_slug)
        {
            slug = url_slug.to_string();
        }
        let game_url = match valid_epic_slug(slug.trim_end_matches("/home")) {
            None => "https://store.epicgames.com/free-games".to_string(),
            Some(valid) => format!("https://store.epicgames.com/p/{valid}"),
        };
        if let Some(ed) = find_active_free_end(&promos.promotional_offers, now_unix) {
            current.push((el.title, ed, game_url));
        } else if let Some((st, ed)) = find_upcoming_free_window(&promos, now_unix) {
            upcoming.push((el.title, st, ed));
        }
    }

    let mut blocks = Vec::new();
    if !current.is_empty() {
        let mut s = txt.epic_current_hdr.to_string();
        for (title, ed, url) in current {
            let end_s = format_shanghai_short(ed);
            s.push('\n');
            s.push_str(&i18n::render(
                txt.epic_until_item,
                &[("title", &title), ("end", &end_s), ("url", &url)],
            ));
        }
        blocks.push(s);
    }
    if !upcoming.is_empty() {
        let mut s = txt.epic_upcoming_hdr.to_string();
        for (title, st, ed) in upcoming {
            let _ = write!(
                s,
                "\n• {title} ({} ~ {})",
                format_shanghai_short(st),
                format_shanghai_short(ed)
            );
        }
        blocks.push(s);
    }
    if blocks.is_empty() {
        txt.epic_empty.to_string()
    } else {
        blocks.join("\n\n")
    }
}

pub(crate) async fn run_free(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&STORE_TEXT);
    let url = format!(
        "{EPIC_FREE_BASE_URL}?locale={}&country={}&allowCountries={}",
        txt.epic_locale, txt.epic_country, txt.epic_country
    );
    let headers = [("Accept", "application/json"), ("User-Agent", BROWSER_UA)];
    if ctx.has_tag("raw") {
        let payload: serde_json::Value = ctx.get_json_with(&url, &headers).await?;
        return ctx.reply_json(payload);
    }
    let payload: EpicPayload = ctx.get_json_with(&url, &headers).await?;
    ctx.reply(format_epic_free_games(ctx.locale, payload, ctx.now_unix))
}

#[derive(Serialize)]
struct BgmReq<'a> {
    keyword: &'a str,
}

json_struct! { struct BgmSearchResp { data: Vec<BgmSubject> } }
json_struct! {
    struct BgmSubject {
        id: i64,
        #[serde(rename = "type")]
        kind: i64,
        name: String,
        name_cn: String,
        summary: String,
        date: String,
        eps: i64,
        rating: BgmRating,
    }
}
json_struct! { struct BgmRating { rank: i64, total: i64, score: f64 } }

fn bgm_type_label(txt: &StoreText, kind: i64) -> &'static str {
    match kind {
        1 => txt.bgm_t_book,
        2 => txt.bgm_t_anime,
        3 => txt.bgm_t_music,
        4 => txt.bgm_t_game,
        6 => txt.bgm_t_real,
        _ => txt.bgm_t_entry,
    }
}

pub(crate) async fn run_bgm(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&STORE_TEXT);
    let kw = ctx.arg_or_ref();
    if kw.is_empty() {
        return Err(ctx.usage(txt.bgm_syntax, txt.bgm_example));
    }
    let resp: BgmSearchResp = ctx
        .post_json(
            BANGUMI_SEARCH_URL,
            &[("Accept", "application/json"), ("User-Agent", APP_UA)],
            Some(&BgmReq { keyword: kw }),
        )
        .await?;
    let mut items = resp.data.into_iter();
    let Some(top) = items.next() else {
        return Err(ctx.not_found(txt.bgm_not_found, &[("kw", kw)]));
    };
    if ctx.has_tag("raw") {
        return ctx.reply_json(serde_json::json!({
            "id": top.id, "kind": top.kind, "name": top.name, "nameCn": top.name_cn,
            "date": top.date, "episodes": top.eps,
            "rating": { "rank": top.rating.rank, "total": top.rating.total, "score": top.rating.score },
            "summary": top.summary, "url": format!("https://bgm.tv/subject/{}", top.id),
        }));
    }
    let prefer_orig = txt.bgm_prefer_original == "1";
    let title = if (prefer_orig && !top.name.is_empty()) || top.name_cn.is_empty() {
        top.name.clone()
    } else if !top.name.is_empty() && top.name != top.name_cn {
        format!("{} ({})", top.name_cn, top.name)
    } else {
        top.name_cn.clone()
    };
    let mut lines = vec![format!("{} {title}", bgm_type_label(txt, top.kind))];
    let mut meta = Vec::new();
    if top.rating.score > 0.0 {
        meta.push(ctx.render_fmt(
            txt.bgm_votes,
            &[
                ("score", &format_args!("{:.1}", top.rating.score)),
                ("total", &top.rating.total),
            ],
        ));
    }
    if top.rating.rank > 0 {
        meta.push(format!("🏆 #{}", top.rating.rank));
    }
    if top.eps > 0 {
        meta.push(ctx.render_fmt(txt.bgm_eps, &[("eps", &top.eps)]));
    }
    if !top.date.is_empty() {
        meta.push(format!("📅 {}", top.date));
    }
    if !meta.is_empty() {
        lines.push(meta.join(" · "));
    }
    let sum = collapse_whitespace(&top.summary);
    if !sum.is_empty() {
        lines.push(truncate_chars(&sum, 140).to_string());
    }
    lines.push(format!("🔗 https://bgm.tv/subject/{}", top.id));
    let related: Vec<String> = items
        .take(3)
        .map(|it| {
            let name = if it.name_cn.is_empty() || (prefer_orig && !it.name.is_empty()) {
                it.name
            } else {
                it.name_cn
            };
            format!(
                "• {name} (⭐ {:.1}) https://bgm.tv/subject/{}",
                it.rating.score, it.id
            )
        })
        .collect();
    if !related.is_empty() {
        lines.push(format!("{}\n{}", txt.bgm_related, related.join("\n")));
    }
    ctx.reply(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epic_free_games_and_bgm_handle_nulls_expired_and_placeholder_slugs() {
        let now = 1_797_163_200;
        let payload: EpicPayload = serde_json::from_str(r#"{"data":{"Catalog":{"searchStore":{"elements":[
            {"title":"Expired Then Active","productSlug":"expired-then-active","promotions":{"promotionalOffers":[{"promotionalOffers":[
                {"startDate":"2026-12-01T16:00:00.000Z","endDate":"2026-12-08T16:00:00.000Z","discountSetting":{"discountPercentage":0}},
                {"startDate":"2026-12-10T16:00:00.000Z","endDate":"2026-12-17T16:00:00.000Z","discountSetting":{"discountPercentage":0}}
            ]}],"upcomingPromotionalOffers":[]}},
            {"title":"Nullable Game","productSlug":null,"urlSlug":"nullable-epic","catalogNs":{"mappings":null},"promotions":{"promotionalOffers":[{"promotionalOffers":[
                {"startDate":"2026-12-10T16:00:00.000Z","endDate":"2026-12-17T16:00:00.000Z","discountSetting":{"discountPercentage":0}}
            ]}],"upcomingPromotionalOffers":null}},
            {"title":"Null Discount","urlSlug":"null-discount","promotions":{"promotionalOffers":[{"promotionalOffers":[
                {"startDate":"2026-12-10T16:00:00.000Z","endDate":"2026-12-17T16:00:00.000Z","discountSetting":{"discountPercentage":null}},
                {"startDate":"2026-12-10T16:00:00.000Z","endDate":"2026-12-17T16:00:00.000Z"}
            ]}]}}
        ]}}}}"#).unwrap();
        let out = format_epic_free_games(Locale::En, payload, now);
        assert!(out.contains("https://store.epicgames.com/p/expired-then-active"));
        assert!(out.contains("https://store.epicgames.com/p/nullable-epic"));
        assert!(!out.contains("Null Discount"));

        let fallback: EpicPayload = serde_json::from_str(r#"{"data":{"Catalog":{"searchStore":{"elements":[
            {"title":"Mystery","productSlug":"[]","urlSlug":"mystery-2026","promotions":{"promotionalOffers":[{"promotionalOffers":[
                {"startDate":"2026-12-10T16:00:00.000Z","endDate":"2026-12-17T16:00:00.000Z","discountSetting":{"discountPercentage":0}}
            ]}]}},
            {"title":"Placeholder","productSlug":"[]","urlSlug":"[]","promotions":{"promotionalOffers":[{"promotionalOffers":[
                {"startDate":"2026-12-10T16:00:00.000Z","endDate":"2026-12-17T16:00:00.000Z","discountSetting":{"discountPercentage":0}}
            ]}]}}
        ]}}}}"#).unwrap();
        let fb = format_epic_free_games(Locale::En, fallback, now);
        assert!(fb.contains("https://store.epicgames.com/p/mystery-2026"));
        assert!(fb.contains("https://store.epicgames.com/free-games"));

        let bgm: BgmSearchResp = serde_json::from_str(r#"{"data":[{"id":42,"type":2,"name":"Test Anime","name_cn":null,"summary":null,"date":null,"eps":null,"rating":null}]}"#).unwrap();
        assert_eq!(
            (
                bgm.data.len(),
                bgm.data[0].name.as_str(),
                bgm.data[0].rating.score
            ),
            (1, "Test Anime", 0.0)
        );
    }
}
