//! Random selection, RPG dice (`roll`), and deterministic daily luck (`jrrp`) skills.

use rb_core::i18n::{self, LocaleTable};
use rb_core::media::random_usize;
use rb_core::time::format_shanghai_date;
use rb_core::{DomainError, Result};
use rb_store::EntryKind;
use sha2::{Digest, Sha256};

use crate::skills::{SkillContext, SkillOutcome};

struct RandomText {
    pick_syntax: &'static str,
    roll_sides: &'static str,
    roll_count: &'static str,
    roll_mod: &'static str,
    jrrp_line: &'static str,
    jrrp_advice: &'static str,
    jrrp_tiers: [&'static str; 6],
    jrrp_actions: [&'static str; 15],
}

static RANDOM_TEXT: LocaleTable<RandomText> = LocaleTable {
    zh: &RandomText {
        pick_syntax: "/x pick <选项1> <选项2>...（或 /x pick <键名>）",
        roll_sides: "骰子面数需在 2~10000 之间",
        roll_count: "骰子数量需在 1~20 之间",
        roll_mod: "骰子加值格式有误（范围 -100000~100000）",
        jrrp_line: "🍀 今日人品 ({date}): {score}/100 · {tier}",
        jrrp_advice: "✅ 宜：{good} · ❌ 忌：{bad}",
        jrrp_tiers: [
            "👑 大吉 (SSR)",
            "🌟 大吉",
            "✨ 吉",
            "🌤️ 中平",
            "☁️ 小凶",
            "💀 凶 (宜备份)",
        ],
        jrrp_actions: [
            "写单测",
            "Refactor",
            "合并 PR",
            "上线",
            "摸鱼",
            "买显卡",
            "抽卡",
            "清缓存",
            "调参",
            "早睡",
            "Code Review",
            "加仓",
            "升级依赖",
            "吃火锅",
            "发版本",
        ],
    },
    en: &RandomText {
        pick_syntax: "/x pick <option1> <option2>... (or /x pick <key>)",
        roll_sides: "Dice sides must be between 2 and 10000",
        roll_count: "Dice count must be between 1 and 20",
        roll_mod: "Invalid dice modifier (range -100000~100000)",
        jrrp_line: "🍀 Daily Luck ({date}): {score}/100 · {tier}",
        jrrp_advice: "✅ Do: {good} · ❌ Avoid: {bad}",
        jrrp_tiers: [
            "👑 Legendary (SSR)",
            "🌟 Great Luck",
            "✨ Good",
            "🌤️ Neutral",
            "☁️ Rocky",
            "💀 Cursed (Back up now)",
        ],
        jrrp_actions: [
            "Write tests",
            "Refactor",
            "Merge PR",
            "Ship it",
            "Coffee break",
            "Upgrade GPU",
            "Pull gacha",
            "Clear cache",
            "Tune params",
            "Sleep early",
            "Code Review",
            "Buy the dip",
            "Update deps",
            "Hotpot",
            "Tag release",
        ],
    },
};

fn split_pick_candidates(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.contains(['\n', '|', '｜', ',', '，', '、']) {
        trimmed
            .split(['\n', '|', '｜', ',', '，', '、'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect()
    } else {
        trimmed
            .split_whitespace()
            .map(ToString::to_string)
            .collect()
    }
}

fn is_pick_prose(raw: &str) -> bool {
    const STOPWORDS: &[&str] = &[
        "a", "an", "the", "me", "my", "up", "out", "one", "some", "which", "what", "from", "for",
        "to", "on", "in", "at", "between",
    ];
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(['\n', '|', '｜', ',', '，', '、']) {
        return false;
    }
    let mut words = trimmed.split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    trimmed.split_whitespace().count() > 2
        && STOPWORDS.iter().any(|sw| first.eq_ignore_ascii_case(sw))
}

pub(crate) async fn run_pick(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if is_pick_prose(ctx.arg()) {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&RANDOM_TEXT);
    let mut candidates = split_pick_candidates(ctx.arg());
    if candidates.len() == 1 {
        let key = candidates[0].clone();
        if let Ok(Some(stored)) = ctx
            .db()
            .read(move |db| db.entries().get(EntryKind::Kv, &key))
            .await
        {
            let from_kv = split_pick_candidates(&stored);
            if !from_kv.is_empty() {
                candidates = from_kv;
            }
        }
    }
    if candidates.is_empty() && !ctx.inv.ref_text.is_empty() {
        candidates = split_pick_candidates(&ctx.inv.ref_text);
    }
    if candidates.is_empty() {
        return Err(ctx.usage(txt.pick_syntax, "/x pick ramen sushi tacos"));
    }
    let idx = random_usize(candidates.len());
    ctx.reply(format!("🎯 {}", candidates[idx]))
}

pub(crate) fn run_roll(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let trimmed = ctx.arg().trim();
    if !trimmed.is_empty() && trimmed.contains(char::is_whitespace) {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&RANDOM_TEXT);
    let cleaned = trimmed.to_ascii_lowercase();
    let expr = if cleaned.is_empty() {
        "1d100"
    } else {
        &cleaned
    };

    let Some((cnt_s, rest)) = expr.split_once('d') else {
        let Some(sides) = expr
            .parse::<usize>()
            .ok()
            .filter(|&s| (2..=10_000).contains(&s))
        else {
            return Err(DomainError::bad_input(txt.roll_sides));
        };
        return ctx.reply(format!("🎲 1d{sides} = {}", random_usize(sides) + 1));
    };

    let count = if cnt_s.is_empty() {
        1
    } else {
        cnt_s
            .parse::<usize>()
            .ok()
            .filter(|&c| (1..=20).contains(&c))
            .ok_or_else(|| DomainError::bad_input(txt.roll_count))?
    };

    let (sides_s, modifier) = if let Some(pos) = rest.find(['+', '-']) {
        let sign = if rest.as_bytes()[pos] == b'-' {
            -1_i64
        } else {
            1_i64
        };
        let m_str = rest.get(pos + 1..).unwrap_or("");
        if m_str.is_empty() || !m_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(DomainError::bad_input(txt.roll_mod));
        }
        let m = m_str
            .parse::<i64>()
            .ok()
            .filter(|&v| (0..=100_000).contains(&v))
            .ok_or_else(|| DomainError::bad_input(txt.roll_mod))?;
        (rest.get(..pos).unwrap_or(""), sign * m)
    } else {
        (rest, 0_i64)
    };

    let sides = sides_s
        .parse::<usize>()
        .ok()
        .filter(|&s| (2..=10_000).contains(&s))
        .ok_or_else(|| DomainError::bad_input(txt.roll_sides))?;

    let mut rolls = Vec::with_capacity(count);
    let mut sum = 0_i64;
    for _ in 0..count {
        let r = random_usize(sides) + 1;
        rolls.push(r.to_string());
        sum += i64::try_from(r).unwrap_or(0);
    }
    let total = sum + modifier;
    let mod_str = match modifier.cmp(&0) {
        std::cmp::Ordering::Greater => format!("+{modifier}"),
        std::cmp::Ordering::Less => modifier.to_string(),
        std::cmp::Ordering::Equal => String::new(),
    };
    let spec = format!("{count}d{sides}{mod_str}");
    if count == 1 && modifier == 0 {
        return ctx.reply(format!("🎲 {spec} = {total}"));
    }
    let detail = if modifier != 0 {
        format!("[{}] {mod_str}", rolls.join(", "))
    } else {
        format!("[{}]", rolls.join(", "))
    };
    ctx.reply(format!("🎲 {spec} = {total} ({detail})"))
}

pub(crate) fn run_jrrp(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if !ctx.arg().trim().is_empty() {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&RANDOM_TEXT);
    let date = format_shanghai_date(ctx.now_unix);
    let digest = Sha256::digest(format!("jrrp:{}:{date}", ctx.inv.qq).as_bytes());
    let score = u16::from_be_bytes([digest[0], digest[1]]) % 101;
    let tier = match score {
        100 => txt.jrrp_tiers[0],
        80..=99 => txt.jrrp_tiers[1],
        60..=79 => txt.jrrp_tiers[2],
        40..=59 => txt.jrrp_tiers[3],
        20..=39 => txt.jrrp_tiers[4],
        _ => txt.jrrp_tiers[5],
    };
    let len = txt.jrrp_actions.len();
    let g_idx = usize::from(digest[2]) % len;
    let mut b_idx = usize::from(digest[3]) % len;
    if b_idx == g_idx {
        b_idx = (b_idx + 1) % len;
    }
    let score_s = score.to_string();
    ctx.reply(format!(
        "{}\n{}",
        i18n::render(
            txt.jrrp_line,
            &[("date", &date), ("score", &score_s), ("tier", tier)]
        ),
        i18n::render(
            txt.jrrp_advice,
            &[
                ("good", txt.jrrp_actions[g_idx]),
                ("bad", txt.jrrp_actions[b_idx])
            ]
        )
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_core::{Reply, Request};

    use super::*;
    use crate::skills::dispatch_message;
    use crate::testing::test_runtime;

    #[tokio::test]
    async fn pick_skips_english_prose_and_selects_candidates() {
        let rt = test_runtime();

        let prose = parse(Request {
            msg: "pick a good name for my Rust project".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            dispatch_message(&rt, &prose, &prose.msg, Locale::En, 1000)
                .await
                .unwrap(),
            SkillOutcome::Pass
        );

        let choice = parse(Request {
            msg: "pick ramen sushi tacos".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(matches!(
            dispatch_message(&rt, &choice, &choice.msg, Locale::En, 1000)
                .await
                .unwrap(),
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.starts_with("🎯 ")
        ));
    }

    #[tokio::test]
    async fn roll_rejects_negative_and_malformed_modifiers() {
        let rt = test_runtime();
        for msg in ["roll 1d20+-5", "roll 1d6++2", "roll 1d6-+2"] {
            let bad_mod = parse(Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let err = dispatch_message(&rt, &bad_mod, &bad_mod.msg, Locale::En, 1000)
                .await
                .unwrap_err();
            assert_eq!(err.kind(), rb_core::ErrorKind::InvalidInput, "msg={msg}");
        }
    }
}
