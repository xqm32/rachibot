//! Ephemeral group poll (`vote`) persisted in `rb-store` `plugin_kv` (`ns = "vote"`, 24h TTL).

use std::collections::HashMap;
use std::fmt::Write as _;

use rb_core::i18n::{self, Locale};
use rb_core::media::truncate_chars;
use rb_core::time::format_utc_iso8601;
use rb_core::ui::bar;
use rb_core::{ActionButton, DomainError, ErrorKind, Result, Surface, locale_text};
use serde::{Deserialize, Serialize};

use crate::{SkillContext, SkillOutcome};

const VOTE_TTL_SECS: i64 = 24 * 3_600;

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if predicate requires &bool"
)]
const fn is_false(b: &bool) -> bool {
    !*b
}

locale_text!(VOTE_TEXT (VoteText) => {
    none_active: {
        zh: "当前没有进行中的投票\n发起示例：/x vote 今晚吃啥 | 火锅 | 烧烤 | 麦当劳（或换行分条）",
        en: "No active poll right now\nStart one with: /x vote Dinner | Hotpot | BBQ | Tacos (or one item per line)",
    },
    none_active_start: {
        zh: "当前没有进行中的投票\n发起示例：/x vote 今晚吃啥 | 火锅 | 烧烤",
        en: "No active poll right now\nStart one with: /x vote Dinner | Hotpot | BBQ",
    },
    refresh_btn: { zh: "🔄 刷新", en: "🔄 Refresh" },
    poll_header_single: {
        zh: "📊 投票: {topic}{badges} ({voters} 人参与)",
        en: "📊 Poll: {topic}{badges} ({voters} voters)",
    },
    poll_header_multi: {
        zh: "📊 投票: {topic}{badges} ({voters} 人 / {total} 票)",
        en: "📊 Poll: {topic}{badges} ({voters} voters / {total} votes)",
    },
    closed_header_single: {
        zh: "🏁 投票已结束: {topic}{badges} ({voters} 人参与)",
        en: "🏁 Poll Closed: {topic}{badges} ({voters} voters)",
    },
    closed_header_multi: {
        zh: "🏁 投票已结束: {topic}{badges} ({voters} 人 / {total} 票)",
        en: "🏁 Poll Closed: {topic}{badges} ({voters} voters / {total} votes)",
    },
    option_line: {
        zh: "\n{trophy}{num}. {opt}\n   [{bar}] {count}票 ({pct}%){voters}",
        en: "\n{trophy}{num}. {opt}\n   [{bar}] {count} votes ({pct}%){voters}",
    },
    footer_buttons: {
        zh: "\n\n💡 点击按钮投票（再点可撤票）· 撤票：/x vote 0 · 结束：/x vote close",
        en: "\n\n💡 Tap a button to vote (tap again to unvote) · Cancel: /x vote 0 · Close: /x vote close",
    },
    footer_http_single: {
        zh: "\n\n💡 投票：/x vote <序号>（0 撤票）· 结束：/x vote close",
        en: "\n\n💡 Vote: /x vote <num> (0 to cancel) · Close: /x vote close",
    },
    footer_http_multi: {
        zh: "\n\n💡 多选投票：/x vote 1 2（0 撤票）· 结束：/x vote close",
        en: "\n\n💡 Multi-vote: /x vote 1 2 (0 to cancel) · Close: /x vote close",
    },
    create_syntax: {
        zh: "/x vote <主题> | <选项1> | <选项2>（或第一行主题、后续每行一个选项，支持 2~8 个选项）",
        en: "/x vote <topic> | <option1> | <option2> (or multiline: topic first, 2-8 options below)",
    },
    create_example: {
        zh: "/x vote 今晚吃啥 | 火锅 | 烧烤 | 麦当劳",
        en: "/x vote Dinner | Ramen | Tacos | Pizza",
    },
    already_active: {
        zh: "当前已有进行中的投票「{topic}」\n💡 可先发 /x vote close 结束，或加 #force 强制开启新投票",
        en: "Active poll already running: \"{topic}\"\n💡 Close it first with /x vote close, or pass #force to replace it",
    },
    close_forbidden: {
        zh: "仅投票发起人可结束投票（如需强制结束请用 /x#force vote close）",
        en: "Only the poll creator can close this poll (use /x#force vote close to override)",
    },
    option_range: {
        zh: "选项编号需在 1~{max} 之间",
        en: "Option number must be between 1 and {max}",
    },
    single_choice_only: {
        zh: "当前投票为单选模式，只能选择 1 个选项",
        en: "This is a single-choice poll; choose only 1 option",
    },
    poll_expired: {
        zh: "该投票已结束或已被新投票替换",
        en: "This poll has expired or been replaced",
    },
    anon_badge: { zh: "🔒匿名", en: "🔒Anon" },
    multi_badge: { zh: "☑️多选", en: "☑️Multi" },
});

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
    #[serde(
        rename = "voterNames",
        default,
        skip_serializing_if = "HashMap::is_empty"
    )]
    voter_names: HashMap<String, String>,
    #[serde(rename = "createdBy")]
    created_by: String,
    #[serde(rename = "createdAt")]
    created_at: String,
}

impl GroupPoll {
    fn display_voter<'a>(&'a self, voter_id: &'a str) -> &'a str {
        if self.anon {
            ""
        } else {
            self.voter_names
                .get(voter_id)
                .map_or(voter_id, String::as_str)
        }
    }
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

fn poll_from_entries(entries: &[rb_store::PluginEntry]) -> Result<Option<GroupPoll>> {
    let Some(meta_raw) = entries
        .iter()
        .find(|e| e.key == "meta" || e.key == "_meta")
        .map(|e| &e.value)
    else {
        return Ok(None);
    };
    let mut poll: GroupPoll = serde_json::from_str(meta_raw)
        .map_err(|e| DomainError::unavailable(format!("decode poll meta: {e}")))?;

    for entry in entries {
        if let Some(voter_id) = entry.key.strip_prefix("name:") {
            let trimmed = entry.value.trim();
            if !poll.anon && !trimmed.is_empty() {
                poll.voter_names
                    .insert(voter_id.to_string(), trimmed.to_string());
            }
            continue;
        }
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
    if poll.anon {
        poll.voter_names.clear();
    }
    Ok(Some(poll))
}

fn meta_poll_from_tx(tx: &rb_store::ScopeTx<'_, '_>) -> Result<Option<GroupPoll>> {
    let meta_raw = match tx.get("meta")? {
        Some(v) => Some(v),
        None => tx.get("_meta")?,
    };
    let Some(meta_raw) = meta_raw else {
        return Ok(None);
    };
    let poll: GroupPoll = serde_json::from_str(&meta_raw)
        .map_err(|e| DomainError::unavailable(format!("decode poll meta: {e}")))?;
    Ok(Some(poll))
}

async fn load_poll_with_votes(ctx: SkillContext<'_>, scope: &str) -> Result<Option<GroupPoll>> {
    let scope_owned = scope.to_string();
    let now = ctx.now_unix;
    let entries = ctx
        .db()
        .read(move |db| {
            db.namespace::<GroupPoll>("vote")
                .raw()
                .list_scope(&scope_owned, now)
        })
        .await?;
    poll_from_entries(&entries)
}

fn parse_poll_spec(raw: &str) -> Option<(String, Vec<String>)> {
    if raw.contains('|') || raw.contains('｜') {
        let normalized = raw.replace('｜', "|");
        let mut parts = normalized.split('|');
        let topic = parts.next().unwrap_or("").trim().to_string();
        let options: Vec<String> = parts
            .map(|p| p.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        return Some((topic, options));
    }
    if raw.contains('\n') {
        let mut lines = raw.lines().map(str::trim).filter(|s| !s.is_empty());
        let topic = lines.next().unwrap_or("").to_string();
        let options: Vec<String> = lines.map(ToString::to_string).collect();
        return Some((topic, options));
    }
    None
}

fn poll_buttons(txt: &VoteText, poll: &GroupPoll) -> Vec<Vec<ActionButton>> {
    let id8 = poll.id.get(..8).unwrap_or(&poll.id);
    let items: Vec<ActionButton> = poll
        .options
        .iter()
        .enumerate()
        .map(|(i, opt)| ActionButton {
            label: format!("{}. {}", i + 1, truncate_chars(opt, 14)),
            data: if id8.is_empty() {
                format!("v:{}", i + 1)
            } else {
                format!("v:{id8}:{}", i + 1)
            },
        })
        .collect();
    let mut rows = rb_core::ui::pack_button_rows(items, 2);
    rows.push(vec![ActionButton {
        label: txt.refresh_btn.to_string(),
        data: if id8.is_empty() {
            "v:status".to_string()
        } else {
            format!("v:{id8}:status")
        },
    }]);
    rows
}

#[allow(clippy::cast_precision_loss, reason = "poll vote percentage display")]
fn format_poll_result(
    loc: Locale,
    poll: &GroupPoll,
    closed: bool,
    show_detail: bool,
    surface: Surface,
) -> String {
    let txt = VOTE_TEXT.get(loc);
    let mut counts = vec![0usize; poll.options.len()];
    let mut voters_per_opt: Vec<Vec<&str>> = vec![Vec::new(); poll.options.len()];
    let mut total = 0usize;
    for (voter, choices) in &poll.votes {
        for &idx in choices {
            if let Some(slot) = counts.get_mut(idx) {
                *slot += 1;
                total += 1;
                if show_detail && !poll.anon {
                    voters_per_opt[idx].push(poll.display_voter(voter));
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

    let voters_s = poll.votes.len().to_string();
    let total_s = total.to_string();
    let header_tmpl = match (closed, poll.multi) {
        (true, true) => txt.closed_header_multi,
        (true, false) => txt.closed_header_single,
        (false, true) => txt.poll_header_multi,
        (false, false) => txt.poll_header_single,
    };
    let mut out = i18n::render(
        header_tmpl,
        &[
            ("topic", &poll.topic),
            ("badges", &badges),
            ("voters", &voters_s),
            ("total", &total_s),
        ],
    );

    let max_votes = counts.iter().copied().max().unwrap_or(0);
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
        let trophy = if closed && max_votes > 0 && c == max_votes {
            "🏆 "
        } else {
            ""
        };
        let voters_str = if show_detail && !poll.anon && !voters_per_opt[i].is_empty() {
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
                ("trophy", trophy),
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
        let footer = if surface.supports_buttons() {
            txt.footer_buttons
        } else if poll.multi {
            txt.footer_http_multi
        } else {
            txt.footer_http_single
        };
        out.push_str(footer);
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

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&VOTE_TEXT);
    let scope = ctx.group_scope();
    let trimmed = ctx.arg().trim();
    let lower = trimmed.to_ascii_lowercase();
    let show_detail = ctx.has_tag("detail");
    let surface = ctx.surface();
    let now = ctx.now_unix;
    let owner = ctx.owner().to_string();

    let expected_pid = ctx.tag("pid").map(str::to_string);
    if trimmed.is_empty() || lower == "status" {
        let Some(poll) = load_poll_with_votes(ctx, &scope).await? else {
            return ctx.reply(txt.none_active);
        };
        if let Some(ref pid) = expected_pid
            && !poll.id.starts_with(pid.as_str())
        {
            return Err(DomainError::not_found(txt.poll_expired));
        }
        if ctx.has_tag("raw") {
            return ctx.reply_json(poll_raw_json(&poll)?);
        }
        return ctx.reply_buttons(
            format_poll_result(ctx.locale, &poll, false, show_detail, surface),
            poll_buttons(txt, &poll),
        );
    }

    let admin_check = ctx.require_admin_if_configured();
    if matches!(lower.as_str(), "close" | "clear" | "end") {
        let force = ctx.has_tag("force");
        let poll = ctx
            .db()
            .write(move |db| {
                db.namespace::<GroupPoll>("vote")
                    .raw()
                    .with_scope_tx(&scope, now, |tx| {
                        let entries = tx.list_scope()?;
                        let Some(poll) = poll_from_entries(&entries)? else {
                            return Err(DomainError::not_found(txt.none_active_start));
                        };
                        if !poll.created_by.is_empty() && poll.created_by != owner {
                            if !force {
                                return Err(DomainError::new(
                                    ErrorKind::Forbidden,
                                    txt.close_forbidden,
                                ));
                            }
                            admin_check?;
                        }
                        tx.delete_scope()?;
                        Ok(poll)
                    })
            })
            .await?;
        return ctx.reply(format_poll_result(
            ctx.locale,
            &poll,
            true,
            show_detail,
            surface,
        ));
    }

    if let Some((topic, options)) = parse_poll_spec(trimmed) {
        if topic.is_empty() || !(2..=8).contains(&options.len()) {
            return Err(ctx.usage(txt.create_syntax, txt.create_example));
        }
        let topic = truncate_chars(&topic, 160).to_string();
        let options: Vec<String> = options
            .into_iter()
            .map(|opt| truncate_chars(&opt, 100).to_string())
            .collect();
        let force = ctx.has_tag("force");
        let anon = ctx.has_tag("anon");
        let multi = ctx.has_tag("multi");
        let exp = Some(now.saturating_add(VOTE_TTL_SECS));
        let poll = ctx
            .db()
            .write(move |db| {
                db.namespace::<GroupPoll>("vote")
                    .raw()
                    .with_scope_tx(&scope, now, |tx| {
                        if let Some(existing) = meta_poll_from_tx(tx)? {
                            if !force {
                                return Err(DomainError::bad_input(i18n::render(
                                    txt.already_active,
                                    &[("topic", &existing.topic)],
                                )));
                            }
                            if !existing.created_by.is_empty() && existing.created_by != owner {
                                admin_check?;
                            }
                        }
                        let poll = GroupPoll {
                            id: rb_core::media::uuid_v4(),
                            topic,
                            options,
                            anon,
                            multi,
                            votes: HashMap::new(),
                            voter_names: HashMap::new(),
                            created_by: owner,
                            created_at: format_utc_iso8601(now),
                        };
                        let encoded = serde_json::to_string(&poll)
                            .map_err(|e| DomainError::internal(format!("encode poll json: {e}")))?;
                        tx.delete_scope()?;
                        tx.set("meta", &encoded, exp)?;
                        Ok(poll)
                    })
            })
            .await?;
        return ctx.reply_buttons(
            format_poll_result(ctx.locale, &poll, false, show_detail, surface),
            poll_buttons(txt, &poll),
        );
    }

    let ballot_key = format!("ballot:{owner}");
    let name_key = format!("name:{owner}");
    if matches!(lower.as_str(), "0" | "cancel" | "unvote") {
        let updated = ctx
            .db()
            .write(move |db| {
                db.namespace::<GroupPoll>("vote")
                    .raw()
                    .with_scope_tx(&scope, now, |tx| {
                        let entries = tx.list_scope()?;
                        let Some(mut poll) = poll_from_entries(&entries)? else {
                            return Err(DomainError::not_found(txt.none_active_start));
                        };
                        let _ = tx.delete(&ballot_key)?;
                        let _ = tx.delete(&name_key)?;
                        poll.votes.remove(&owner);
                        poll.voter_names.remove(&owner);
                        Ok(poll)
                    })
            })
            .await?;
        return ctx.reply_buttons(
            format_poll_result(ctx.locale, &updated, false, show_detail, surface),
            poll_buttons(txt, &updated),
        );
    }

    let mut picks: Vec<usize> = match trimmed
        .split_whitespace()
        .map(str::parse::<usize>)
        .collect::<std::result::Result<Vec<_>, _>>()
    {
        Ok(v) if !v.is_empty() => v,
        _ => return Ok(SkillOutcome::Pass),
    };
    picks.sort_unstable();
    picks.dedup();

    let exp = Some(now.saturating_add(VOTE_TTL_SECS));
    let sender_label = ctx.sender_label().trim().to_string();
    let updated = ctx
        .db()
        .write(move |db| {
            db.namespace::<GroupPoll>("vote")
                .raw()
                .with_scope_tx(&scope, now, |tx| {
                    let entries = tx.list_scope()?;
                    let Some(mut poll) = poll_from_entries(&entries)? else {
                        return Err(DomainError::not_found(txt.none_active_start));
                    };
                    if let Some(ref pid) = expected_pid
                        && !poll.id.starts_with(pid.as_str())
                    {
                        return Err(DomainError::not_found(txt.poll_expired));
                    }
                    if !poll.multi && picks.len() > 1 {
                        return Err(DomainError::bad_input(txt.single_choice_only));
                    }
                    let max_s = poll.options.len().to_string();
                    for &choice in &picks {
                        if choice == 0 || choice > poll.options.len() {
                            return Err(DomainError::bad_input(i18n::render(
                                txt.option_range,
                                &[("max", &max_s)],
                            )));
                        }
                    }

                    let next_choices = if poll.multi {
                        let mut current = poll.votes.get(&owner).cloned().unwrap_or_default();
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
                        let zero_idx = picks[0] - 1;
                        let current = poll.votes.get(&owner).map_or(&[][..], Vec::as_slice);
                        if current == [zero_idx] {
                            Vec::new()
                        } else {
                            vec![zero_idx]
                        }
                    };

                    if next_choices.is_empty() {
                        let _ = tx.delete(&ballot_key)?;
                        let _ = tx.delete(&name_key)?;
                        poll.votes.remove(&owner);
                        poll.voter_names.remove(&owner);
                    } else {
                        tx.set(&ballot_key, &encode_poll_vote(&poll.id, &next_choices), exp)?;
                        poll.votes.insert(owner.clone(), next_choices);
                        if !poll.anon && !sender_label.is_empty() {
                            tx.set(&name_key, &sender_label, exp)?;
                            poll.voter_names.insert(owner, sender_label);
                        }
                    }
                    Ok(poll)
                })
        })
        .await?;
    ctx.reply_buttons(
        format_poll_result(ctx.locale, &updated, false, show_detail, surface),
        poll_buttons(txt, &updated),
    )
}

#[cfg(test)]
mod tests {
    use rb_core::dsl::parse;
    use rb_core::{Reply, Request};

    use super::*;
    use crate::dispatch_message;
    use rb_infra::Runtime;
    use rb_store::UserPref;

    async fn run_vote(rt: &Runtime, qq: &str, msg: &str) -> Result<SkillOutcome> {
        let inv = parse(Request {
            qq: qq.to_string(),
            group: "g1".to_string(),
            msg: msg.to_string(),
            ..Default::default()
        })
        .unwrap();
        let pref = UserPref::default();
        dispatch_message(rt, &inv, &pref, &inv.msg, Locale::En, 1_700_000_000).await
    }

    #[tokio::test]
    async fn vote_supports_multi_anon_raw_and_english_pass() {
        let rt = crate::context::test_rt();

        assert_eq!(
            run_vote(&rt, "u1", "vote counting algorithm")
                .await
                .unwrap(),
            SkillOutcome::Pass
        );

        let created = run_vote(&rt, "u1", "#multi#anon vote Stack | Rust | Go | TS")
            .await
            .unwrap();
        match &created {
            SkillOutcome::Reply(Reply::Text { text, buttons, .. }) => {
                assert!(text.contains("🔒Anon") && text.contains("☑️Multi"));
                // Public close button must not be exposed on inline keyboard.
                assert!(!buttons.iter().flatten().any(|b| b.data == "v:close"));
                assert!(
                    buttons
                        .iter()
                        .flatten()
                        .any(|b| b.data.ends_with(":status"))
                );
            }
            other => panic!("unexpected {other:?}"),
        }

        let stale_err = run_vote(&rt, "u2", "#pid:deadbeef vote 1")
            .await
            .unwrap_err();
        assert_eq!(stale_err.kind(), ErrorKind::NotFound);

        // Overwriting an active poll without #force is blocked.
        let overwrite_err = run_vote(&rt, "u2", "vote Another | A | B")
            .await
            .unwrap_err();
        assert!(overwrite_err.user_message().contains("Active poll already"));

        let voted = run_vote(&rt, "u2", "vote 1 2").await.unwrap();
        assert!(matches!(
            voted,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("(1 voters / 2 votes)") && !text.contains("u2")
        ));

        // Multi-choice toggle removes choice 1 when voted again.
        let toggled = run_vote(&rt, "u2", "vote 1").await.unwrap();
        assert!(matches!(
            toggled,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("(1 voters / 1 votes)")
        ));

        let raw = run_vote(&rt, "u1", "#raw vote").await.unwrap();
        assert!(matches!(
            raw,
            SkillOutcome::Reply(Reply::Json(val))
                if val["anon"] == true && val["voterCount"] == 1 && val.get("votes").is_none()
        ));

        // Non-creator cannot close without #force.
        let close_err = run_vote(&rt, "u2", "vote close").await.unwrap_err();
        assert!(close_err.user_message().contains("creator"));

        // Creator close highlights winning option with 🏆.
        let closed = run_vote(&rt, "u1", "vote close").await.unwrap();
        assert!(matches!(
            closed,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("🏆 2. Go")
        ));
    }

    #[tokio::test]
    async fn vote_multiline_single_toggle_unvote_and_detail_flag_work() {
        let rt = crate::context::test_rt();

        let created = run_vote(&rt, "u1", "vote Lunch?\nRamen\nSushi\nTacos")
            .await
            .unwrap();
        assert!(matches!(
            created,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("Lunch?") && text.contains("1. Ramen")
        ));

        let voted = run_vote(&rt, "u2", "vote 2").await.unwrap();
        assert!(matches!(
            voted,
            SkillOutcome::Reply(Reply::Text { text, .. })
                if text.contains("(1 voters)") && !text.contains("u2")
        ));

        // `#detail` explicitly shows voter IDs on non-anon poll.
        let detail = run_vote(&rt, "u1", "#detail vote").await.unwrap();
        assert!(matches!(
            detail,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("u2")
        ));

        // Voting same single-choice option withdraws vote; voting 0 also withdraws.
        let toggled_off = run_vote(&rt, "u2", "vote 2").await.unwrap();
        assert!(matches!(
            toggled_off,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("(0 voters)")
        ));

        run_vote(&rt, "u2", "vote 1").await.unwrap();
        let canceled = run_vote(&rt, "u2", "vote 0").await.unwrap();
        assert!(matches!(
            canceled,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("(0 voters)")
        ));

        // `#force` replaces or closes even when called by another user when ADMIN_USER_IDS is unset.
        let forced = run_vote(&rt, "u3", "#force vote New?\nA\nB").await.unwrap();
        assert!(matches!(
            forced,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("New?")
        ));
    }

    #[tokio::test]
    async fn vote_tracks_display_names_and_redacts_in_anon_polls() {
        let rt = crate::context::test_rt();
        let pref = UserPref::default();
        run_vote(&rt, "u1", "vote Drink?\nCoffee\nTea")
            .await
            .unwrap();
        let mut inv = parse(Request {
            qq: "u2".to_string(),
            user_name: "Alice".to_string(),
            group: "g1".to_string(),
            msg: "vote 1".to_string(),
            ..Default::default()
        })
        .unwrap();
        dispatch_message(&rt, &inv, &pref, &inv.msg, Locale::En, 1_700_000_010)
            .await
            .unwrap();

        let detail = run_vote(&rt, "u1", "#detail vote").await.unwrap();
        assert!(matches!(
            detail,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("Alice")
        ));

        inv.msg = "vote 0".to_string();
        dispatch_message(&rt, &inv, &pref, &inv.msg, Locale::En, 1_700_000_020)
            .await
            .unwrap();
        let detail_after = run_vote(&rt, "u1", "#detail vote").await.unwrap();
        assert!(matches!(
            detail_after,
            SkillOutcome::Reply(Reply::Text { text, .. }) if !text.contains("Alice")
        ));

        run_vote(&rt, "u1", "#anon#force vote Secret?\nYes\nNo")
            .await
            .unwrap();
        inv.msg = "vote 1".to_string();
        dispatch_message(&rt, &inv, &pref, &inv.msg, Locale::En, 1_700_000_030)
            .await
            .unwrap();
        let anon_detail = run_vote(&rt, "u1", "#detail vote").await.unwrap();
        assert!(matches!(
            anon_detail,
            SkillOutcome::Reply(Reply::Text { text, .. }) if !text.contains("Alice")
        ));
        let anon_raw = run_vote(&rt, "u1", "#raw vote").await.unwrap();
        assert!(matches!(
            anon_raw,
            SkillOutcome::Reply(Reply::Json(val)) if val.get("voterNames").is_none()
        ));
    }

    #[tokio::test]
    async fn vote_force_requires_admin_when_configured_for_other_users_polls() {
        let mut cfg = rb_infra::config::Config::default();
        cfg.server.admin_user_ids = vec!["admin1".to_string()];
        let rt = Runtime::with_http(
            cfg,
            rb_store::Db::open_in_memory().unwrap(),
            rb_infra::test_support::shared_http().unwrap(),
        );

        run_vote(&rt, "u1", "vote First?\nA\nB").await.unwrap();

        let close_denied = run_vote(&rt, "u2", "#force vote close").await.unwrap_err();
        assert_eq!(close_denied.kind(), rb_core::ErrorKind::Forbidden);

        let replace_denied = run_vote(&rt, "u2", "#force vote Hijack?\nC\nD")
            .await
            .unwrap_err();
        assert_eq!(replace_denied.kind(), rb_core::ErrorKind::Forbidden);

        // Creator can still #force-replace their own poll, and admin1 can #force-close anyone's.
        run_vote(&rt, "u1", "#force vote Updated?\nA\nB")
            .await
            .unwrap();
        let admin_closed = run_vote(&rt, "admin1", "#force vote close").await.unwrap();
        assert!(matches!(
            admin_closed,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("Updated?")
        ));
    }

    #[tokio::test]
    async fn vote_consecutive_polls_have_distinct_button_id_prefixes() {
        let rt = Runtime::with_http(
            rb_infra::config::Config::default(),
            rb_store::Db::open_in_memory().unwrap(),
            rb_infra::test_support::shared_http().unwrap(),
        );

        let first = run_vote(&rt, "u1", "vote Poll One?\nA\nB").await.unwrap();
        let first_data = match first {
            SkillOutcome::Reply(Reply::Text { buttons, .. }) => buttons[0][0].data.clone(),
            other => panic!("unexpected first reply: {other:?}"),
        };
        let second = run_vote(&rt, "u1", "#force vote Poll Two?\nC\nD")
            .await
            .unwrap();
        let second_data = match second {
            SkillOutcome::Reply(Reply::Text { buttons, .. }) => buttons[0][0].data.clone(),
            other => panic!("unexpected second reply: {other:?}"),
        };
        assert_ne!(first_data, second_data);
    }
}
