//! Game & ACG storefront lookups (`steam`, `free`/`喜加一`, `bgm`).

use std::fmt::Write as _;

use rb_core::Result;
use rb_core::i18n::{self, Locale, LocaleTable};
use rb_core::media::truncate_chars;
use rb_core::time::{format_shanghai_short, parse_flexible_utc_secs};
use rb_core::ui::compact_count;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::skills::net::{APP_UA, BROWSER_UA, percent_encode_component};
use crate::skills::{SkillContext, SkillOutcome};

const STEAM_SEARCH_URL: &str = "https://store.steampowered.com/api/storesearch/";
const STEAM_DETAILS_URL: &str = "https://store.steampowered.com/api/appdetails";
const STEAM_REVIEWS_URL: &str = "https://store.steampowered.com/appreviews";
const STEAM_PLAYERS_URL: &str =
    "https://api.steampowered.com/ISteamUserStats/GetNumberOfCurrentPlayers/v1/";
const EPIC_FREE_BASE_URL: &str =
    "https://store-site-backend-static.ak.epicgames.com/freeGamesPromotions";
const BANGUMI_SEARCH_URL: &str = "https://api.bgm.tv/v0/search/subjects?limit=4";

struct StoreText {
    steam_syntax: &'static str,
    steam_example: &'static str,
    steam_lang: &'static str,
    steam_cc: &'static str,
    steam_not_found: &'static str,
    steam_appid_not_found: &'static str,
    steam_free: &'static str,
    steam_discount: &'static str,
    steam_reviews: &'static str,
    steam_online: &'static str,
    epic_locale: &'static str,
    epic_country: &'static str,
    epic_current_hdr: &'static str,
    epic_until_item: &'static str,
    epic_upcoming_hdr: &'static str,
    epic_empty: &'static str,
    bgm_syntax: &'static str,
    bgm_example: &'static str,
    bgm_not_found: &'static str,
    bgm_votes: &'static str,
    bgm_eps: &'static str,
    bgm_related: &'static str,
    bgm_prefer_original: bool,
    bgm_types: [&'static str; 6],
}

static STORE_TEXT: LocaleTable<StoreText> = LocaleTable {
    zh: &StoreText {
        steam_syntax: "/x steam <游戏名|AppID|商店链接>",
        steam_example: "/x steam 艾尔登法环",
        steam_lang: "schinese",
        steam_cc: "CN",
        steam_not_found: "未找到 Steam 游戏：{term}",
        steam_appid_not_found: "未找到 Steam 应用（AppID：{id}）",
        steam_free: "💰 免费游玩",
        steam_discount: "💰 {final_p} (-{pct}%, 原价 {init_p})",
        steam_reviews: "👍 {desc} ({pct}% · {count} 评)",
        steam_online: "👥 在线 {count}",
        epic_locale: "zh-CN",
        epic_country: "CN",
        epic_current_hdr: "🎁 本周 Epic 喜加一：",
        epic_until_item: "• {title} (截至 {end})\n  {url}",
        epic_upcoming_hdr: "🔜 下期即将免费：",
        epic_empty: "📭 暂无 Epic 免费游戏信息",
        bgm_syntax: "/x bgm <作品关键词>",
        bgm_example: "/x bgm 葬送的芙莉莲",
        bgm_not_found: "未找到 Bangumi 词条：{kw}",
        bgm_votes: "⭐ {score} ({total}评)",
        bgm_eps: "📀 {eps}话",
        bgm_related: "相关条目：",
        bgm_prefer_original: false,
        bgm_types: [
            "📚 书籍",
            "🎬 动画",
            "🎵 音乐",
            "🎮 游戏",
            "📺 三次元",
            "🔖 条目",
        ],
    },
    en: &StoreText {
        steam_syntax: "/x steam <game|AppID|store URL>",
        steam_example: "/x steam Elden Ring",
        steam_lang: "english",
        steam_cc: "US",
        steam_not_found: "Steam game not found: {term}",
        steam_appid_not_found: "Steam app not found (AppID: {id})",
        steam_free: "💰 Free to Play",
        steam_discount: "💰 {final_p} (-{pct}%, was {init_p})",
        steam_reviews: "👍 {desc} ({pct}% · {count} reviews)",
        steam_online: "👥 {count} online",
        epic_locale: "en-US",
        epic_country: "US",
        epic_current_hdr: "🎁 Free Now on Epic:",
        epic_until_item: "• {title} (until {end})\n  {url}",
        epic_upcoming_hdr: "🔜 Coming Soon:",
        epic_empty: "📭 No Epic free games available right now",
        bgm_syntax: "/x bgm <title keyword>",
        bgm_example: "/x bgm Frieren",
        bgm_not_found: "Bangumi entry not found: {kw}",
        bgm_votes: "⭐ {score} ({total} votes)",
        bgm_eps: "📀 {eps} eps",
        bgm_related: "Related:",
        bgm_prefer_original: true,
        bgm_types: [
            "📚 Book",
            "🎬 Anime",
            "🎵 Music",
            "🎮 Game",
            "📺 Real",
            "🔖 Entry",
        ],
    },
};

fn parse_steam_query(arg: &str) -> Option<(Option<i64>, &str)> {
    let s = arg.trim();
    if s.is_empty() {
        return None;
    }
    if s.contains("store.steampowered.com/app/") {
        let normalized = if s.starts_with("http://") || s.starts_with("https://") {
            std::borrow::Cow::Borrowed(s)
        } else {
            let trimmed = s.trim_start_matches('/');
            std::borrow::Cow::Owned(format!("https://{trimmed}"))
        };
        if let Ok(u) = Url::parse(normalized.as_ref()) {
            let parts: Vec<&str> = u.path().trim_matches('/').split('/').collect();
            for w in parts.windows(2) {
                if w[0] == "app"
                    && let Ok(id) = w[1].parse::<i64>()
                    && id > 0
                {
                    return Some((Some(id), ""));
                }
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

#[derive(Deserialize, Default)]
#[serde(default)]
struct SteamSearchResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    items: Vec<SteamSearchItem>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SteamSearchItem {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    id: i64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SteamAppDetailEntry {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    success: bool,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    data: SteamAppData,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SteamAppData {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    is_free: bool,
    price_overview: Option<SteamPrice>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SteamPrice {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    initial_formatted: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    final_formatted: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    discount_percent: i64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SteamReviewsResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    success: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    query_summary: SteamReviewSummary,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SteamReviewSummary {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    review_score_desc: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    total_positive: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    total_reviews: i64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SteamPlayersResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    response: SteamPlayersInner,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SteamPlayersInner {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    player_count: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    result: i64,
}

pub(crate) async fn run_steam(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&STORE_TEXT);
    let raw = ctx.arg_or_ref();
    let Some((maybe_id, term)) = parse_steam_query(raw) else {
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
        ctx.get_json_with::<std::collections::HashMap<String, SteamAppDetailEntry>>(
            &detail_url,
            &hdrs
        ),
        ctx.get_json_with::<SteamReviewsResp>(&rev_url, &hdrs),
        ctx.get_json_with::<SteamPlayersResp>(&players_url, &hdrs),
    );
    let mut detail_map = det_res?;
    let entry = detail_map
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
            let pct_s = p.discount_percent.to_string();
            lines.push(i18n::render(
                txt.steam_discount,
                &[
                    ("final_p", &p.final_formatted),
                    ("pct", &pct_s),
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
            #[allow(clippy::cast_precision_loss)]
            let pct = (rev.query_summary.total_positive as f64)
                / (rev.query_summary.total_reviews as f64)
                * 100.0;
            let pct_s = format!("{pct:.1}");
            let count_s = compact_count(ctx.locale, rev.query_summary.total_reviews);
            stats.push(i18n::render(
                txt.steam_reviews,
                &[
                    ("desc", &rev.query_summary.review_score_desc),
                    ("pct", &pct_s),
                    ("count", &count_s),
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
        let cnt = compact_count(ctx.locale, pl.response.player_count);
        stats.push(i18n::render(txt.steam_online, &[("count", &cnt)]));
    }
    if !stats.is_empty() {
        lines.push(stats.join(" · "));
    }
    lines.push(format!("🔗 https://store.steampowered.com/app/{app_id}/"));
    ctx.reply(lines.join("\n"))
}

// ---------- Epic Free Games ----------

#[derive(Deserialize, Default)]
#[serde(default)]
pub(crate) struct EpicPayload {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    data: EpicData,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EpicData {
    #[serde(
        rename = "Catalog",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    catalog: EpicCatalog,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct EpicCatalog {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    search_store: EpicSearchStore,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EpicSearchStore {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    elements: Vec<EpicElement>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct EpicElement {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    product_slug: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    url_slug: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    catalog_ns: EpicCatalogNs,
    promotions: Option<EpicPromotions>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EpicCatalogNs {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    mappings: Vec<EpicMapping>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct EpicMapping {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    page_slug: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    page_type: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct EpicPromotions {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    promotional_offers: Vec<EpicOfferGroup>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    upcoming_promotional_offers: Vec<EpicOfferGroup>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct EpicOfferGroup {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    promotional_offers: Vec<EpicOffer>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct EpicOffer {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    start_date: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    end_date: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    discount_setting: EpicDiscount,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct EpicDiscount {
    discount_percentage: Option<i64>,
}

fn find_active_free_end(groups: &[EpicOfferGroup], now_unix: i64) -> Option<i64> {
    groups
        .iter()
        .flat_map(|g| g.promotional_offers.iter())
        .filter(|o| o.discount_setting.discount_percentage == Some(0))
        .filter_map(|o| {
            let st = parse_flexible_utc_secs(&o.start_date)?;
            let ed = parse_flexible_utc_secs(&o.end_date)?;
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
            let st = parse_flexible_utc_secs(&o.start_date)?;
            let ed = parse_flexible_utc_secs(&o.end_date)?;
            (st > now_unix && ed > st).then_some((st, ed))
        })
        .min_by_key(|(st, _)| *st)
}

fn valid_epic_slug(s: &str) -> Option<&str> {
    let trimmed = s.trim();
    (!trimmed.is_empty() && trimmed != "[]").then_some(trimmed)
}

pub(crate) fn format_epic_free_games(loc: Locale, payload: EpicPayload, now_unix: i64) -> String {
    let txt = STORE_TEXT.get(loc);
    let mut current = Vec::new();
    let mut upcoming = Vec::new();

    for el in payload.data.catalog.search_store.elements {
        let Some(promos) = el.promotions else {
            continue;
        };
        let mut slug = valid_epic_slug(&el.product_slug).map_or_default(str::to_string);
        for mp in el.catalog_ns.mappings {
            if let Some(page_slug) = valid_epic_slug(&mp.page_slug) {
                let is_home = mp.page_type == "productHome";
                slug = page_slug.to_string();
                if is_home {
                    break;
                }
            }
        }
        if slug.is_empty()
            && let Some(url_slug) = valid_epic_slug(&el.url_slug)
        {
            slug = url_slug.to_string();
        }
        let clean_slug = slug.trim_end_matches("/home");
        let game_url = match valid_epic_slug(clean_slug) {
            None => "https://store.epicgames.com/free-games".to_string(),
            Some(valid) => format!("https://store.epicgames.com/p/{valid}"),
        };

        if let Some(ed) = find_active_free_end(&promos.promotional_offers, now_unix) {
            current.push((el.title, ed, game_url));
            continue;
        }
        if let Some((st, ed)) = find_upcoming_free_window(&promos, now_unix) {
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
            let st_s = format_shanghai_short(st);
            let ed_s = format_shanghai_short(ed);
            let _ = write!(s, "\n• {title} ({st_s} ~ {ed_s})");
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
    let payload: EpicPayload = ctx
        .get_json_with(
            &url,
            &[("Accept", "application/json"), ("User-Agent", BROWSER_UA)],
        )
        .await?;
    ctx.reply(format_epic_free_games(ctx.locale, payload, ctx.now_unix))
}

// ---------- Bangumi ACG Subject ----------

#[derive(Serialize)]
struct BgmReq<'a> {
    keyword: &'a str,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BgmSearchResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    data: Vec<BgmSubject>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BgmSubject {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    id: i64,
    #[serde(
        rename = "type",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    kind: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name_cn: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    summary: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    date: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    eps: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    rating: BgmRating,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BgmRating {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    rank: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    total: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    score: f64,
}

fn bgm_type_label(txt: &StoreText, kind: i64) -> &'static str {
    match kind {
        1 => txt.bgm_types[0],
        2 => txt.bgm_types[1],
        3 => txt.bgm_types[2],
        4 => txt.bgm_types[3],
        6 => txt.bgm_types[4],
        _ => txt.bgm_types[5],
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
            "id": top.id,
            "kind": top.kind,
            "name": top.name,
            "nameCn": top.name_cn,
            "date": top.date,
            "episodes": top.eps,
            "rating": {
                "rank": top.rating.rank,
                "total": top.rating.total,
                "score": top.rating.score,
            },
            "summary": top.summary,
            "url": format!("https://bgm.tv/subject/{}", top.id),
        }));
    }

    let title = if (txt.bgm_prefer_original && !top.name.is_empty()) || top.name_cn.is_empty() {
        top.name.clone()
    } else if !top.name.is_empty() && top.name != top.name_cn {
        format!("{} ({})", top.name_cn, top.name)
    } else {
        top.name_cn.clone()
    };

    let mut lines = vec![format!("{} {title}", bgm_type_label(txt, top.kind))];
    let mut meta = Vec::new();
    if top.rating.score > 0.0 {
        let sc = format!("{:.1}", top.rating.score);
        let tot = top.rating.total.to_string();
        meta.push(i18n::render(
            txt.bgm_votes,
            &[("score", &sc), ("total", &tot)],
        ));
    }
    if top.rating.rank > 0 {
        meta.push(format!("🏆 #{}", top.rating.rank));
    }
    if top.eps > 0 {
        let eps_s = top.eps.to_string();
        meta.push(i18n::render(txt.bgm_eps, &[("eps", &eps_s)]));
    }
    if !top.date.is_empty() {
        meta.push(format!("📅 {}", top.date));
    }
    if !meta.is_empty() {
        lines.push(meta.join(" · "));
    }
    let sum = rb_core::media::collapse_whitespace(&top.summary);
    if !sum.is_empty() {
        lines.push(truncate_chars(&sum, 140).to_string());
    }
    lines.push(format!("🔗 https://bgm.tv/subject/{}", top.id));

    let related: Vec<String> = items
        .take(3)
        .map(|it| {
            let name = if it.name_cn.is_empty() || (txt.bgm_prefer_original && !it.name.is_empty())
            {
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
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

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

    #[test]
    fn epic_free_games_scans_past_expired_windows_for_active_offer() {
        let json = r#"{
            "data": {
                "Catalog": {
                    "searchStore": {
                        "elements": [
                            {
                                "title": "Expired Then Active Game",
                                "productSlug": "expired-then-active",
                                "promotions": {
                                    "promotionalOffers": [
                                        {
                                            "promotionalOffers": [
                                                {
                                                    "startDate": "2026-12-01T16:00:00.000Z",
                                                    "endDate": "2026-12-08T16:00:00.000Z",
                                                    "discountSetting": {"discountPercentage": 0}
                                                },
                                                {
                                                    "startDate": "2026-12-10T16:00:00.000Z",
                                                    "endDate": "2026-12-17T16:00:00.000Z",
                                                    "discountSetting": {"discountPercentage": 0}
                                                }
                                            ]
                                        }
                                    ],
                                    "upcomingPromotionalOffers": []
                                }
                            }
                        ]
                    }
                }
            }
        }"#;
        let payload: EpicPayload = serde_json::from_str(json).unwrap();
        // 2026-12-13T12:00:00Z = 1797163200
        let now = 1_797_163_200;
        let out = format_epic_free_games(Locale::En, payload, now);
        assert!(out.contains("Free Now on Epic"));
        assert!(out.contains("Expired Then Active Game"));
        assert!(out.contains("https://store.epicgames.com/p/expired-then-active"));

        let epic_nulls: EpicPayload = serde_json::from_str(
            r#"{
                "data": {
                    "Catalog": {
                        "searchStore": {
                            "elements": [
                                {
                                    "title": "Nullable Epic Game",
                                    "productSlug": null,
                                    "urlSlug": "nullable-epic",
                                    "catalogNs": {"mappings": null},
                                    "promotions": {
                                        "promotionalOffers": [{
                                            "promotionalOffers": [{
                                                "startDate": "2026-12-10T16:00:00.000Z",
                                                "endDate": "2026-12-17T16:00:00.000Z",
                                                "discountSetting": {"discountPercentage": 0}
                                            }]
                                        }],
                                        "upcomingPromotionalOffers": null
                                    }
                                }
                            ]
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let epic_null_out = format_epic_free_games(Locale::En, epic_nulls, now);
        assert!(epic_null_out.contains("Nullable Epic Game"));
        assert!(epic_null_out.contains("https://store.epicgames.com/p/nullable-epic"));

        let epic_nonfree: EpicPayload = serde_json::from_str(
            r#"{
                "data": {
                    "Catalog": {
                        "searchStore": {
                            "elements": [
                                {
                                    "title": "Null Discount Game",
                                    "urlSlug": "null-discount",
                                    "promotions": {
                                        "promotionalOffers": [{
                                            "promotionalOffers": [{
                                                "startDate": "2026-12-10T16:00:00.000Z",
                                                "endDate": "2026-12-17T16:00:00.000Z",
                                                "discountSetting": {"discountPercentage": null}
                                            }]
                                        }]
                                    }
                                },
                                {
                                    "title": "Missing Discount Game",
                                    "urlSlug": "missing-discount",
                                    "promotions": {
                                        "promotionalOffers": [{
                                            "promotionalOffers": [{
                                                "startDate": "2026-12-10T16:00:00.000Z",
                                                "endDate": "2026-12-17T16:00:00.000Z"
                                            }]
                                        }]
                                    }
                                }
                            ]
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let nonfree_out = format_epic_free_games(Locale::En, epic_nonfree, now);
        assert!(!nonfree_out.contains("Null Discount Game"));
        assert!(!nonfree_out.contains("Missing Discount Game"));

        let bgm: BgmSearchResp = serde_json::from_str(
            r#"{
                "data": [{
                    "id": 42,
                    "type": 2,
                    "name": "Test Anime",
                    "name_cn": null,
                    "summary": null,
                    "date": null,
                    "eps": null,
                    "rating": null
                }]
            }"#,
        )
        .unwrap();
        assert_eq!(bgm.data.len(), 1);
        assert_eq!(bgm.data[0].name, "Test Anime");
        assert_eq!(bgm.data[0].rating.score, 0.0);

        let now = 1_797_163_200;
        let epic_bracket_prod: EpicPayload = serde_json::from_str(
            r#"{
                "data": {
                    "Catalog": {
                        "searchStore": {
                            "elements": [{
                                "title": "Mystery Holiday Game",
                                "productSlug": "[]",
                                "urlSlug": "holidaysale-mysterygame2-2026",
                                "promotions": {
                                    "promotionalOffers": [{
                                        "promotionalOffers": [{
                                            "startDate": "2026-12-10T16:00:00.000Z",
                                            "endDate": "2026-12-17T16:00:00.000Z",
                                            "discountSetting": {"discountPercentage": 0}
                                        }]
                                    }],
                                    "upcomingPromotionalOffers": []
                                }
                            }]
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let out_prod = format_epic_free_games(Locale::En, epic_bracket_prod, now);
        assert!(out_prod.contains("https://store.epicgames.com/p/holidaysale-mysterygame2-2026"));

        let epic_both_brackets: EpicPayload = serde_json::from_str(
            r#"{
                "data": {
                    "Catalog": {
                        "searchStore": {
                            "elements": [{
                                "title": "Placeholder Slug Game",
                                "productSlug": "[]",
                                "urlSlug": "[]",
                                "promotions": {
                                    "promotionalOffers": [{
                                        "promotionalOffers": [{
                                            "startDate": "2026-12-10T16:00:00.000Z",
                                            "endDate": "2026-12-17T16:00:00.000Z",
                                            "discountSetting": {"discountPercentage": 0}
                                        }]
                                    }],
                                    "upcomingPromotionalOffers": []
                                }
                            }]
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let out_both = format_epic_free_games(Locale::En, epic_both_brackets, now);
        assert!(out_both.contains("https://store.epicgames.com/free-games"));
    }
}
