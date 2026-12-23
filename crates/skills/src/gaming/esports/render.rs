//! Query parsing, prose classification, and schedule formatters for esports commands.

use rb_core::time::{
    SHANGHAI_OFFSET_SECS, days_from_civil, format_shanghai_date, format_shanghai_datetime,
    parse_date_ymd,
};
use rb_core::{DomainError, Result};

use super::EsportsText;
use super::api::{BiliMatch, LolMatch};

pub(super) fn shanghai_day_bounds(ymd: &str) -> Option<(i64, i64)> {
    let (y, m, d) = parse_date_ymd(ymd)?;
    let start_utc = days_from_civil(y, m, d) * 86_400 - SHANGHAI_OFFSET_SECS;
    Some((start_utc, start_utc + 86_400 - 1))
}

fn looks_like_date_token(tok: &str) -> bool {
    tok.len() >= 8
        && tok
            .as_bytes()
            .get(..4)
            .is_some_and(|b| b.iter().all(u8::is_ascii_digit))
        && tok.contains('-')
}

pub(super) fn is_non_esports_match_prose(first_lower: &str, tail: &str) -> bool {
    let mut tokens = Vec::with_capacity(6);
    tokens.push(first_lower);
    tokens.extend(tail.split_whitespace());
    let is_date = |tok: &str| parse_date_ymd(tok).is_some() || looks_like_date_token(tok);
    let len = tokens.len();
    let filter_len = if len >= 2
        && ((is_date(tokens[len - 2]) && is_date(tokens[len - 1]))
            || parse_date_ymd(tokens[len - 2]).is_some())
    {
        len - 2
    } else if len >= 1 && is_date(tokens[len - 1]) {
        len - 1
    } else {
        len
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
            let (left, right) = (idx, filter_tokens.len() - idx - 1);
            !(1..=2).contains(&left) || !(1..=2).contains(&right)
        }
    }
}

pub(super) fn parse_lol_query(
    rest: &str,
    now_unix: i64,
    txt: &EsportsText,
) -> Result<(String, bool, i64, i64, i64)> {
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    let len = tokens.len();
    let is_date = |tok: &str| shanghai_day_bounds(tok).is_some() || looks_like_date_token(tok);
    if len >= 2 && is_date(tokens[len - 2]) && is_date(tokens[len - 1]) {
        let Some((s0, _)) = shanghai_day_bounds(tokens[len - 2]) else {
            return Err(DomainError::bad_input(txt.invalid_start_date));
        };
        let Some((_, e1)) = shanghai_day_bounds(tokens[len - 1]) else {
            return Err(DomainError::bad_input(txt.invalid_end_date));
        };
        if e1 < s0 || (e1 - s0) > 31 * 86_400 {
            return Err(DomainError::bad_input(txt.date_span_too_large));
        }
        return Ok((
            tokens[..len - 2].join(" ").to_ascii_lowercase(),
            true,
            s0,
            e1,
            e1,
        ));
    }
    if len >= 2 && shanghai_day_bounds(tokens[len - 2]).is_some() {
        return Err(DomainError::bad_input(txt.invalid_end_date));
    }
    if len >= 1 && is_date(tokens[len - 1]) {
        let Some((s0, s1)) = shanghai_day_bounds(tokens[len - 1]) else {
            return Err(DomainError::bad_input(txt.invalid_start_date));
        };
        return Ok((
            tokens[..len - 1].join(" ").to_ascii_lowercase(),
            true,
            s0,
            s1,
            s1,
        ));
    }
    let (s0, s1) =
        shanghai_day_bounds(&format_shanghai_date(now_unix)).unwrap_or((now_unix, now_unix));
    Ok((
        tokens.join(" ").to_ascii_lowercase(),
        false,
        s0,
        now_unix,
        s1,
    ))
}

pub(super) fn lol_match_matches_filter(match_name: &str, filter: &str) -> bool {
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

pub(super) fn format_lol_match(m: &LolMatch) -> String {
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

pub(super) fn format_bili_matches(list: Vec<BiliMatch>, with_grade: bool) -> String {
    list.into_iter()
        .map(|m| {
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
                format!(
                    "{} ~ {}",
                    format_shanghai_datetime(m.stime),
                    format_shanghai_datetime(m.etime)
                ),
                format!(
                    "{home_name} {} - {} {away_name}",
                    m.home_score, m.away_score
                ),
            ];
            if with_grade {
                for (team, grades) in [
                    (home_name, m.home.player_grade_detail),
                    (away_name, m.away.player_grade_detail),
                ] {
                    for g in grades {
                        lines.push(format!(
                            "{team} {} {} {} ({})",
                            g.nickname, g.position, g.avg_grade, g.grade_users
                        ));
                    }
                }
            }
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
