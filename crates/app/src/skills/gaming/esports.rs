//! Esports schedules & LPL post-match analysis (`match`, `lol`, `lolm`, `csm`, `valm`).

use futures_util::stream::{self, StreamExt};
use rb_core::dsl::TagSet;
use rb_core::i18n::{self, LocaleTable};
use rb_core::media::split_first_word;
use rb_core::time::{
    SHANGHAI_OFFSET_SECS, days_from_civil, format_shanghai_date, format_shanghai_datetime,
    parse_date_ymd, parse_datetime_with_default_offset,
};
use rb_core::{DomainError, ErrorKind, Part, Result};
use rb_store::EntryKind;
use serde::Deserialize;

use crate::skills::net::percent_encode_component;
use crate::skills::{PromptPatch, SkillContext, SkillOutcome};

const ESPORTS_MATCHES_URL: &str = "https://api.bilibili.com/x/esports/matchs/list";
const LOL_BRIEF_URL: &str = "https://lpl.qq.com/web201612/data/LOL_MATCH2_GAME_LIST_BRIEF.js";
const MAX_ESPORTS_BYTES: usize = 4 << 20;

struct EsportsText {
    invalid_start_date: &'static str,
    invalid_end_date: &'static str,
    bili_api_err: &'static str,
    empty_matches: &'static str,
    lol_no_active_games: &'static str,
    lol_no_matches_day: &'static str,
    lol_no_news: &'static str,
    lol_match_not_found: &'static str,
    lol_missing_token: &'static str,
    lol_analyst_prompt: &'static str,
}

static ESPORTS_TEXT: LocaleTable<EsportsText> = LocaleTable {
    zh: &EsportsText {
        invalid_start_date: "开始日期格式有误，请用 YYYY-MM-DD（如 2026-12-10）",
        invalid_end_date: "结束日期格式有误，请用 YYYY-MM-DD（如 2026-12-10）",
        bili_api_err: "B站赛程接口返回错误 (code {code})",
        empty_matches: "📭 当日暂无该赛事赛程",
        lol_no_active_games: "📭 当前暂无进行中的 LOL 赛事",
        lol_no_matches_day: "📭 当日暂无 LOL 赛程",
        lol_no_news: "📭 该场次暂无关联赛事战报",
        lol_match_not_found: "未找到匹配的 LOL 赛程：{q}",
        lol_missing_token: "未配置 LOL 数据接口授权（LOL_API_TOKEN 或 $lol）",
        lol_analyst_prompt: "你是专业的英雄联盟赛事数据分析师。请结合下方对战明细数据，从阵容节奏、对线优劣、关键团战节点与选手表现做简洁专业的中文复盘，使用清晰分点列表，不要输出 Markdown 表格。",
    },
    en: &EsportsText {
        invalid_start_date: "Invalid start date format; use YYYY-MM-DD (e.g. 2026-12-10)",
        invalid_end_date: "Invalid end date format; use YYYY-MM-DD (e.g. 2026-12-10)",
        bili_api_err: "Bilibili esports API error (code {code})",
        empty_matches: "📭 No matches scheduled for that date",
        lol_no_active_games: "📭 No active LOL tournaments right now",
        lol_no_matches_day: "📭 No LOL matches scheduled for that date",
        lol_no_news: "📭 No news articles found for that match",
        lol_match_not_found: "No matching LOL match found: {q}",
        lol_missing_token: "LOL match API token is not configured (LOL_API_TOKEN or $lol)",
        lol_analyst_prompt: "You are a professional League of Legends esports analyst. Provide a concise English post-match breakdown of draft tempo, laning phase, decisive teamfights, and player performance using clean bullet points without Markdown tables.",
    },
};

fn game_gid(game: &str) -> &'static str {
    match game {
        "cs" => "7",
        "val" => "48",
        _ => "2",
    }
}

fn shanghai_day_bounds(ymd: &str) -> Option<(i64, i64)> {
    let (y, m, d) = parse_date_ymd(ymd)?;
    let start_sh = days_from_civil(y, m, d) * 86_400;
    let start_utc = start_sh - SHANGHAI_OFFSET_SECS;
    Some((start_utc, start_utc + 86_400 - 1))
}

fn current_shanghai_ymd(now_unix: i64) -> String {
    format_shanghai_date(now_unix)
}

fn is_non_esports_match_prose(first_lower: &str, tail: &str) -> bool {
    let mut tokens = Vec::with_capacity(6);
    tokens.push(first_lower);
    tokens.extend(tail.split_whitespace());

    let is_date_or_like = |tok: &str| parse_date_ymd(tok).is_some() || looks_like_date_token(tok);
    let filter_len = if tokens.len() >= 2
        && ((is_date_or_like(tokens[tokens.len() - 2])
            && is_date_or_like(tokens[tokens.len() - 1]))
            || parse_date_ymd(tokens[tokens.len() - 2]).is_some())
    {
        tokens.len() - 2
    } else if !tokens.is_empty() && is_date_or_like(tokens[tokens.len() - 1]) {
        tokens.len() - 1
    } else {
        tokens.len()
    };
    let filter_tokens = &tokens[..filter_len];

    if first_lower == "all" {
        return filter_tokens.len() != 1;
    }
    if matches!(
        first_lower,
        "a" | "an"
            | "the"
            | "this"
            | "that"
            | "these"
            | "those"
            | "any"
            | "each"
            | "every"
            | "it"
            | "my"
            | "our"
            | "your"
            | "to"
            | "for"
            | "with"
            | "in"
            | "on"
            | "at"
            | "from"
            | "regex"
            | "pattern"
    ) {
        return true;
    }

    let mut vs_pos = None;
    for (idx, tok) in filter_tokens.iter().enumerate() {
        if tok.eq_ignore_ascii_case("vs") {
            if vs_pos.is_some() {
                return true;
            }
            vs_pos = Some(idx);
        }
    }
    match vs_pos {
        None => filter_tokens.len() > 2,
        Some(idx) => {
            let left = idx;
            let right = filter_tokens.len() - idx - 1;
            !(1..=2).contains(&left) || !(1..=2).contains(&right)
        }
    }
}

pub(crate) async fn run_match(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let (first, tail) = split_first_word(ctx.arg());
    let first_lower = first.to_ascii_lowercase();
    let explicit_game = matches!(first_lower.as_str(), "lol" | "cs" | "val");
    let has_esports_tag = ctx.has_tag("grade")
        || ctx.has_tag("gaming")
        || ctx.has_tag("last")
        || ctx.has_tag("news")
        || ctx.has_tag("detail");
    if !explicit_game
        && !has_esports_tag
        && !first.is_empty()
        && parse_date_ymd(first).is_none()
        && is_non_esports_match_prose(&first_lower, tail)
    {
        return Ok(SkillOutcome::Pass);
    }

    let (game, game_rest) = match first_lower.as_str() {
        "lol" => ("lol", tail),
        "cs" => ("cs", tail),
        "val" => ("val", tail),
        _ => ("lol", ctx.arg()),
    };

    let use_lol_detail = game == "lol"
        && !ctx.has_tag("grade")
        && (ctx.has_tag("gaming")
            || ctx.has_tag("last")
            || ctx.has_tag("news")
            || ctx.has_tag("detail")
            || {
                let (arg1, _) = split_first_word(game_rest);
                !arg1.is_empty() && parse_date_ymd(arg1).is_none()
            });

    if use_lol_detail {
        run_lol_inner(ctx, game_rest).await
    } else {
        run_bili_esports(ctx, game, game_rest).await
    }
}

pub(crate) async fn run_lolm(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    run_bili_esports(ctx, "lol", ctx.arg()).await
}

pub(crate) async fn run_csm(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    run_bili_esports(ctx, "cs", ctx.arg()).await
}

pub(crate) async fn run_valm(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    run_bili_esports(ctx, "val", ctx.arg()).await
}

pub(crate) async fn run_lol(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let (first, tail) = split_first_word(ctx.arg());
    let first_lower = first.to_ascii_lowercase();
    let has_esports_tag = ctx.has_tag("grade")
        || ctx.has_tag("gaming")
        || ctx.has_tag("last")
        || ctx.has_tag("news")
        || ctx.has_tag("detail");
    if !has_esports_tag
        && !first.is_empty()
        && parse_date_ymd(first).is_none()
        && is_non_esports_match_prose(&first_lower, tail)
    {
        return Ok(SkillOutcome::Pass);
    }
    run_lol_inner(ctx, ctx.arg()).await
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BiliEsportsResp {
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    code: i64,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    message: String,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    data: BiliEsportsData,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BiliEsportsData {
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    list: Vec<BiliMatch>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BiliMatch {
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    game_stage: String,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    stime: i64,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    etime: i64,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    home_score: i64,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    away_score: i64,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    season: BiliSeason,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    home: BiliSide,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    away: BiliSide,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    home_team: BiliTeam,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    away_team: BiliTeam,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BiliSeason {
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BiliTeam {
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    title: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BiliSide {
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    player_grade_detail: Vec<BiliGrade>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct BiliGrade {
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    nickname: String,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    grade_users: i64,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    avg_grade: String,
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    position: String,
}

async fn run_bili_esports(ctx: SkillContext<'_>, game: &str, rest: &str) -> Result<SkillOutcome> {
    let txt = ctx.text(&ESPORTS_TEXT);
    let mut fields = rest.split_whitespace();
    let start = match fields.next() {
        Some(s) => {
            if parse_date_ymd(s).is_none() {
                return Err(DomainError::bad_input(txt.invalid_start_date));
            }
            s.to_string()
        }
        None => current_shanghai_ymd(ctx.now_unix),
    };
    let end = match fields.next() {
        Some(e) => {
            if parse_date_ymd(e).is_none() {
                return Err(DomainError::bad_input(txt.invalid_end_date));
            }
            e.to_string()
        }
        None => start.clone(),
    };

    let url = format!(
        "{ESPORTS_MATCHES_URL}?mid=0&gid={}&tid=0&pn=1&ps=10&contest_status=&stime={}&etime={}",
        game_gid(game),
        percent_encode_component(&start),
        percent_encode_component(&end)
    );
    let payload: BiliEsportsResp = ctx.get_json(&url).await?;
    if payload.code != 0 {
        let msg = if payload.message.trim().is_empty() {
            let code_s = payload.code.to_string();
            i18n::render(txt.bili_api_err, &[("code", &code_s)])
        } else {
            payload.message.trim().to_string()
        };
        return Err(DomainError::unavailable(msg));
    }

    if payload.data.list.is_empty() {
        return ctx.reply(txt.empty_matches);
    }
    let with_grade = ctx.has_tag("grade");
    let out: Vec<String> = payload
        .data
        .list
        .into_iter()
        .map(|m| {
            let st = format_shanghai_datetime(m.stime);
            let et = format_shanghai_datetime(m.etime);
            let home_name = if m.home.name.trim().is_empty() {
                m.home_team.title.as_str()
            } else {
                m.home.name.as_str()
            };
            let away_name = if m.away.name.trim().is_empty() {
                m.away_team.title.as_str()
            } else {
                m.away.name.as_str()
            };
            let mut lines = vec![
                format!("{} {}", m.season.title, m.game_stage),
                format!("{st} ~ {et}"),
                format!(
                    "{home_name} {} - {} {away_name}",
                    m.home_score, m.away_score
                ),
            ];
            if with_grade {
                for g in m.home.player_grade_detail {
                    lines.push(format!(
                        "{home_name} {} {} {} ({})",
                        g.nickname, g.position, g.avg_grade, g.grade_users
                    ));
                }
                for g in m.away.player_grade_detail {
                    lines.push(format!(
                        "{away_name} {} {} {} ({})",
                        g.nickname, g.position, g.avg_grade, g.grade_users
                    ));
                }
            }
            lines.join("\n")
        })
        .collect();
    ctx.reply(out.join("\n"))
}

// ---------- LPL Official API + Stage-2 Match Analyst ----------

#[derive(Deserialize, Default)]
#[serde(default)]
struct LolBriefResp {
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    msg: LolBriefMsg,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct LolBriefMsg {
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    s_game_list: std::collections::BTreeMap<String, Vec<LolGame>>,
}

#[derive(Deserialize, Clone, Default)]
#[serde(default)]
pub(crate) struct LolGame {
    #[serde(
        rename = "GameId",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    game_id: String,
    #[serde(
        rename = "GameName",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    game_name: String,
    #[serde(
        rename = "sDate",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    s_date: String,
    #[serde(
        rename = "eDate",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    e_date: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LolMatchListResp {
    #[serde(default, deserialize_with = "rb_core::deserialize_null_default")]
    msg: Vec<LolMatch>,
}

#[derive(Deserialize, Clone, Default)]
#[serde(default)]
struct LolMatch {
    #[serde(
        rename = "bMatchId",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    b_match_id: String,
    #[serde(
        rename = "bMatchName",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    b_match_name: String,
    #[serde(
        rename = "GameName",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    game_name: String,
    #[serde(
        rename = "GameModeName",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    game_mode_name: String,
    #[serde(
        rename = "GameTypeName",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    game_type_name: String,
    #[serde(
        rename = "GameProcName",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    game_proc_name: String,
    #[serde(
        rename = "ScoreA",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    score_a: String,
    #[serde(
        rename = "ScoreB",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    score_b: String,
    #[serde(
        rename = "MatchDate",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    match_date: String,
}

fn format_lol_match(m: &LolMatch) -> String {
    format!(
        "{} {} {} {} ({})\n{} : {}\n{}",
        m.game_name,
        m.b_match_name,
        m.game_type_name,
        m.game_proc_name,
        m.game_mode_name,
        m.score_a,
        m.score_b,
        m.match_date
    )
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LolNewsDetail {
    #[serde(rename = "sExt4")]
    s_ext4: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LolNewsTitle {
    #[serde(
        alias = "Title",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    title: String,
}

pub(crate) fn decode_lol_brief_games(raw: &str) -> Result<Vec<LolGame>> {
    let trimmed = raw
        .trim()
        .strip_prefix("var GameList=")
        .unwrap_or(raw.trim())
        .trim_end_matches(';');
    let parsed: LolBriefResp = serde_json::from_str(trimmed)
        .map_err(|e| DomainError::unavailable(format!("decode lol brief json: {e}")))?;
    Ok(parsed.msg.s_game_list.into_values().flatten().collect())
}

fn looks_like_date_token(tok: &str) -> bool {
    tok.len() >= 8
        && tok
            .as_bytes()
            .get(..4)
            .is_some_and(|b| b.iter().all(u8::is_ascii_digit))
        && tok.contains('-')
}

fn parse_lol_query(
    rest: &str,
    now_unix: i64,
    txt: &EsportsText,
) -> Result<(String, bool, i64, i64, i64)> {
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    let len = tokens.len();
    let is_date_or_like =
        |tok: &str| shanghai_day_bounds(tok).is_some() || looks_like_date_token(tok);

    if len >= 2 && is_date_or_like(tokens[len - 2]) && is_date_or_like(tokens[len - 1]) {
        let Some((s0, _)) = shanghai_day_bounds(tokens[len - 2]) else {
            return Err(DomainError::bad_input(txt.invalid_start_date));
        };
        let Some((_, e1)) = shanghai_day_bounds(tokens[len - 1]) else {
            return Err(DomainError::bad_input(txt.invalid_end_date));
        };
        let filter = tokens[..len - 2].join(" ").to_ascii_lowercase();
        return Ok((filter, true, s0, e1, e1));
    }

    if len >= 2 && shanghai_day_bounds(tokens[len - 2]).is_some() {
        return Err(DomainError::bad_input(txt.invalid_end_date));
    }

    if len >= 1 && is_date_or_like(tokens[len - 1]) {
        let Some((s0, s1)) = shanghai_day_bounds(tokens[len - 1]) else {
            return Err(DomainError::bad_input(txt.invalid_start_date));
        };
        let filter = tokens[..len - 1].join(" ").to_ascii_lowercase();
        return Ok((filter, true, s0, s1, s1));
    }

    let today = current_shanghai_ymd(now_unix);
    let (s0, s1) = shanghai_day_bounds(&today).unwrap_or((now_unix, now_unix));
    let filter = tokens.join(" ").to_ascii_lowercase();
    Ok((filter, false, s0, now_unix, s1))
}

fn lol_match_matches_filter(match_name: &str, filter: &str) -> bool {
    let filter = filter.trim().to_ascii_lowercase();
    if filter.is_empty() {
        return true;
    }
    let lower = match_name.to_ascii_lowercase();
    if let Some((a, b)) = filter.split_once(" vs ") {
        let (a, b) = (a.trim(), b.trim());
        if !a.is_empty() && !b.is_empty() {
            return lower.contains(a) && lower.contains(b);
        }
    }
    lower.contains(&filter)
}

async fn run_lol_inner(ctx: SkillContext<'_>, rest: &str) -> Result<SkillOutcome> {
    let txt = ctx.text(&ESPORTS_TEXT);
    let (filter, has_start, start_day_start, end_unix, end_day_end) =
        parse_lol_query(rest, ctx.now_unix, txt)?;

    let raw_brief_bytes = ctx
        .get_bytes_limited(LOL_BRIEF_URL, &[], MAX_ESPORTS_BYTES)
        .await?;
    let all_games = decode_lol_brief_games(&String::from_utf8_lossy(&raw_brief_bytes))?;
    let active_games: Vec<LolGame> = all_games
        .into_iter()
        .filter(|g| {
            let Some((gs, _)) = shanghai_day_bounds(g.s_date.trim()) else {
                return false;
            };
            let Some((_, ge)) = shanghai_day_bounds(g.e_date.trim()) else {
                return false;
            };
            gs < end_day_end && ge > start_day_start
        })
        .collect();

    if ctx.has_tag("gaming") {
        if active_games.is_empty() {
            return ctx.reply(txt.lol_no_active_games);
        }
        let lines: Vec<String> = active_games
            .into_iter()
            .map(|g| format!("{} {} ~ {}", g.game_name, g.s_date, g.e_date))
            .collect();
        return ctx.reply(lines.join("\n"));
    }

    let per_game: Vec<(usize, Result<Vec<LolMatch>>)> =
        stream::iter(active_games.iter().cloned().enumerate())
            .map(|(idx, g)| async move {
                let url = format!(
                    "https://lpl.qq.com/web201612/data/LOL_MATCH2_MATCH_HOMEPAGE_BMATCH_LIST_{}.js",
                    percent_encode_component(&g.game_id)
                );
                let res = ctx.get_json::<LolMatchListResp>(&url).await.map(|r| r.msg);
                (idx, res)
            })
            .buffer_unordered(4)
            .collect()
            .await;

    let mut ordered = vec![Vec::new(); active_games.len()];
    let mut first_err = None;
    let mut any_ok = false;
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

    let all_matches: Vec<LolMatch> = ordered.into_iter().flatten().collect();
    if filter == "all" {
        let matched: Vec<String> = all_matches
            .iter()
            .filter(|m| {
                parse_datetime_with_default_offset(m.match_date.trim(), SHANGHAI_OFFSET_SECS)
                    .is_some_and(|ts| ts >= start_day_start && ts <= end_day_end)
            })
            .map(format_lol_match)
            .collect();
        if matched.is_empty() {
            return ctx.reply(txt.lol_no_matches_day);
        }
        return ctx.reply(matched.join("\n"));
    }

    let (_, selected) = all_matches
        .into_iter()
        .filter(|m| lol_match_matches_filter(&m.b_match_name, &filter))
        .filter_map(|m| {
            let ts = parse_datetime_with_default_offset(m.match_date.trim(), SHANGHAI_OFFSET_SECS)?;
            let in_window = if has_start {
                ts >= start_day_start && ts <= end_day_end
            } else {
                ts < end_unix
            };
            in_window.then_some((ts, m))
        })
        .max_by_key(|(ts, _)| *ts)
        .ok_or_else(|| ctx.not_found(txt.lol_match_not_found, &[("q", &filter)]))?;

    if ctx.has_tag("last") {
        return ctx.reply(format_lol_match(&selected));
    }

    if ctx.has_tag("news") {
        let news_url = format!(
            "https://lpl.qq.com/web201612/data/LOL_MATCH_DETAIL_{}.js",
            percent_encode_component(&selected.b_match_id)
        );
        let bytes = ctx
            .get_bytes_limited(&news_url, &[], MAX_ESPORTS_BYTES)
            .await?;
        let raw_news = String::from_utf8_lossy(&bytes);
        let trimmed = raw_news
            .trim()
            .strip_prefix("var dataObj=")
            .unwrap_or(raw_news.trim())
            .trim_end_matches(';');
        let detail_obj: LolNewsDetail = serde_json::from_str(trimmed)
            .map_err(|e| DomainError::unavailable(format!("decode lol news wrapper: {e}")))?;
        let titles: Vec<String> = if let Some(ext) = detail_obj
            .s_ext4
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let items: Option<Vec<LolNewsTitle>> = serde_json::from_str(ext)
                .map_err(|e| DomainError::unavailable(format!("decode lol news titles: {e}")))?;
            items
                .unwrap_or_default()
                .into_iter()
                .map(|it| it.title.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect()
        } else {
            Vec::new()
        };
        if titles.is_empty() {
            return ctx.reply(txt.lol_no_news);
        }
        return ctx.reply(titles.join("\n"));
    }

    let mut auth = ctx
        .rt
        .cfg
        .integrations
        .lol_api_token
        .as_str()
        .trim()
        .to_string();
    if auth.is_empty()
        && let Some(val) = ctx
            .db()
            .read(|db| db.entries().get(EntryKind::Cfg, "lol"))
            .await?
    {
        auth = val.trim().to_string();
    }
    if auth.is_empty() {
        return Err(DomainError::new(
            ErrorKind::Forbidden,
            txt.lol_missing_token,
        ));
    }

    let detail_url = format!(
        "https://open.tjstats.com/match-auth-app/open/v1/compound/matchDetail?matchId={}",
        percent_encode_component(&selected.b_match_id)
    );
    let detail_bytes = ctx
        .get_bytes_limited(&detail_url, &[("authorization", &auth)], MAX_ESPORTS_BYTES)
        .await?;
    let detail = String::from_utf8_lossy(&detail_bytes).into_owned();

    if ctx.has_tag("detail") {
        return ctx.reply(detail);
    }

    let custom_lol = ctx
        .db()
        .read(|db| {
            Ok(db
                .entries()
                .get(EntryKind::Prompt, "lol")?
                .is_some_and(|v| !v.trim().is_empty()))
        })
        .await?;

    let mut patch = PromptPatch {
        extra_parts: vec![Part::text(detail)],
        consumed_tags: vec![
            "gaming".to_string(),
            "last".to_string(),
            "news".to_string(),
            "detail".to_string(),
            "grade".to_string(),
        ],
        msg_override: Some(String::new()),
        ..Default::default()
    };
    if custom_lol {
        patch.extra_tags = TagSet::from_bare(["lol"]);
    } else {
        patch.system_notes.push(txt.lol_analyst_prompt.to_string());
        patch.consumed_tags.push("lol".to_string());
    }
    ctx.prompt(patch)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn decode_lol_brief_strips_js_assignment() {
        let js = r#"var GameList={"msg":{"sGameList":{"2026":[{"GameId":"210","GameName":"LPL","sDate":"2026-12-01","eDate":"2026-12-20"}]}}};"#;
        let games = decode_lol_brief_games(js).unwrap();
        assert_eq!(games.len(), 1);
        assert_eq!(games[0].game_id, "210");
        assert_eq!(games[0].game_name, "LPL");
    }

    #[test]
    fn decode_bili_esports_handles_null_fields_for_cs_and_val() {
        let cs_json = r#"{
            "code": 0,
            "message": null,
            "data": {
                "list": [
                    {
                        "game_stage": "淘汰赛",
                        "stime": 1797066000,
                        "etime": 1797109200,
                        "home_score": 2,
                        "away_score": 1,
                        "season": {"title": "PGL新加坡Major"},
                        "home": {"name": "G2", "player_grade_detail": null},
                        "away": {"name": "NAVI", "player_grade_detail": null},
                        "home_team": {"title": "G2"},
                        "away_team": {"title": "NAVI"}
                    },
                    {
                        "game_stage": "小组赛",
                        "stime": 1797076800,
                        "etime": 1797120000,
                        "home_score": 0,
                        "away_score": 0,
                        "season": {"title": "BLAST"},
                        "home": null,
                        "away": null,
                        "home_team": {"title": "FaZe"},
                        "away_team": {"title": "Vitality"}
                    }
                ]
            }
        }"#;
        let resp: BiliEsportsResp = serde_json::from_str(cs_json).unwrap();
        assert_eq!(resp.code, 0);
        assert_eq!(resp.data.list.len(), 2);
        assert!(resp.data.list[0].home.player_grade_detail.is_empty());
        assert_eq!(resp.data.list[0].home.name, "G2");
        assert_eq!(resp.data.list[1].home.name, "");
        assert_eq!(resp.data.list[1].home_team.title, "FaZe");

        let null_data: BiliEsportsResp =
            serde_json::from_str(r#"{"code": -400, "message": "err", "data": null}"#).unwrap();
        assert_eq!(null_data.code, -400);
        assert!(null_data.data.list.is_empty());

        let null_list: BiliEsportsResp =
            serde_json::from_str(r#"{"code": 0, "message": "0", "data": {"list": null}}"#).unwrap();
        assert!(null_list.data.list.is_empty());

        assert!(!is_non_esports_match_prose("all", ""));
        assert!(!is_non_esports_match_prose("all", "2026-12-10"));
        assert!(!is_non_esports_match_prose("all", "2026-12-01 2026-12-10"));
        assert!(!is_non_esports_match_prose("blg", "2026-12-01 2026-12-10"));
        assert!(!is_non_esports_match_prose("blg", "vs tes"));
        assert!(is_non_esports_match_prose("all", "lines with foo"));
        assert!(is_non_esports_match_prose("the", "following text"));
    }

    #[test]
    fn lol_query_handles_multiword_vs_trailing_dates_and_empty_news() {
        let txt = ESPORTS_TEXT.get(rb_core::i18n::Locale::En);
        let now = 1_797_163_200;

        let (f1, hs1, _, _, _) = parse_lol_query("blg vs tes", now, txt).unwrap();
        assert_eq!(f1, "blg vs tes");
        assert!(!hs1);

        let (f2, hs2, s2, e2, _) = parse_lol_query("blg vs tes 2026-05-01", now, txt).unwrap();
        assert_eq!(f2, "blg vs tes");
        assert!(hs2);
        assert!(e2 > s2);

        let (f3, hs3, s3, e3, _) =
            parse_lol_query("blg vs tes 2026-05-01 2026-05-03", now, txt).unwrap();
        assert_eq!(f3, "blg vs tes");
        assert!(hs3);
        assert_eq!(e3 - s3, 3 * 86_400 - 1);

        assert!(parse_lol_query("blg 2026-99-99", now, txt).is_err());
        assert!(parse_lol_query("blg 2026-05-01 bad", now, txt).is_err());

        assert!(lol_match_matches_filter("BLG vs TES", "blg vs tes"));
        assert!(lol_match_matches_filter("TES vs BLG", "blg vs tes"));
        assert!(!lol_match_matches_filter("BLG vs JDG", "blg vs tes"));

        let empty_news: LolNewsDetail = serde_json::from_str(r#"{"sExt4": "   "}"#).unwrap();
        assert!(
            empty_news
                .s_ext4
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
        );
        assert!(!is_non_esports_match_prose("dplus", "kia vs gen.g"));
    }

    #[tokio::test]
    async fn lol_prose_passes_through_without_hitting_upstream() {
        let rt = crate::testing::test_runtime();
        for msg in ["lol that was so funny", "lol what a crazy game"] {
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
                1000,
            )
            .await
            .unwrap();
            assert_eq!(out, crate::skills::SkillOutcome::Pass, "msg={msg}");
        }

        let titles: Option<Vec<LolNewsTitle>> = serde_json::from_str(
            r#"[{"title":"LPL Match"},{"Title":"Legacy Match"},{"title":null}]"#,
        )
        .unwrap();
        let decoded: Vec<String> = titles
            .unwrap_or_default()
            .into_iter()
            .map(|it| it.title.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        assert_eq!(decoded, vec!["LPL Match", "Legacy Match"]);

        let null_titles: Option<Vec<LolNewsTitle>> = serde_json::from_str("null").unwrap();
        assert_eq!(null_titles.unwrap_or_default().len(), 0);

        assert!(!is_non_esports_match_prose("top", "Esports 2026-05-01"));
        assert!(!is_non_esports_match_prose(
            "hanwha",
            "Life 2026-05-01 2026-05-03"
        ));
        assert!(!is_non_esports_match_prose("blg", "2026-05-01 bad"));
        assert!(!is_non_esports_match_prose(
            "top",
            "Esports vs Bilibili Gaming 2026-05-01"
        ));
        assert!(!is_non_esports_match_prose("all", "2026-05-01 2026-05-03"));

        assert!(is_non_esports_match_prose("all", "of us"));
        assert!(is_non_esports_match_prose(
            "why",
            "is Rust vs Go such a debate"
        ));
        assert!(is_non_esports_match_prose(
            "python",
            "vs Rust performance in web servers"
        ));
        assert!(is_non_esports_match_prose("a", "vs b"));
        assert!(is_non_esports_match_prose("blg", "vs tes vs jdg"));

        for bad_date_msg in ["lol blg 2026-05-01 bad", "lol Top Esports 2026-05-01 bad"] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: bad_date_msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let err = crate::skills::dispatch_message(
                &rt,
                &inv,
                &inv.msg,
                rb_core::i18n::Locale::En,
                1000,
            )
            .await
            .unwrap_err();
            assert_eq!(
                err.kind(),
                rb_core::ErrorKind::InvalidInput,
                "msg={bad_date_msg}"
            );
        }

        for vs_prose_msg in [
            "lol why is Rust vs Go such a debate",
            "match Python vs Rust performance in web servers",
        ] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: vs_prose_msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let out = crate::skills::dispatch_message(
                &rt,
                &inv,
                &inv.msg,
                rb_core::i18n::Locale::En,
                1000,
            )
            .await
            .unwrap();
            assert_eq!(out, crate::skills::SkillOutcome::Pass, "msg={vs_prose_msg}");
        }
    }
}
