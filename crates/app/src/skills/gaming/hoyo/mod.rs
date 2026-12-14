//! `HoYoverse` live event / BP / banner calendar (`hoyo`, `mhy`, `米哈游日历`, `米游日历`).

mod parse;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use futures_util::stream::{self, StreamExt};
use rb_core::i18n::{self, LocaleTable};
use rb_core::time::format_shanghai_short;
use rb_core::{DomainError, Result};

use self::parse::{AnnResp, HoyoCategory, HoyoEvent, HoyoGame, extract_hoyo_events};
use crate::skills::net::BROWSER_UA;
use crate::skills::{SkillContext, SkillOutcome};

struct HoyoText {
    syntax: &'static str,
    example: &'static str,
    unavailable: &'static str,
    title: &'static str,
    fetch_failed: &'static str,
    empty_game: &'static str,
    empty_filtered: &'static str,
    more_events: &'static str,
    starts_in: &'static str,
    time_left: &'static str,
    lt_one_min: &'static str,
    days_only: &'static str,
    days_hours: &'static str,
    hours_only: &'static str,
    hours_mins: &'static str,
    mins_only: &'static str,
    footer_overview: &'static str,
    footer_filtered: &'static str,
    game_names: [(&'static str, &'static str); 5],
}

static HOYO_TEXT: LocaleTable<HoyoText> = LocaleTable {
    zh: &HoyoText {
        syntax: "/x hoyo [游戏] [分类] [天数]",
        example: "/x hoyo bp · /x hoyo 原神 卡池 · /x hoyo sr zzz 7d",
        unavailable: "米哈游日历暂时不可用，请稍后再试",
        title: "📅 米哈游游戏日历 ({now})",
        fetch_failed: "  ⚠️ 公告拉取失败",
        empty_game: "  暂无符合条件的近期日程",
        empty_filtered: "  暂无匹配的日程（可加 #all 查看全部公告）",
        more_events: "  … 还有 {n} 条（指定游戏名或加 #all 查看全部）",
        starts_in: "🔜 {dur}后开始 · {at}开始",
        time_left: "{badge} 剩{dur} · {at}截止",
        lt_one_min: "<1分",
        days_only: "{d}天",
        days_hours: "{d}天{h}小时",
        hours_only: "{h}小时",
        hours_mins: "{h}小时{m}分",
        mins_only: "{m}分",
        footer_overview: "💡 仅展示核心期数；指定游戏名（/x hoyo 原神）或加 #all 查看全部，筛选：/x hoyo bp / 卡池 / 7d",
        footer_filtered: "💡 图例：🔴 ≤3天  🟡 ≤7天  🟢 >7天  🔜 即将开始",
        game_names: [
            ("ys", "原神"),
            ("sr", "崩坏：星穹铁道"),
            ("zzz", "绝区零"),
            ("hyg", "星布谷地"),
            ("bh3", "崩坏3"),
        ],
    },
    en: &HoyoText {
        syntax: "/x hoyo [game] [category] [days]",
        example: "/x hoyo bp · /x hoyo ys banner · /x hoyo sr zzz 7d",
        unavailable: "HoYoverse calendar is temporarily unavailable; please retry later",
        title: "📅 HoYoverse Calendar ({now})",
        fetch_failed: "  ⚠️ Failed to fetch announcements",
        empty_game: "  No matching upcoming events",
        empty_filtered: "  No matching events (add #all to include permanent notices)",
        more_events: "  … {n} more (specify game name or #all)",
        starts_in: "🔜 Starts in {dur} · {at}",
        time_left: "{badge} {dur} left · ends {at}",
        lt_one_min: "<1m",
        days_only: "{d}d",
        days_hours: "{d}d{h}h",
        hours_only: "{h}h",
        hours_mins: "{h}h{m}m",
        mins_only: "{m}m",
        footer_overview: "💡 Overview only; pass a game (/x hoyo ys) or #all for full list, or filter: bp / banner / 7d",
        footer_filtered: "💡 Legend: 🔴 ≤3d  🟡 ≤7d  🟢 >7d  🔜 Upcoming",
        game_names: [
            ("ys", "Genshin Impact"),
            ("sr", "Honkai: Star Rail"),
            ("zzz", "Zenless Zone Zero"),
            ("hyg", "Petit Planet"),
            ("bh3", "Honkai Impact 3rd"),
        ],
    },
};

#[derive(Debug, Clone)]
struct HoyoQuery {
    games: Vec<HoyoGame>,
    category: HoyoCategory,
    max_days: i64,
    include_all: bool,
}

fn parse_day_token(tok: &str) -> Option<i64> {
    let raw = tok
        .strip_suffix('d')
        .or_else(|| tok.strip_suffix('天'))?
        .trim();
    raw.parse::<i64>().ok().filter(|&n| (1..=365).contains(&n))
}

fn parse_hoyo_query(ctx: SkillContext<'_>, txt: &HoyoText) -> Result<HoyoQuery> {
    let mut category = if ctx.has_tag("bp") {
        HoyoCategory::Bp
    } else if ctx.has_tag("banner") {
        HoyoCategory::Banner
    } else {
        HoyoCategory::All
    };
    let mut max_days = if ctx.has_tag("days") {
        ctx.tag("days")
            .unwrap_or("")
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|&d| (1..=365).contains(&d))
            .ok_or_else(|| ctx.usage(txt.syntax, txt.example))?
    } else {
        0
    };

    let mut games = Vec::new();
    let mut seen = HashSet::new();
    for tok in ctx.arg().split_whitespace() {
        let low = tok.trim().to_ascii_lowercase();
        if let Some(g) = HoyoGame::parse_alias(&low) {
            if seen.insert(g) {
                games.push(g);
            }
            continue;
        }
        if let Some(c) = HoyoCategory::parse_alias(&low) {
            category = c;
            continue;
        }
        if let Some(d) = parse_day_token(&low) {
            max_days = d;
            continue;
        }
        return Err(ctx.usage(txt.syntax, txt.example));
    }
    if games.is_empty() {
        games.extend_from_slice(&HoyoGame::ALL);
    }
    Ok(HoyoQuery {
        games,
        category,
        max_days,
        include_all: ctx.has_tag("all"),
    })
}

fn format_compact_dur(txt: &HoyoText, secs: i64) -> String {
    if secs < 60 {
        return txt.lt_one_min.to_string();
    }
    let total_min = secs / 60;
    let days = total_min / (24 * 60);
    let hours = (total_min % (24 * 60)) / 60;
    let mins = total_min % 60;
    let (d_s, h_s, m_s) = (days.to_string(), hours.to_string(), mins.to_string());
    if days > 7 {
        i18n::render(txt.days_only, &[("d", &d_s)])
    } else if days > 0 {
        if hours > 0 {
            i18n::render(txt.days_hours, &[("d", &d_s), ("h", &h_s)])
        } else {
            i18n::render(txt.days_only, &[("d", &d_s)])
        }
    } else if hours > 0 {
        if mins > 0 {
            i18n::render(txt.hours_mins, &[("h", &h_s), ("m", &m_s)])
        } else {
            i18n::render(txt.hours_only, &[("h", &h_s)])
        }
    } else {
        i18n::render(txt.mins_only, &[("m", &m_s)])
    }
}

fn format_countdown(txt: &HoyoText, ev: &HoyoEvent, now_unix: i64) -> String {
    if ev.start_unix > now_unix {
        let dur = format_compact_dur(txt, ev.start_unix - now_unix);
        let at = format_shanghai_short(ev.start_unix);
        return i18n::render(txt.starts_in, &[("dur", &dur), ("at", &at)]);
    }
    let rem = ev.end_unix - now_unix;
    let badge = if rem <= 3 * 86_400 {
        "🔴"
    } else if rem <= 7 * 86_400 {
        "🟡"
    } else {
        "🟢"
    };
    let dur = format_compact_dur(txt, rem);
    let at = format_shanghai_short(ev.end_unix);
    i18n::render(
        txt.time_left,
        &[("badge", badge), ("dur", &dur), ("at", &at)],
    )
}

fn select_overview_events(events: &[HoyoEvent], limit: usize) -> Vec<&HoyoEvent> {
    if events.len() <= limit {
        return events.iter().collect();
    }
    let mut keep = vec![false; events.len()];
    let mut count = 0;
    for (i, ev) in events.iter().enumerate() {
        if ev.category == HoyoCategory::Bp || ev.category == HoyoCategory::Version {
            keep[i] = true;
            count += 1;
            if count >= limit {
                break;
            }
        }
    }
    for (i, flag) in keep.iter_mut().enumerate() {
        if count >= limit {
            break;
        }
        if !*flag {
            *flag = true;
            count += 1;
        }
        let _ = i;
    }
    events
        .iter()
        .enumerate()
        .filter_map(|(i, ev)| keep[i].then_some(ev))
        .collect()
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&HOYO_TEXT);
    let q = parse_hoyo_query(ctx, txt)?;
    let now = ctx.now_unix;

    let fetched: Vec<(HoyoGame, std::result::Result<Vec<HoyoEvent>, String>)> =
        stream::iter(q.games.iter().copied())
            .map(|gid| async move {
                let res = ctx
                    .get_json_with::<AnnResp>(
                        gid.url(),
                        &[("User-Agent", BROWSER_UA), ("Accept", "application/json")],
                    )
                    .await;
                let events = match res {
                    Ok(ann) if ann.retcode != 0 => {
                        Err(format!("retcode {}: {}", ann.retcode, ann.message))
                    }
                    Ok(ann) => {
                        let list = extract_hoyo_events(gid, ann, now, q.include_all)
                            .into_iter()
                            .filter(|ev| {
                                (q.category == HoyoCategory::All || ev.category == q.category)
                                    && (q.max_days <= 0
                                        || ev.next_milestone(now) - now <= q.max_days * 86_400)
                            })
                            .collect();
                        Ok(list)
                    }
                    Err(e) => Err(e.to_string()),
                };
                (gid, events)
            })
            .buffer_unordered(5)
            .collect()
            .await;

    let mut by_game: HashMap<HoyoGame, Vec<HoyoEvent>> = HashMap::new();
    let mut failed = HashSet::new();
    let mut err_msgs = Vec::new();
    for (gid, res) in fetched {
        match res {
            Ok(ev) => {
                by_game.insert(gid, ev);
            }
            Err(msg) => {
                failed.insert(gid);
                err_msgs.push(format!("{}: {msg}", gid.code()));
            }
        }
    }

    if failed.len() == q.games.len() {
        return Err(DomainError::wrap(
            rb_core::ErrorKind::Unavailable,
            txt.unavailable,
            std::io::Error::other(err_msgs.join("; ")),
        ));
    }

    if ctx.has_tag("raw") {
        let val = serde_json::to_value(&by_game)
            .map_err(|e| DomainError::internal(format!("encode hoyo json: {e}")))?;
        return ctx.reply_json(val);
    }

    let now_s = format_shanghai_short(now);
    let mut out = i18n::render(txt.title, &[("now", &now_s)]);
    let is_overview = q.games.len() > 1 && q.category == HoyoCategory::All && !q.include_all;
    let limit = if is_overview { 6 } else { 25 };

    for &gid in &q.games {
        let gname = txt
            .game_names
            .iter()
            .find(|(code, _)| *code == gid.code())
            .map_or(gid.code(), |(_, name)| *name);
        let _ = write!(out, "\n\n{} 【{gname}】", gid.emoji());
        if failed.contains(&gid) {
            out.push('\n');
            out.push_str(txt.fetch_failed);
            continue;
        }
        let events = by_game.get(&gid).map_or(&[][..], Vec::as_slice);
        if events.is_empty() {
            out.push('\n');
            out.push_str(if q.category == HoyoCategory::All && q.max_days <= 0 {
                txt.empty_game
            } else {
                txt.empty_filtered
            });
            continue;
        }
        let shown: Vec<&HoyoEvent> = if is_overview && events.len() > limit {
            select_overview_events(events, limit)
        } else {
            events.iter().take(limit).collect()
        };
        for ev in &shown {
            let _ = write!(
                out,
                "\n• {} {}\n  {}",
                ev.category.icon(),
                ev.title,
                format_countdown(txt, ev, now)
            );
        }
        if events.len() > shown.len() {
            let n_s = (events.len() - shown.len()).to_string();
            let _ = write!(out, "\n{}", i18n::render(txt.more_events, &[("n", &n_s)]));
        }
    }

    out.push_str("\n\n");
    out.push_str(if is_overview {
        txt.footer_overview
    } else {
        txt.footer_filtered
    });
    ctx.reply(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::Request;
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;

    use super::*;
    use crate::skills::TriggerKind;
    use crate::testing::test_runtime;

    #[test]
    fn hoyo_query_rejects_bare_days_tag_and_accepts_case_insensitive_value() {
        let rt = test_runtime();
        let txt = HOYO_TEXT.get(Locale::En);

        let inv_bare = parse(Request {
            msg: "#DAYS hoyo".to_string(),
            ..Default::default()
        })
        .unwrap();
        let err = parse_hoyo_query(
            SkillContext {
                rt: &rt,
                inv: &inv_bare,
                trigger: TriggerKind::Command {
                    word: "hoyo",
                    arg: "",
                },
                locale: Locale::En,
                now_unix: 1_796_947_200,
            },
            txt,
        )
        .err()
        .unwrap();
        assert_eq!(err.kind(), rb_core::ErrorKind::InvalidInput);

        let inv_val = parse(Request {
            msg: "#DAYS:7 hoyo ys".to_string(),
            ..Default::default()
        })
        .unwrap();
        let q = parse_hoyo_query(
            SkillContext {
                rt: &rt,
                inv: &inv_val,
                trigger: TriggerKind::Command {
                    word: "hoyo",
                    arg: "ys",
                },
                locale: Locale::En,
                now_unix: 1_796_947_200,
            },
            txt,
        )
        .unwrap();
        assert_eq!(q.max_days, 7);
        assert_eq!(q.games, vec![HoyoGame::Ys]);
    }
}
