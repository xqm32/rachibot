//! Esports schedules & LPL post-match analysis (`match`, `lol`, `lolm`, `csm`, `valm`).

mod api;
mod render;

use rb_core::dsl::TagSet;
use rb_core::media::split_first_word;
use rb_core::time::{SHANGHAI_OFFSET_SECS, parse_date_ymd, parse_datetime_with_default_offset};
use rb_core::{DomainError, ErrorKind, Part, Result, locale_text};
use rb_store::EntryKind;

use self::api::{
    decode_lol_brief_games, fetch_bili_matches, fetch_lol_brief, fetch_lol_detail,
    fetch_lol_matches, fetch_lol_news_titles,
};
use self::render::{
    format_bili_matches, format_lol_match, is_non_esports_match_prose, lol_match_matches_filter,
    parse_lol_query, shanghai_day_bounds,
};
use crate::{PromptPatch, SkillContext, SkillOutcome};

locale_text!(pub(super) ESPORTS_TEXT (EsportsText) => {
    invalid_start_date: {
        zh: "开始日期格式有误，请用 YYYY-MM-DD（如 2026-12-10）",
        en: "Invalid start date format; use YYYY-MM-DD (e.g. 2026-12-10)",
    },
    invalid_end_date: {
        zh: "结束日期格式有误，请用 YYYY-MM-DD（如 2026-12-10）",
        en: "Invalid end date format; use YYYY-MM-DD (e.g. 2026-12-10)",
    },
    bili_api_err: {
        zh: "B站赛程接口返回错误 (code {code})",
        en: "Bilibili esports API error (code {code})",
    },
    empty_matches: {
        zh: "📭 当日暂无该赛事赛程",
        en: "📭 No matches scheduled for that date",
    },
    lol_no_active_games: {
        zh: "📭 当前暂无进行中的 LOL 赛事",
        en: "📭 No active LOL tournaments right now",
    },
    lol_no_matches_day: {
        zh: "📭 当日暂无 LOL 赛程",
        en: "📭 No LOL matches scheduled for that date",
    },
    lol_no_news: {
        zh: "📭 该场次暂无关联赛事战报",
        en: "📭 No news articles found for that match",
    },
    lol_match_not_found: {
        zh: "未找到匹配的 LOL 赛程：{q}",
        en: "No matching LOL match found: {q}",
    },
    lol_missing_token: {
        zh: "未配置 LOL 数据接口授权（LOL_API_TOKEN 或 $lol）",
        en: "LOL match API token is not configured (LOL_API_TOKEN or $lol)",
    },
    lol_analyst_prompt: {
        zh: "你是专业的英雄联盟赛事数据分析师。请结合下方对战明细数据，从阵容节奏、对线优劣、关键团战节点与选手表现做简洁专业的中文复盘，使用清晰分点列表，不要输出 Markdown 表格。",
        en: "You are a professional League of Legends esports analyst. Provide a concise English post-match breakdown of draft tempo, laning phase, decisive teamfights, and player performance using clean bullet points without Markdown tables.",
    },
});

fn has_esports_tag(ctx: SkillContext<'_>) -> bool {
    ctx.has_tag("grade")
        || ctx.has_tag("gaming")
        || ctx.has_tag("last")
        || ctx.has_tag("news")
        || ctx.has_tag("detail")
}

pub(crate) async fn run_match(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let (first, tail) = split_first_word(ctx.arg());
    let first_lower = first.to_ascii_lowercase();
    let explicit_game = matches!(first_lower.as_str(), "lol" | "cs" | "val");
    if !explicit_game
        && !has_esports_tag(ctx)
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
    if !has_esports_tag(ctx)
        && !first.is_empty()
        && parse_date_ymd(first).is_none()
        && is_non_esports_match_prose(&first.to_ascii_lowercase(), tail)
    {
        return Ok(SkillOutcome::Pass);
    }
    run_lol_inner(ctx, ctx.arg()).await
}

async fn run_bili_esports(ctx: SkillContext<'_>, game: &str, rest: &str) -> Result<SkillOutcome> {
    let txt = ctx.text(&ESPORTS_TEXT);
    let mut fields = rest.split_whitespace();
    let start = match fields.next() {
        Some(s) if parse_date_ymd(s).is_some() => s.to_string(),
        Some(_) => return Err(DomainError::bad_input(txt.invalid_start_date)),
        None => rb_core::time::format_shanghai_date(ctx.now_unix),
    };
    let end = match fields.next() {
        Some(e) if parse_date_ymd(e).is_some() => e.to_string(),
        Some(_) => return Err(DomainError::bad_input(txt.invalid_end_date)),
        None => start.clone(),
    };
    let payload = fetch_bili_matches(ctx, game, &start, &end).await?;
    if payload.code != 0 {
        let msg = if payload.message.trim().is_empty() {
            ctx.render_fmt(txt.bili_api_err, &[("code", &payload.code)])
        } else {
            payload.message.trim().to_string()
        };
        return Err(DomainError::unavailable(msg));
    }
    if payload.data.list.is_empty() {
        return ctx.reply(txt.empty_matches);
    }
    ctx.reply(format_bili_matches(payload.data.list, ctx.has_tag("grade")))
}

async fn run_lol_inner(ctx: SkillContext<'_>, rest: &str) -> Result<SkillOutcome> {
    let txt = ctx.text(&ESPORTS_TEXT);
    let (filter, has_start, start_day_start, end_unix, end_day_end) =
        parse_lol_query(rest, ctx.now_unix, txt)?;
    let raw_brief = fetch_lol_brief(ctx).await?;
    let active_games: Vec<_> = decode_lol_brief_games(&raw_brief)?
        .into_iter()
        .filter(|g| {
            shanghai_day_bounds(g.s_date.trim())
                .zip(shanghai_day_bounds(g.e_date.trim()))
                .is_some_and(|((gs, _), (_, ge))| gs < end_day_end && ge > start_day_start)
        })
        .collect();

    if ctx.has_tag("gaming") {
        if active_games.is_empty() {
            return ctx.reply(txt.lol_no_active_games);
        }
        return ctx.reply(
            active_games
                .into_iter()
                .map(|g| format!("{} {} ~ {}", g.game_name, g.s_date, g.e_date))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }

    let all_matches = fetch_lol_matches(ctx, &active_games).await?;
    if filter == "all" {
        let matched: Vec<String> = all_matches
            .iter()
            .filter(|m| {
                parse_datetime_with_default_offset(m.match_date.trim(), SHANGHAI_OFFSET_SECS)
                    .is_some_and(|ts| ts >= start_day_start && ts <= end_day_end)
            })
            .map(format_lol_match)
            .collect();
        return ctx.reply(if matched.is_empty() {
            txt.lol_no_matches_day.to_string()
        } else {
            matched.join("\n")
        });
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
        let titles = fetch_lol_news_titles(ctx, &selected.b_match_id).await?;
        return ctx.reply(if titles.is_empty() {
            txt.lol_no_news.to_string()
        } else {
            titles.join("\n")
        });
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
        && let Some(val) = match ctx.rt.db.get_entry_cached(EntryKind::Cfg, "lol") {
            rb_store::CacheLookup::Hit(hit) => hit,
            rb_store::CacheLookup::Miss => {
                ctx.db()
                    .read(|db| db.entries().get(EntryKind::Cfg, "lol"))
                    .await?
            }
        }
    {
        auth = val.trim().to_string();
    }
    if auth.is_empty() {
        return Err(DomainError::new(
            ErrorKind::Forbidden,
            txt.lol_missing_token,
        ));
    }

    let detail = fetch_lol_detail(ctx, &selected.b_match_id, &auth).await?;
    if ctx.has_tag("detail") {
        return ctx.reply(detail);
    }
    let custom_lol = match ctx.rt.db.get_entry_cached(EntryKind::Prompt, "lol") {
        rb_store::CacheLookup::Hit(hit) => hit.is_some_and(|v| !v.trim().is_empty()),
        rb_store::CacheLookup::Miss => {
            ctx.db()
                .read(|db| {
                    Ok(db
                        .entries()
                        .get(EntryKind::Prompt, "lol")?
                        .is_some_and(|v| !v.trim().is_empty()))
                })
                .await?
        }
    };
    let mut patch = PromptPatch {
        extra_parts: vec![Part::text(detail)],
        consumed_tags: vec!["gaming", "last", "news", "detail", "grade"]
            .into_iter()
            .map(str::to_string)
            .collect(),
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
    use super::api::*;
    use super::*;
    use rb_core::i18n::Locale;

    #[test]
    fn esports_dto_and_query_parsing() {
        let games = decode_lol_brief_games(
            r#"var GameList={"msg":{"sGameList":{"2026":[{"GameId":"210","GameName":"LPL","sDate":"2026-12-01","eDate":"2026-12-20"}]}}};"#,
        )
        .unwrap();
        assert_eq!(
            (
                games.len(),
                games[0].game_id.as_str(),
                games[0].game_name.as_str()
            ),
            (1, "210", "LPL")
        );

        let cs: BiliEsportsResp = serde_json::from_str(r#"{"code":0,"message":null,"data":{"list":[{"game_stage":"淘汰赛","stime":1797066000,"etime":1797109200,"home_score":2,"away_score":1,"season":{"title":"Major"},"home":{"name":"G2","player_grade_detail":null},"away":null,"home_team":{"title":"G2"},"away_team":{"title":"NAVI"}}]}}"#).unwrap();
        assert_eq!(cs.data.list.len(), 1);
        assert!(cs.data.list[0].home.player_grade_detail.is_empty());
        assert_eq!(cs.data.list[0].away.name, "");
        assert!(
            serde_json::from_str::<BiliEsportsResp>(r#"{"code":-400,"data":null}"#)
                .unwrap()
                .data
                .list
                .is_empty()
        );

        let txt = ESPORTS_TEXT.get(Locale::En);
        let now = 1_797_163_200;
        let (f1, hs1, _, _, _) = parse_lol_query("blg vs tes", now, txt).unwrap();
        assert_eq!((f1.as_str(), hs1), ("blg vs tes", false));
        let (f2, hs2, s2, e2, _) =
            parse_lol_query("blg vs tes 2026-05-01 2026-05-03", now, txt).unwrap();
        assert_eq!(
            (f2.as_str(), hs2, e2 - s2),
            ("blg vs tes", true, 3 * 86_400 - 1)
        );
        assert!(parse_lol_query("blg 2026-99-99", now, txt).is_err());
        assert!(parse_lol_query("blg 2026-05-01 bad", now, txt).is_err());
        assert!(lol_match_matches_filter("TES vs BLG", "blg vs tes"));
        assert!(!lol_match_matches_filter("BLG vs JDG", "blg vs tes"));
    }

    #[tokio::test]
    async fn lol_prose_passes_and_bad_date_errors() {
        let rt = crate::context::test_rt();
        let pref = rb_store::UserPref::default();
        for msg in [
            "lol that was so funny",
            "lol what a crazy game",
            "lol why is Rust vs Go such a debate",
            "match Python vs Rust performance in web servers",
        ] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(
                crate::dispatch_message(&rt, &inv, &pref, &inv.msg, Locale::En, 1000)
                    .await
                    .unwrap(),
                SkillOutcome::Pass,
                "msg={msg}"
            );
        }
        for bad in ["lol blg 2026-05-01 bad", "lol Top Esports 2026-05-01 bad"] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: bad.to_string(),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(
                crate::dispatch_message(&rt, &inv, &pref, &inv.msg, Locale::En, 1000)
                    .await
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidInput,
                "msg={bad}"
            );
        }
        let titles: Option<Vec<LolNewsTitle>> = serde_json::from_str(
            r#"[{"title":"LPL Match"},{"Title":"Legacy Match"},{"title":null}]"#,
        )
        .unwrap();
        let out: Vec<String> = titles
            .unwrap_or_default()
            .into_iter()
            .map(|t| t.title.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        assert_eq!(out, vec!["LPL Match", "Legacy Match"]);
        assert!(
            serde_json::from_str::<Option<Vec<LolNewsTitle>>>("null")
                .unwrap()
                .unwrap_or_default()
                .is_empty()
        );
        assert!(is_non_esports_match_prose("all", "of us"));
        assert!(!is_non_esports_match_prose("dplus", "kia vs gen.g"));
        assert!(!is_non_esports_match_prose("all", "2026-05-01 2026-05-03"));
    }
}
