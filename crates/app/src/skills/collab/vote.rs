//! Ephemeral group poll (`vote`) persisted in `rb-store` `plugin_kv` (`ns = "vote"`, 24h TTL).

use std::collections::HashMap;
use std::fmt::Write as _;

use rb_core::i18n::{self, Locale, LocaleTable};
use rb_core::media::truncate_chars;
use rb_core::time::format_utc_iso8601;
use rb_core::ui::bar;
use rb_core::{ActionButton, DomainError, Result};
use serde::{Deserialize, Serialize};

use crate::skills::{SkillContext, SkillOutcome};

const VOTE_TTL_SECS: i64 = 24 * 3_600;

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(b: &bool) -> bool {
    !*b
}

struct VoteText {
    none_active: &'static str,
    none_active_start: &'static str,
    close_btn: &'static str,
    poll_header: &'static str,
    closed_header: &'static str,
    option_line: &'static str,
    footer_hint: &'static str,
    create_syntax: &'static str,
    create_example: &'static str,
    option_range: &'static str,
    single_choice_only: &'static str,
    anon_badge: &'static str,
    multi_badge: &'static str,
}

static VOTE_TEXT: LocaleTable<VoteText> = LocaleTable {
    zh: &VoteText {
        none_active: "当前没有进行中的投票\n发起示例: /x vote 今晚吃啥 | 火锅 | 烧烤 | 麦当劳",
        none_active_start: "当前没有进行中的投票\n发起示例：/x vote 今晚吃啥 | 火锅 | 烧烤",
        close_btn: "🏁 结束投票",
        poll_header: "📊 投票: {topic}{badges} (共 {total} 票)",
        closed_header: "🏁 投票已结束: {topic}{badges} (共 {total} 票)",
        option_line: "\n{num}. {opt}\n   [{bar}] {count}票 ({pct}%){voters}",
        footer_hint: "\n\n💡 投票：/x vote <序号> · 结束：/x vote close",
        create_syntax: "/x vote <主题> | <选项1> | <选项2>（支持 2~8 个选项）",
        create_example: "/x vote 今晚吃啥 | 火锅 | 烧烤 | 麦当劳",
        option_range: "选项编号需在 1~{max} 之间",
        single_choice_only: "当前投票为单选模式，只能选择 1 个选项",
        anon_badge: "🔒匿名",
        multi_badge: "☑️多选",
    },
    en: &VoteText {
        none_active: "No active poll right now\nStart one with: /x vote Dinner | Hotpot | BBQ | Tacos",
        none_active_start: "No active poll right now\nStart one with: /x vote Dinner | Hotpot | BBQ",
        close_btn: "🏁 Close Poll",
        poll_header: "📊 Poll: {topic}{badges} ({total} votes)",
        closed_header: "🏁 Poll Closed: {topic}{badges} ({total} votes)",
        option_line: "\n{num}. {opt}\n   [{bar}] {count} votes ({pct}%){voters}",
        footer_hint: "\n\n💡 Vote: /x vote <number> · Close: /x vote close",
        create_syntax: "/x vote <topic> | <option1> | <option2> (2-8 options)",
        create_example: "/x vote Dinner | Ramen | Tacos | Pizza",
        option_range: "Option number must be between 1 and {max}",
        single_choice_only: "This is a single-choice poll; choose only 1 option",
        anon_badge: "🔒Anon",
        multi_badge: "☑️Multi",
    },
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct GroupPoll {
    #[serde(skip_serializing_if = "String::is_empty")]
    id: String,
    topic: String,
    options: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    anon: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    multi: bool,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    votes: HashMap<String, Vec<usize>>,
    #[serde(rename = "createdBy")]
    created_by: String,
    #[serde(rename = "createdAt")]
    created_at: String,
}

fn encode_poll_vote(poll_id: &str, choices: &[usize]) -> String {
    let joined: Vec<String> = choices.iter().map(ToString::to_string).collect();
    let payload = joined.join(",");
    if poll_id.is_empty() {
        payload
    } else {
        format!("{poll_id}:{payload}")
    }
}

fn decode_poll_vote(raw: &str, expected_poll_id: &str) -> Vec<usize> {
    let body = if let Some((epoch, idx_str)) = raw.split_once(':') {
        if !expected_poll_id.is_empty() && epoch != expected_poll_id {
            return Vec::new();
        }
        idx_str
    } else if !expected_poll_id.is_empty() {
        return Vec::new();
    } else {
        raw
    };
    let mut out: Vec<usize> = body
        .split(',')
        .filter_map(|s| s.trim().parse::<usize>().ok())
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn load_poll_with_votes(ctx: SkillContext<'_>, scope: &str) -> Result<Option<GroupPoll>> {
    let entries = ctx
        .ns::<GroupPoll>("vote")
        .raw()
        .list_scope(scope, ctx.now_unix)?;
    let Some(meta_raw) = entries
        .iter()
        .find(|e| e.key == "meta" || e.key == "_meta")
        .map(|e| &e.value)
    else {
        return Ok(None);
    };
    let mut poll: GroupPoll = serde_json::from_str(meta_raw)
        .map_err(|e| DomainError::unavailable(format!("decode poll meta: {e}")))?;

    for entry in &entries {
        let voter = entry
            .key
            .strip_prefix("ballot:")
            .or_else(|| entry.key.strip_prefix("v:"));
        if let Some(voter_id) = voter {
            let choices = decode_poll_vote(&entry.value, &poll.id);
            if !choices.is_empty() {
                poll.votes.insert(voter_id.to_string(), choices);
            }
        }
    }
    Ok(Some(poll))
}

fn poll_buttons(txt: &VoteText, poll: &GroupPoll) -> Vec<Vec<ActionButton>> {
    let mut rows = Vec::new();
    let mut cur = Vec::new();
    for (i, opt) in poll.options.iter().enumerate() {
        cur.push(ActionButton {
            label: format!("{}. {}", i + 1, truncate_chars(opt, 14)),
            data: format!("v:{}", i + 1),
        });
        if cur.len() == 2 {
            rows.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        rows.push(cur);
    }
    rows.push(vec![ActionButton {
        label: txt.close_btn.to_string(),
        data: "v:close".to_string(),
    }]);
    rows
}

#[allow(clippy::cast_precision_loss)]
fn format_poll_result(loc: Locale, poll: &GroupPoll, closed: bool) -> String {
    let txt = VOTE_TEXT.get(loc);
    let mut counts = vec![0usize; poll.options.len()];
    let mut voters_per_opt: Vec<Vec<&str>> = vec![Vec::new(); poll.options.len()];
    let mut total = 0usize;
    for (voter, choices) in &poll.votes {
        for &idx in choices {
            if let Some(slot) = counts.get_mut(idx) {
                *slot += 1;
                total += 1;
                if !poll.anon {
                    voters_per_opt[idx].push(voter.as_str());
                }
            }
        }
    }
    for list in &mut voters_per_opt {
        list.sort_unstable();
    }

    let mut badge_parts = Vec::new();
    if poll.anon {
        badge_parts.push(txt.anon_badge);
    }
    if poll.multi {
        badge_parts.push(txt.multi_badge);
    }
    let badges = if badge_parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", badge_parts.join(" "))
    };

    let total_s = total.to_string();
    let header_tmpl = if closed {
        txt.closed_header
    } else {
        txt.poll_header
    };
    let mut out = i18n::render(
        header_tmpl,
        &[
            ("topic", &poll.topic),
            ("badges", &badges),
            ("total", &total_s),
        ],
    );

    for (i, opt) in poll.options.iter().enumerate() {
        let c = counts[i];
        let pct = if total > 0 {
            (c as f64) / (total as f64) * 100.0
        } else {
            0.0
        };
        let b = bar(pct / 100.0, 8);
        let num_s = (i + 1).to_string();
        let cnt_s = c.to_string();
        let pct_s = format!("{pct:.0}");
        let voters_str = if !poll.anon && !voters_per_opt[i].is_empty() {
            const MAX_SHOWN: usize = 5;
            let list = &voters_per_opt[i];
            if list.len() > MAX_SHOWN {
                format!(
                    " · 👤 {} +{}",
                    list[..MAX_SHOWN].join(", "),
                    list.len() - MAX_SHOWN
                )
            } else {
                format!(" · 👤 {}", list.join(", "))
            }
        } else {
            String::new()
        };
        let _ = out.write_str(&i18n::render(
            txt.option_line,
            &[
                ("num", &num_s),
                ("opt", opt),
                ("bar", &b),
                ("count", &cnt_s),
                ("pct", &pct_s),
                ("voters", &voters_str),
            ],
        ));
    }
    if !closed {
        out.push_str(txt.footer_hint);
    }
    out
}

fn poll_raw_json(poll: &GroupPoll) -> Result<serde_json::Value> {
    if !poll.anon {
        return serde_json::to_value(poll)
            .map_err(|e| DomainError::internal(format!("encode vote json: {e}")));
    }
    let mut counts = vec![0usize; poll.options.len()];
    for choices in poll.votes.values() {
        for &idx in choices {
            if let Some(slot) = counts.get_mut(idx) {
                *slot += 1;
            }
        }
    }
    Ok(serde_json::json!({
        "id": poll.id,
        "topic": poll.topic,
        "options": poll.options,
        "anon": poll.anon,
        "multi": poll.multi,
        "counts": counts,
        "voterCount": poll.votes.len(),
        "createdAt": poll.created_at,
    }))
}

pub(crate) fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&VOTE_TEXT);
    let scope = ctx.group_scope();
    let trimmed = ctx.arg().trim();
    let lower = trimmed.to_ascii_lowercase();
    let ns = ctx.ns::<GroupPoll>("vote");

    if trimmed.is_empty() || lower == "status" {
        let Some(poll) = load_poll_with_votes(ctx, &scope)? else {
            return ctx.reply(txt.none_active);
        };
        if ctx.has_tag("raw") {
            return ctx.reply_json(poll_raw_json(&poll)?);
        }
        return ctx.reply_buttons(
            format_poll_result(ctx.locale, &poll, false),
            poll_buttons(txt, &poll),
        );
    }

    if matches!(lower.as_str(), "close" | "clear" | "end") {
        let Some(poll) = load_poll_with_votes(ctx, &scope)? else {
            return Err(DomainError::not_found(txt.none_active_start));
        };
        ns.delete_scope(&scope)?;
        return ctx.reply(format_poll_result(ctx.locale, &poll, true));
    }

    if trimmed.contains('|') || trimmed.contains('｜') {
        let normalized = trimmed.replace('｜', "|");
        let mut parts = normalized.split('|');
        let topic = parts.next().unwrap_or("").trim().to_string();
        let options: Vec<String> = parts
            .map(|p| p.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if topic.is_empty() || !(2..=8).contains(&options.len()) {
            return Err(ctx.usage(txt.create_syntax, txt.create_example));
        }

        let poll = GroupPoll {
            id: rb_core::media::uuid_v7(),
            topic,
            options,
            anon: ctx.has_tag("anon"),
            multi: ctx.has_tag("multi"),
            votes: HashMap::new(),
            created_by: ctx.owner().to_string(),
            created_at: format_utc_iso8601(ctx.now_unix),
        };
        ns.replace_scope_entry(
            &scope,
            "meta",
            &poll,
            ctx.now_unix,
            Some(ctx.now_unix.saturating_add(VOTE_TTL_SECS)),
        )?;
        return ctx.reply_buttons(
            format_poll_result(ctx.locale, &poll, false),
            poll_buttons(txt, &poll),
        );
    }

    let picks: Vec<usize> = match trimmed
        .split_whitespace()
        .map(str::parse::<usize>)
        .collect::<std::result::Result<Vec<_>, _>>()
    {
        Ok(v) if !v.is_empty() => v,
        _ => return Ok(SkillOutcome::Pass),
    };

    let Some(poll) = load_poll_with_votes(ctx, &scope)? else {
        return Err(DomainError::not_found(txt.none_active_start));
    };
    if !poll.multi && picks.len() > 1 {
        return Err(DomainError::bad_input(txt.single_choice_only));
    }
    let max_s = poll.options.len().to_string();
    for &choice in &picks {
        if choice == 0 || choice > poll.options.len() {
            return Err(ctx.bad_input(txt.option_range, &[("max", &max_s)]));
        }
    }

    let ballot_key = format!("ballot:{}", ctx.owner());
    let next_choices = if poll.multi {
        let mut current = poll.votes.get(ctx.owner()).cloned().unwrap_or_default();
        for &choice in &picks {
            let zero_idx = choice - 1;
            if let Some(pos) = current.iter().position(|&c| c == zero_idx) {
                current.remove(pos);
            } else {
                current.push(zero_idx);
            }
        }
        current.sort_unstable();
        current.dedup();
        current
    } else {
        vec![picks[0] - 1]
    };

    let exp = Some(ctx.now_unix.saturating_add(VOTE_TTL_SECS));
    if next_choices.is_empty() {
        let _ = ns.raw().delete(&scope, &ballot_key)?;
    } else {
        ns.raw().set(
            &scope,
            &ballot_key,
            &encode_poll_vote(&poll.id, &next_choices),
            ctx.now_unix,
            exp,
        )?;
    }
    let updated = load_poll_with_votes(ctx, &scope)?.unwrap_or(poll);
    ctx.reply_buttons(
        format_poll_result(ctx.locale, &updated, false),
        poll_buttons(txt, &updated),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::{Reply, Request};

    use super::*;
    use crate::infra::Runtime;
    use crate::skills::dispatch_message;
    use crate::testing::test_runtime;

    async fn run_vote(rt: &Runtime, qq: &str, msg: &str) -> Result<SkillOutcome> {
        let inv = parse(Request {
            qq: qq.to_string(),
            group: "g1".to_string(),
            msg: msg.to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(rt, &inv, &inv.msg, Locale::En, 1_700_000_000).await
    }

    #[tokio::test]
    async fn vote_supports_multi_anon_raw_and_english_pass() {
        let rt = test_runtime();

        assert_eq!(
            run_vote(&rt, "u1", "vote counting algorithm")
                .await
                .unwrap(),
            SkillOutcome::Pass
        );

        let created = run_vote(&rt, "u1", "#multi#anon vote Stack | Rust | Go | TS")
            .await
            .unwrap();
        assert!(matches!(
            created,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("🔒Anon") && text.contains("☑️Multi")
        ));

        let voted = run_vote(&rt, "u2", "vote 1 2").await.unwrap();
        assert!(matches!(
            voted,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("(2 votes)") && !text.contains("u2")
        ));

        // Multi-choice toggle removes choice 1 when voted again.
        let toggled = run_vote(&rt, "u2", "vote 1").await.unwrap();
        assert!(matches!(
            toggled,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("(1 votes)")
        ));

        let raw = run_vote(&rt, "u1", "#raw vote").await.unwrap();
        assert!(matches!(
            raw,
            SkillOutcome::Reply(Reply::Json(val))
                if val["anon"] == true && val["voterCount"] == 1 && val.get("votes").is_none()
        ));
    }
}
