//! Upstream HTTP clients and `json_struct!` DTOs for Bilibili Esports and LPL APIs.

use futures_util::stream::{self, StreamExt};
use rb_core::{DomainError, Result, json_struct};

use crate::SkillContext;
use crate::net::percent_encode_component;

const ESPORTS_MATCHES_URL: &str = "https://api.bilibili.com/x/esports/matchs/list";
const LOL_BRIEF_URL: &str = "https://lpl.qq.com/web201612/data/LOL_MATCH2_GAME_LIST_BRIEF.js";
const MAX_ESPORTS_BYTES: usize = 4 << 20;

fn game_gid(game: &str) -> &'static str {
    match game {
        "cs" => "7",
        "val" => "48",
        _ => "2",
    }
}

json_struct! { pub(super) struct BiliEsportsResp { pub(super) code: i64, pub(super) message: String, pub(super) data: BiliEsportsData } }
json_struct! { pub(super) struct BiliEsportsData { pub(super) list: Vec<BiliMatch> } }
json_struct! {
    pub(super) struct BiliMatch {
        pub(super) game_stage: String,
        pub(super) stime: i64,
        pub(super) etime: i64,
        pub(super) home_score: i64,
        pub(super) away_score: i64,
        pub(super) season: BiliSeason,
        pub(super) home: BiliSide,
        pub(super) away: BiliSide,
        pub(super) home_team: BiliTeam,
        pub(super) away_team: BiliTeam,
    }
}
json_struct! { pub(super) struct BiliSeason { pub(super) title: String } }
json_struct! { pub(super) struct BiliTeam { pub(super) title: String } }
json_struct! { pub(super) struct BiliSide { pub(super) name: String, pub(super) player_grade_detail: Vec<BiliGrade> } }
json_struct! {
    pub(super) struct BiliGrade {
        pub(super) nickname: String,
        pub(super) grade_users: i64,
        pub(super) avg_grade: String,
        pub(super) position: String,
    }
}

json_struct! { struct LolBriefResp { msg: LolBriefMsg } }
json_struct! { #[serde(rename_all = "camelCase")] struct LolBriefMsg { s_game_list: std::collections::BTreeMap<String, Vec<LolGame>> } }
json_struct! {
    #[derive(Clone)]
    pub(super) struct LolGame {
        #[serde(rename = "GameId")]
        pub(super) game_id: String,
        #[serde(rename = "GameName")]
        pub(super) game_name: String,
        #[serde(rename = "sDate")]
        pub(super) s_date: String,
        #[serde(rename = "eDate")]
        pub(super) e_date: String,
    }
}
json_struct! { struct LolMatchListResp { msg: Vec<LolMatch> } }
json_struct! {
    #[derive(Clone)]
    pub(super) struct LolMatch {
        #[serde(rename = "bMatchId")]
        pub(super) b_match_id: String,
        #[serde(rename = "bMatchName")]
        pub(super) b_match_name: String,
        #[serde(rename = "GameName")]
        pub(super) game_name: String,
        #[serde(rename = "GameModeName")]
        pub(super) game_mode_name: String,
        #[serde(rename = "GameTypeName")]
        pub(super) game_type_name: String,
        #[serde(rename = "GameProcName")]
        pub(super) game_proc_name: String,
        #[serde(rename = "ScoreA")]
        pub(super) score_a: String,
        #[serde(rename = "ScoreB")]
        pub(super) score_b: String,
        #[serde(rename = "MatchDate")]
        pub(super) match_date: String,
    }
}
json_struct! { struct LolNewsDetail { #[serde(rename = "sExt4")] s_ext4: Option<String> } }
json_struct! { pub(super) struct LolNewsTitle { #[serde(alias = "Title")] pub(super) title: String } }

pub(super) fn decode_lol_brief_games(raw: &str) -> Result<Vec<LolGame>> {
    let trimmed = raw
        .trim()
        .strip_prefix("var GameList=")
        .unwrap_or(raw.trim())
        .trim_end_matches(';');
    let parsed: LolBriefResp = serde_json::from_str(trimmed)
        .map_err(|e| DomainError::unavailable(format!("decode lol brief json: {e}")))?;
    Ok(parsed.msg.s_game_list.into_values().flatten().collect())
}

pub(super) async fn fetch_bili_matches(
    ctx: SkillContext<'_>,
    game: &str,
    start: &str,
    end: &str,
) -> Result<BiliEsportsResp> {
    let url = format!(
        "{ESPORTS_MATCHES_URL}?mid=0&gid={}&tid=0&pn=1&ps=10&contest_status=&stime={}&etime={}",
        game_gid(game),
        percent_encode_component(start),
        percent_encode_component(end)
    );
    ctx.get_json(&url).await
}

pub(super) async fn fetch_lol_brief(ctx: SkillContext<'_>) -> Result<String> {
    let bytes = ctx
        .get_bytes_limited(LOL_BRIEF_URL, &[], MAX_ESPORTS_BYTES)
        .await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(super) async fn fetch_lol_matches(
    ctx: SkillContext<'_>,
    active_games: &[LolGame],
) -> Result<Vec<LolMatch>> {
    let per_game: Vec<(usize, Result<Vec<LolMatch>>)> =
        stream::iter(active_games.iter().cloned().enumerate())
            .map(|(idx, g)| async move {
                let url = format!(
                    "https://lpl.qq.com/web201612/data/LOL_MATCH2_MATCH_HOMEPAGE_BMATCH_LIST_{}.js",
                    percent_encode_component(&g.game_id)
                );
                (
                    idx,
                    ctx.get_json::<LolMatchListResp>(&url).await.map(|r| r.msg),
                )
            })
            .buffer_unordered(4)
            .collect()
            .await;

    let mut ordered = vec![Vec::new(); active_games.len()];
    let (mut first_err, mut any_ok) = (None, false);
    for (idx, res) in per_game {
        match res {
            Ok(list) => {
                any_ok = true;
                ordered[idx] = list;
            }
            Err(e) if first_err.is_none() => first_err = Some(e),
            Err(_) => {}
        }
    }
    if !active_games.is_empty()
        && !any_ok
        && let Some(e) = first_err
    {
        return Err(e);
    }
    Ok(ordered.into_iter().flatten().collect())
}

pub(super) async fn fetch_lol_news_titles(
    ctx: SkillContext<'_>,
    match_id: &str,
) -> Result<Vec<String>> {
    let url = format!(
        "https://lpl.qq.com/web201612/data/LOL_MATCH_DETAIL_{}.js",
        percent_encode_component(match_id)
    );
    let bytes = ctx.get_bytes_limited(&url, &[], MAX_ESPORTS_BYTES).await?;
    let raw_news = String::from_utf8_lossy(&bytes);
    let trimmed = raw_news
        .trim()
        .strip_prefix("var dataObj=")
        .unwrap_or(raw_news.trim())
        .trim_end_matches(';');
    let detail: LolNewsDetail = serde_json::from_str(trimmed)
        .map_err(|e| DomainError::unavailable(format!("decode lol news wrapper: {e}")))?;
    let Some(ext) = detail
        .s_ext4
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(Vec::new());
    };
    let items: Option<Vec<LolNewsTitle>> = serde_json::from_str(ext)
        .map_err(|e| DomainError::unavailable(format!("decode lol news titles: {e}")))?;
    Ok(items
        .unwrap_or_default()
        .into_iter()
        .map(|it| it.title.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect())
}

pub(super) async fn fetch_lol_detail(
    ctx: SkillContext<'_>,
    match_id: &str,
    auth: &str,
) -> Result<String> {
    let url = format!(
        "https://open.tjstats.com/match-auth-app/open/v1/compound/matchDetail?matchId={}",
        percent_encode_component(match_id)
    );
    let bytes = ctx
        .get_bytes_limited(&url, &[("authorization", auth)], MAX_ESPORTS_BYTES)
        .await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
