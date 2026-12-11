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
    vote_syntax: &'static str,
    vote_example: &'static str,
    option_range: &'static str,
}

static VOTE_TEXT: LocaleTable<VoteText> = LocaleTable {
    zh: &VoteText {
        none_active: "当前没有进行中的投票\n发起示例: /x vote 今晚吃啥 | 火锅 | 烧烤 | 麦当劳",
        none_active_start: "当前没有进行中的投票\n发起示例：/x vote 今晚吃啥 | 火锅 | 烧烤",
        close_btn: "🏁 结束投票",
        poll_header: "📊 投票: {topic} (共 {total} 票)",
        closed_header: "🏁 投票已结束: {topic} (共 {total} 票)",
        option_line: "\n{num}. {opt}\n   [{bar}] {count}票 ({pct}%)",
        footer_hint: "\n\n💡 投票：/x vote <序号> · 结束：/x vote close",
        create_syntax: "/x vote <主题> | <选项1> | <选项2>（支持 2~8 个选项）",
        create_example: "/x vote 今晚吃啥 | 火锅 | 烧烤 | 麦当劳",
        vote_syntax: "/x vote <编号> 或 /x vote <主题> | <选项1> | <选项2>",
        vote_example: "/x vote 1 · /x vote 今晚吃啥 | 火锅 | 烧烤",
        option_range: "选项编号需在 1~{max} 之间",
    },
    en: &VoteText {
        none_active: "No active poll right now\nStart one with: /x vote Dinner | Hotpot | BBQ | Tacos",
        none_active_start: "No active poll right now\nStart one with: /x vote Dinner | Hotpot | BBQ",
        close_btn: "🏁 Close Poll",
        poll_header: "📊 Poll: {topic} ({total} votes)",
        closed_header: "🏁 Poll Closed: {topic} ({total} votes)",
        option_line: "\n{num}. {opt}\n   [{bar}] {count} votes ({pct}%)",
        footer_hint: "\n\n💡 Vote: /x vote <number> · Close: /x vote close",
        create_syntax: "/x vote <topic> | <option1> | <option2> (2-8 options)",
        create_example: "/x vote Dinner | Ramen | Tacos | Pizza",
        vote_syntax: "/x vote <index> or /x vote <topic> | <option1> | <option2>",
        vote_example: "/x vote 1 · /x vote Dinner | Ramen | Tacos",
        option_range: "Option number must be between 1 and {max}",
    },
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct GroupPoll {
    #[serde(skip_serializing_if = "String::is_empty")]
    id: String,
    topic: String,
    options: Vec<String>,
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    votes: HashMap<String, usize>,
    #[serde(rename = "createdBy")]
    created_by: String,
    #[serde(rename = "createdAt")]
    created_at: String,
}

fn encode_poll_vote(poll_id: &str, idx: usize) -> String {
    if poll_id.is_empty() {
        idx.to_string()
    } else {
        format!("{poll_id}:{idx}")
    }
}

fn decode_poll_vote(raw: &str, expected_poll_id: &str) -> Option<usize> {
    if let Some((epoch, idx_str)) = raw.split_once(':') {
        if expected_poll_id.is_empty() || epoch != expected_poll_id {
            return None;
        }
        return idx_str.parse::<usize>().ok();
    }
    if !expected_poll_id.is_empty() {
        return None;
    }
    raw.parse::<usize>().ok()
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
        if let Some(voter_id) = voter
            && let Some(idx) = decode_poll_vote(&entry.value, &poll.id)
        {
            poll.votes.insert(voter_id.to_string(), idx);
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
    let mut total = 0usize;
    for &idx in poll.votes.values() {
        if let Some(slot) = counts.get_mut(idx) {
            *slot += 1;
            total += 1;
        }
    }

    let total_s = total.to_string();
    let header_tmpl = if closed {
        txt.closed_header
    } else {
        txt.poll_header
    };
    let mut out = i18n::render(header_tmpl, &[("topic", &poll.topic), ("total", &total_s)]);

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
        let _ = out.write_str(&i18n::render(
            txt.option_line,
            &[
                ("num", &num_s),
                ("opt", opt),
                ("bar", &b),
                ("count", &cnt_s),
                ("pct", &pct_s),
            ],
        ));
    }
    if !closed {
        out.push_str(txt.footer_hint);
    }
    out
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

    let Ok(choice) = trimmed.parse::<usize>() else {
        return Err(ctx.usage(txt.vote_syntax, txt.vote_example));
    };
    let Some(poll) = load_poll_with_votes(ctx, &scope)? else {
        return Err(DomainError::not_found(txt.none_active_start));
    };
    if choice == 0 || choice > poll.options.len() {
        let max_s = poll.options.len().to_string();
        return Err(ctx.bad_input(txt.option_range, &[("max", &max_s)]));
    }

    let exp = Some(ctx.now_unix.saturating_add(VOTE_TTL_SECS));
    ns.raw().set(
        &scope,
        &format!("ballot:{}", ctx.owner()),
        &encode_poll_vote(&poll.id, choice - 1),
        ctx.now_unix,
        exp,
    )?;
    let updated = load_poll_with_votes(ctx, &scope)?.unwrap_or(poll);
    ctx.reply_buttons(
        format_poll_result(ctx.locale, &updated, false),
        poll_buttons(txt, &updated),
    )
}
