//! Game & ACG storefront lookups (`steam`, `free`/`喜加一`, `bgm`).

mod epic_bgm;
mod steam;

use rb_core::locale_text;

pub(crate) use self::epic_bgm::{run_bgm, run_free};
pub(crate) use self::steam::run_steam;

locale_text!(pub(super) STORE_TEXT (StoreText) => {
    steam_syntax: {
        zh: "/x steam <游戏名|AppID|商店链接>",
        en: "/x steam <game|AppID|store URL>",
    },
    steam_example: { zh: "/x steam 艾尔登法环", en: "/x steam Elden Ring" },
    steam_lang: { zh: "schinese", en: "english" },
    steam_cc: { zh: "CN", en: "US" },
    steam_not_found: { zh: "未找到 Steam 游戏：{term}", en: "Steam game not found: {term}" },
    steam_appid_not_found: {
        zh: "未找到 Steam 应用（AppID：{id}）",
        en: "Steam app not found (AppID: {id})",
    },
    steam_free: { zh: "💰 免费游玩", en: "💰 Free to Play" },
    steam_discount: {
        zh: "💰 {final_p} (-{pct}%, 原价 {init_p})",
        en: "💰 {final_p} (-{pct}%, was {init_p})",
    },
    steam_reviews: {
        zh: "👍 {desc} ({pct}% · {count} 评)",
        en: "👍 {desc} ({pct}% · {count} reviews)",
    },
    steam_online: { zh: "👥 在线 {count}", en: "👥 {count} online" },
    epic_locale: { zh: "zh-CN", en: "en-US" },
    epic_country: { zh: "CN", en: "US" },
    epic_current_hdr: { zh: "🎁 本周 Epic 喜加一：", en: "🎁 Free Now on Epic:" },
    epic_until_item: { zh: "• {title} (截至 {end})\n  {url}", en: "• {title} (until {end})\n  {url}" },
    epic_upcoming_hdr: { zh: "🔜 下期即将免费：", en: "🔜 Coming Soon:" },
    epic_empty: { zh: "📭 暂无 Epic 免费游戏信息", en: "📭 No Epic free games available right now" },
    bgm_syntax: { zh: "/x bgm <作品关键词>", en: "/x bgm <title keyword>" },
    bgm_example: { zh: "/x bgm 葬送的芙莉莲", en: "/x bgm Frieren" },
    bgm_not_found: { zh: "未找到 Bangumi 词条：{kw}", en: "Bangumi entry not found: {kw}" },
    bgm_votes: { zh: "⭐ {score} ({total}评)", en: "⭐ {score} ({total} votes)" },
    bgm_eps: { zh: "📀 {eps}话", en: "📀 {eps} eps" },
    bgm_related: { zh: "相关条目：", en: "Related:" },
    bgm_prefer_original: { zh: "0", en: "1" },
    bgm_t_book: { zh: "📚 书籍", en: "📚 Book" },
    bgm_t_anime: { zh: "🎬 动画", en: "🎬 Anime" },
    bgm_t_music: { zh: "🎵 音乐", en: "🎵 Music" },
    bgm_t_game: { zh: "🎮 游戏", en: "🎮 Game" },
    bgm_t_real: { zh: "📺 三次元", en: "📺 Real" },
    bgm_t_entry: { zh: "🔖 条目", en: "🔖 Entry" },
});
