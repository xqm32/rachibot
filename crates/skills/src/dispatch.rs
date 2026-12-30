//! Stage-1 command/pattern and Stage-2 tag dispatch for compiled [`SkillId`]s.

use rb_core::dsl::Invocation;
use rb_core::i18n::Locale;
use rb_core::media::split_first_word;
use rb_core::{DomainError, ErrorKind, Result, locale_text};
use tracing::Instrument as _;

use crate::context::{SkillContext, SkillOutcome, TriggerKind};
use crate::registry::SkillId;
use crate::{dev, market};
use rb_infra::Runtime;

locale_text!(CALLBACK_TEXT (CallbackText) => {
    not_owner: {
        zh: "只能操作你自己的待办按钮",
        en: "You can only use your own Todo action buttons",
    },
});

fn is_valid_token(s: &str) -> bool {
    !s.is_empty()
        && !s
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

/// Closed typed action decoded from an interactive button callback payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackAction {
    VoteCast {
        poll_id: Option<String>,
        option: usize,
    },
    VoteStatus {
        poll_id: Option<String>,
    },
    TodoComplete {
        group_mode: bool,
        id: i64,
        owner: Option<String>,
    },
    TodoList {
        group_mode: bool,
        owner: Option<String>,
    },
    LogPresign {
        batch: Option<String>,
        index: usize,
    },
    HistoryRollback {
        target: String,
        version: i64,
    },
    HistoryRollbackById {
        target: String,
        rev_id: i64,
    },
}

impl CallbackAction {
    /// Returns `true` for follow-up callbacks that deliver a separate message rather than editing in-place.
    #[must_use]
    pub const fn is_followup(&self) -> bool {
        matches!(self, Self::LogPresign { .. })
    }

    /// Validates button ownership (for personal Todo lists) and lowers the action into its safe
    /// command string, returning `Ok(None)` for `TodoComplete` (handled directly by [`complete_todo_callback`]).
    /// Server-side admin gating for `HistoryRollback` / `HistoryRollbackById` is enforced by `history`.
    pub fn into_verified_command(self, qq: &str, loc: Locale) -> Result<Option<String>> {
        match self {
            Self::VoteCast { poll_id, option } => Ok(Some(match poll_id {
                Some(id) => format!("#pid:{id} vote {option}"),
                None => format!("vote {option}"),
            })),
            Self::VoteStatus { poll_id } => Ok(Some(match poll_id {
                Some(id) => format!("#pid:{id} vote status"),
                None => "vote status".to_string(),
            })),
            Self::TodoList { group_mode, owner } => {
                if !group_mode
                    && let Some(o) = owner.as_deref()
                    && o != qq
                {
                    return Err(DomainError::i18n(ErrorKind::Forbidden, |l| {
                        CALLBACK_TEXT.get(l).not_owner
                    })
                    .with_locale(loc));
                }
                Ok(Some(if group_mode {
                    "todo group".to_string()
                } else {
                    "todo".to_string()
                }))
            }
            Self::LogPresign { batch, index } => Ok(Some(match batch {
                Some(token) => format!("#batch:{token} log {index}"),
                None => format!("log {index}"),
            })),
            Self::HistoryRollback { target, version } => {
                Ok(Some(format!("history {target} rollback {version}")))
            }
            Self::HistoryRollbackById { target, rev_id } => {
                Ok(Some(format!("history {target} rollback-id {rev_id}")))
            }
            Self::TodoComplete { .. } => Ok(None),
        }
    }
}

/// Returns `true` when `word` matches a registered Stage-1 command or Stage-2 tag.
pub fn is_known_command(word: &str) -> bool {
    SkillId::from_trigger(word).is_some() || SkillId::from_tag(word).is_some()
}

/// Decodes interactive button callback payloads into a typed [`CallbackAction`].
pub fn decode_callback_action(data: &str) -> Option<CallbackAction> {
    if let Some(arg) = data.strip_prefix("v:") {
        if let Some((pid, rest)) = arg.split_once(':') {
            if !is_valid_token(pid) || pid.len() > 16 {
                return None;
            }
            if rest == "status" {
                return Some(CallbackAction::VoteStatus {
                    poll_id: Some(pid.to_string()),
                });
            }
            let option = rest.parse::<usize>().ok().filter(|&n| n >= 1)?;
            return Some(CallbackAction::VoteCast {
                poll_id: Some(pid.to_string()),
                option,
            });
        }
        if arg == "status" {
            return Some(CallbackAction::VoteStatus { poll_id: None });
        }
        let option = arg.parse::<usize>().ok().filter(|&n| n >= 1)?;
        return Some(CallbackAction::VoteCast {
            poll_id: None,
            option,
        });
    }
    if let Some(rest) = data.strip_prefix("t:") {
        if rest == "ls" {
            return Some(CallbackAction::TodoList {
                group_mode: false,
                owner: None,
            });
        }
        if let Some(owner) = rest.strip_prefix("ls:") {
            return is_valid_token(owner).then(|| CallbackAction::TodoList {
                group_mode: false,
                owner: Some(owner.to_string()),
            });
        }
        let (id_str, owner) = rest.strip_prefix("d:")?.split_once(':')?;
        let id = id_str.parse::<i64>().ok().filter(|&n| n > 0)?;
        return is_valid_token(owner).then(|| CallbackAction::TodoComplete {
            group_mode: false,
            id,
            owner: Some(owner.to_string()),
        });
    }
    if let Some(rest) = data.strip_prefix("tg:") {
        if rest == "ls" {
            return Some(CallbackAction::TodoList {
                group_mode: true,
                owner: None,
            });
        }
        let id = rest
            .strip_prefix("d:")?
            .parse::<i64>()
            .ok()
            .filter(|&n| n > 0)?;
        return Some(CallbackAction::TodoComplete {
            group_mode: true,
            id,
            owner: None,
        });
    }
    if let Some(rest) = data.strip_prefix("log:") {
        if let Some((batch, idx_str)) = rest.split_once(':') {
            if !is_valid_token(batch) || batch.len() > 16 {
                return None;
            }
            let index = idx_str.parse::<usize>().ok().filter(|&n| n >= 1)?;
            return Some(CallbackAction::LogPresign {
                batch: Some(batch.to_string()),
                index,
            });
        }
        let index = rest.parse::<usize>().ok().filter(|&n| n >= 1)?;
        return Some(CallbackAction::LogPresign { batch: None, index });
    }
    if let Some(rest) = data.strip_prefix("hri:") {
        let (id_str, raw_key) = rest.split_once(':')?;
        let rev_id = id_str.parse::<i64>().ok().filter(|&v| v > 0)?;
        if !is_valid_token(raw_key) {
            return None;
        }
        return Some(CallbackAction::HistoryRollbackById {
            target: raw_key.to_string(),
            rev_id,
        });
    }
    if let Some(rest) = data.strip_prefix("hr:") {
        let (ver_str, raw_key) = rest.split_once(':')?;
        let version = ver_str.parse::<i64>().ok().filter(|&v| v > 0)?;
        if !is_valid_token(raw_key) {
            return None;
        }
        return Some(CallbackAction::HistoryRollback {
            target: raw_key.to_string(),
            version,
        });
    }
    None
}

/// Resolves a Stage-1 command trigger by first word without allocating or touching I/O.
pub fn lookup_trigger_for_message(msg: &str) -> Option<(SkillId, &str, &str)> {
    let (first, arg) = split_first_word(msg);
    if first.is_empty() {
        return None;
    }
    SkillId::from_trigger(first).map(|id| (id, first, arg))
}

fn should_skip_in_conversation(skill: SkillId, word: &str, inv: &Invocation) -> bool {
    inv.conversational
        && (skill.explicit_only() || (skill == SkillId::Todo && word.eq_ignore_ascii_case("td")))
}

fn extract_skill_flags(arg: &str, allowed: &[&str]) -> Option<(rb_core::dsl::TagSet, String)> {
    if allowed.is_empty() || !arg.contains('#') {
        return None;
    }
    let mut builder = rb_core::dsl::TagSetBuilder::new();
    let mut matched = false;
    let mut out_lines = Vec::new();
    for line in arg.split('\n') {
        let mut kept = Vec::new();
        for tok in line.split_whitespace() {
            if let Some(after_hash) = tok.strip_prefix('#')
                && !after_hash.is_empty()
                && after_hash.split('#').all(|seg| {
                    let key = seg.split_once(':').map_or(seg, |(k, _)| k);
                    !key.is_empty() && allowed.iter().any(|f| f.eq_ignore_ascii_case(key))
                })
            {
                for seg in after_hash.split('#') {
                    if let Some((k, v)) = seg.split_once(':') {
                        builder.add_label(k.to_ascii_lowercase(), v);
                    } else {
                        builder.add_bare(seg.to_ascii_lowercase());
                    }
                }
                matched = true;
                continue;
            }
            kept.push(tok);
        }
        out_lines.push(kept.join(" "));
    }
    matched.then(|| (builder.build(), out_lines.join("\n")))
}

async fn run_skill(skill: SkillId, ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let rt = ctx.rt;
    let span = tracing::info_span!("skill.run", skill = skill.name());
    let res = Box::pin(skill.run(ctx)).instrument(span).await;
    if matches!(res, Ok(SkillOutcome::Reply(_) | SkillOutcome::Prompt(_))) {
        rt.telemetry.record_skill(skill.name());
    }
    res
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal skill dispatch helper threads request and locale context"
)]
async fn run_skill_with_flags(
    skill: SkillId,
    rt: &Runtime,
    inv: &Invocation,
    pref: &rb_store::UserPref,
    word: &str,
    arg: &str,
    locale: Locale,
    now_unix: i64,
) -> Result<SkillOutcome> {
    if let Some((extra_tags, cleaned_arg)) = extract_skill_flags(arg, skill.flags()) {
        if let Some(max) = skill.max_args()
            && cleaned_arg.split_whitespace().count() > max
        {
            return Ok(SkillOutcome::Pass);
        }
        let eff_locale = if extra_tags.has("en") {
            Locale::En
        } else if extra_tags.has("zh") {
            Locale::Zh
        } else {
            locale
        };
        let mut eff_inv = inv.clone();
        eff_inv.tags = eff_inv.tags.merge(&extra_tags);
        run_skill(
            skill,
            SkillContext {
                rt,
                inv: &eff_inv,
                pref,
                trigger: TriggerKind::Command {
                    word,
                    arg: &cleaned_arg,
                },
                locale: eff_locale,
                now_unix,
            },
        )
        .await
    } else {
        if let Some(max) = skill.max_args()
            && arg.split_whitespace().count() > max
        {
            return Ok(SkillOutcome::Pass);
        }
        run_skill(
            skill,
            SkillContext {
                rt,
                inv,
                pref,
                trigger: TriggerKind::Command { word, arg },
                locale,
                now_unix,
            },
        )
        .await
    }
}

async fn dispatch_pattern_skills(ctx: SkillContext<'_>, msg: &str) -> Result<SkillOutcome> {
    if let Some(quotes) = market::quotes::parse_market_query(msg) {
        let rt = ctx.rt;
        let res = market::quotes::run_quotes(ctx, &quotes).await;
        if matches!(res, Ok(SkillOutcome::Reply(_) | SkillOutcome::Prompt(_))) {
            rt.telemetry.record_skill("quotes");
        }
        return res;
    }
    if let Some(fx_q) = market::fx::parse_fx_query(msg) {
        let rt = ctx.rt;
        let res = market::fx::run_fx(ctx, &fx_q).await;
        if matches!(res, Ok(SkillOutcome::Reply(_) | SkillOutcome::Prompt(_))) {
            rt.telemetry.record_skill("fx");
        }
        return res;
    }
    let trimmed = msg.trim();
    if !ctx.inv.conversational
        && !ctx.inv.context.enabled()
        && ctx.inv.ref_text.trim().is_empty()
        && ctx.inv.attachment.is_none()
        && dev::registry::is_http_cat_code(trimmed)
    {
        ctx.rt.telemetry.record_skill("http_cat");
        return ctx.reply(dev::registry::http_cat_url(trimmed));
    }
    Ok(SkillOutcome::Pass)
}

/// Dispatches a Stage-1 command message (`first_word rest`), then pattern-based fallbacks when no
/// model route is specified, returning [`SkillOutcome::Pass`] when unclaimed.
pub async fn dispatch_message(
    rt: &Runtime,
    inv: &Invocation,
    pref: &rb_store::UserPref,
    msg: &str,
    locale: Locale,
    now_unix: i64,
) -> Result<SkillOutcome> {
    if let Some((skill, word, arg)) = lookup_trigger_for_message(msg) {
        if should_skip_in_conversation(skill, word, inv) {
            return Ok(SkillOutcome::Pass);
        }
        return run_skill_with_flags(skill, rt, inv, pref, word, arg, locale, now_unix).await;
    }
    if inv.name.is_empty() {
        let ctx = SkillContext {
            rt,
            inv,
            pref,
            trigger: TriggerKind::Command { word: "", arg: msg },
            locale,
            now_unix,
        };
        return dispatch_pattern_skills(ctx, msg).await;
    }
    Ok(SkillOutcome::Pass)
}

/// Executes a Stage-2 enricher tag (e.g., `"links"`), returning [`SkillOutcome::Pass`] if unregistered.
async fn dispatch_tag(
    tag: &str,
    rt: &Runtime,
    inv: &Invocation,
    pref: &rb_store::UserPref,
    msg: &str,
    locale: Locale,
    now_unix: i64,
) -> Result<SkillOutcome> {
    let Some(skill) = SkillId::from_tag(tag) else {
        return Ok(SkillOutcome::Pass);
    };
    run_skill(
        skill,
        SkillContext {
            rt,
            inv,
            pref,
            trigger: TriggerKind::Tag {
                name: tag,
                arg: msg,
            },
            locale,
            now_unix,
        },
    )
    .await
}

/// Unified Extension Host hook running Stage-1 commands/patterns and concurrent Stage-2 `#tag` enrichers.
pub async fn intercept_turn(
    rt: &Runtime,
    inv: &Invocation,
    pref: &rb_store::UserPref,
    locale: Locale,
    now_unix: i64,
) -> Result<SkillOutcome> {
    let mut patch = crate::PromptPatch::default();
    let (stage1, stage1_skill) = if inv.name.is_empty() {
        let s1 = dispatch_message(rt, inv, pref, &inv.msg, locale, now_unix).await?;
        let executed = if matches!(s1, SkillOutcome::Pass) {
            None
        } else {
            lookup_trigger_for_message(&inv.msg).map(|(s, ..)| s)
        };
        (s1, executed)
    } else if let Some((skill, word, arg)) = lookup_trigger_for_message(&inv.msg)
        && skill.supports_prefixed_model()
        && !should_skip_in_conversation(skill, word, inv)
    {
        let s1 = run_skill_with_flags(skill, rt, inv, pref, word, arg, locale, now_unix).await?;
        let executed = (!matches!(s1, SkillOutcome::Pass)).then_some(skill);
        (s1, executed)
    } else {
        (SkillOutcome::Pass, None)
    };
    match stage1 {
        SkillOutcome::Reply(reply) => return Ok(SkillOutcome::Reply(reply)),
        SkillOutcome::Prompt(p) => patch.merge(*p),
        SkillOutcome::Pass => {}
    }

    let base_msg = patch
        .msg_override
        .as_deref()
        .unwrap_or(&inv.msg)
        .to_string();
    let mut seen_skills = Vec::<SkillId>::new();
    if let Some(s) = stage1_skill {
        seen_skills.push(s);
    }
    let matched_tags: Vec<&str> = inv
        .tags
        .keys()
        .filter(|tag| {
            let Some(skill) = SkillId::from_tag(tag) else {
                return false;
            };
            if seen_skills.contains(&skill) {
                return false;
            }
            seen_skills.push(skill);
            true
        })
        .collect();
    match matched_tags.as_slice() {
        [] => {}
        [single] => match dispatch_tag(single, rt, inv, pref, &base_msg, locale, now_unix).await? {
            SkillOutcome::Reply(reply) => return Ok(SkillOutcome::Reply(reply)),
            SkillOutcome::Prompt(p) => patch.merge(*p),
            SkillOutcome::Pass => {}
        },
        many => {
            let tag_futs = many
                .iter()
                .map(|tag| dispatch_tag(tag, rt, inv, pref, &base_msg, locale, now_unix));
            for res in futures_util::future::join_all(tag_futs).await {
                match res? {
                    SkillOutcome::Reply(reply) => return Ok(SkillOutcome::Reply(reply)),
                    SkillOutcome::Prompt(p) => patch.merge(*p),
                    SkillOutcome::Pass => {}
                }
            }
        }
    }

    Ok(if patch.is_empty() {
        SkillOutcome::Pass
    } else {
        SkillOutcome::prompt(patch)
    })
}

/// Extension Host hook appending passive inline context (such as `$TICKER` live quotes) to `patch`.
pub async fn enrich_inline_context(
    rt: &Runtime,
    msg: &str,
    locale: Locale,
    patch: &mut crate::PromptPatch,
) {
    const MAX_ENRICH_TICKERS: usize = 5;
    let inline_tickers = market::quotes::extract_market_tokens(msg, MAX_ENRICH_TICKERS);
    if !inline_tickers.is_empty()
        && let Some(block) =
            market::quotes::format_inline_market_context(&rt.http, locale, &inline_tickers).await
    {
        patch.extra_parts.push(rb_core::Part::text(block));
    }
}

/// Extension Host hook rendering the bare `>` context-memory status panel.
pub async fn inspect_bare_context(
    rt: &Runtime,
    inv: &Invocation,
    pref: &rb_store::UserPref,
    locale: Locale,
    now_unix: i64,
) -> Result<rb_core::Reply> {
    crate::core::pref::inspect_context_async(&rt.db, inv, Some(pref), locale, now_unix).await
}

/// Extension Host hook completing an interactive Todo button callback without blocking the async reactor.
pub async fn complete_todo_callback(
    rt: std::sync::Arc<Runtime>,
    qq: String,
    group: String,
    group_mode: bool,
    id: i64,
    owner: Option<String>,
    surface: rb_core::Surface,
) -> Result<rb_core::Reply> {
    let default_loc = surface.default_locale();
    if !group_mode && owner.as_deref().is_none_or(|o| o.is_empty() || o != qq) {
        let qq_loc = qq.clone();
        let group_loc = group.clone();
        let loc = rt
            .db
            .read(move |db| {
                Ok(db
                    .prefs()
                    .effective(rb_core::SessionKey {
                        qq: &qq_loc,
                        group: &group_loc,
                    })
                    .ok()
                    .and_then(|p| p.lang)
                    .unwrap_or(default_loc))
            })
            .await
            .unwrap_or(default_loc);
        return Err(
            DomainError::i18n(ErrorKind::Forbidden, |l| CALLBACK_TEXT.get(l).not_owner)
                .with_locale(loc),
        );
    }

    let telemetry = std::sync::Arc::clone(&rt.telemetry);
    let res = rt
        .db
        .write(move |db| {
            let loc = db
                .prefs()
                .effective(rb_core::SessionKey {
                    qq: &qq,
                    group: &group,
                })
                .ok()
                .and_then(|p| p.lang)
                .unwrap_or(default_loc);
            crate::collab::todo::complete_from_button(
                db,
                &qq,
                &group,
                group_mode,
                id,
                loc,
                rb_core::time::now_unix_secs(),
            )
        })
        .await;
    if res.is_ok() {
        telemetry.record_skill("todo");
    }
    res
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::registry::SkillCategory;

    #[test]
    fn static_dispatch_table_has_unique_triggers_and_tags() {
        let mut seen_triggers = HashSet::new();
        let mut seen_tags = HashSet::new();
        for &skill in SkillId::ALL {
            assert_ne!(skill.name(), "");
            for &trig in skill.triggers() {
                assert!(
                    seen_triggers.insert(trig),
                    "duplicate skill trigger {trig:?}"
                );
                assert_eq!(SkillId::from_trigger(trig), Some(skill));
            }
            for &tag in skill.tags() {
                assert!(seen_tags.insert(tag), "duplicate skill tag {tag:?}");
                assert_eq!(SkillId::from_tag(tag), Some(skill));
            }
        }
        assert_eq!(SkillId::from_trigger("HELP"), Some(SkillId::Help));
        assert_eq!(SkillId::Help.category(), SkillCategory::Basic);
        for &skill in SkillId::ALL {
            for &loc in rb_core::i18n::Locale::ALL {
                assert_ne!(skill.summary(loc).trim(), "");
            }
        }
        assert!(is_known_command("m"));
        assert!(is_known_command("fx"));
        assert!(is_known_command("hoyo"));
        assert!(is_known_command("todo"));
        assert!(is_known_command("clear"));
        assert!(is_known_command("context"));
        assert!(is_known_command("ls"));
        assert!(is_known_command("status"));
        assert!(!is_known_command("list"));
        assert!(!is_known_command("features"));
        assert!(!is_known_command("enable"));
        assert!(!is_known_command("disable"));
        assert!(!is_known_command("nonexistent"));
        assert_eq!(SkillId::from_trigger("?"), Some(SkillId::Help));
        assert_eq!(SkillId::from_trigger("B站"), Some(SkillId::Bilibili));
        assert_eq!(SkillId::from_trigger("b站"), Some(SkillId::Bilibili));
        assert!(is_known_command("B站"));
        assert_eq!(SkillId::from_trigger("💰💰"), Some(SkillId::Balance));
        assert_eq!(SkillId::from_tag("LINKS"), Some(SkillId::Links));
        assert_eq!(
            lookup_trigger_for_message("models llama").map(|x| x.0),
            Some(SkillId::Models)
        );
        assert_eq!(lookup_trigger_for_message("list models llama"), None);
        assert_eq!(lookup_trigger_for_message("你好"), None);
        assert_eq!(SkillId::from_trigger("nonexistent"), None);
        assert_eq!(decode_callback_action("t:d:3"), None);
        assert_eq!(
            decode_callback_action("t:d:3:u1"),
            Some(CallbackAction::TodoComplete {
                group_mode: false,
                id: 3,
                owner: Some("u1".to_string()),
            })
        );
        assert_eq!(
            decode_callback_action("t:ls:u1"),
            Some(CallbackAction::TodoList {
                group_mode: false,
                owner: Some("u1".to_string()),
            })
        );
        assert_eq!(
            decode_callback_action("t:ls"),
            Some(CallbackAction::TodoList {
                group_mode: false,
                owner: None,
            })
        );
        assert_eq!(
            decode_callback_action("tg:d:7"),
            Some(CallbackAction::TodoComplete {
                group_mode: true,
                id: 7,
                owner: None,
            })
        );
        assert_eq!(
            decode_callback_action("tg:ls"),
            Some(CallbackAction::TodoList {
                group_mode: true,
                owner: None,
            })
        );
        assert_eq!(
            decode_callback_action("v:2"),
            Some(CallbackAction::VoteCast {
                poll_id: None,
                option: 2,
            })
        );
        assert_eq!(
            decode_callback_action("v:status"),
            Some(CallbackAction::VoteStatus { poll_id: None })
        );
        assert_eq!(
            decode_callback_action("v:abcd1234:3"),
            Some(CallbackAction::VoteCast {
                poll_id: Some("abcd1234".to_string()),
                option: 3,
            })
        );
        assert_eq!(
            decode_callback_action("v:abcd1234:status"),
            Some(CallbackAction::VoteStatus {
                poll_id: Some("abcd1234".to_string()),
            })
        );
        assert_eq!(
            CallbackAction::VoteCast {
                poll_id: Some("abcd1234".to_string()),
                option: 3,
            }
            .into_verified_command("u1", Locale::En)
            .unwrap(),
            Some("#pid:abcd1234 vote 3".to_string())
        );
        assert_eq!(
            CallbackAction::VoteStatus {
                poll_id: Some("abcd1234".to_string()),
            }
            .into_verified_command("u1", Locale::En)
            .unwrap(),
            Some("#pid:abcd1234 vote status".to_string())
        );
        assert_eq!(
            decode_callback_action("log:1"),
            Some(CallbackAction::LogPresign {
                batch: None,
                index: 1,
            })
        );
        assert_eq!(
            decode_callback_action("log:abc12345:2"),
            Some(CallbackAction::LogPresign {
                batch: Some("abc12345".to_string()),
                index: 2,
            })
        );
        assert_eq!(
            CallbackAction::LogPresign {
                batch: Some("abc12345".to_string()),
                index: 2,
            }
            .into_verified_command("u1", Locale::En)
            .unwrap(),
            Some("#batch:abc12345 log 2".to_string())
        );
        assert_eq!(
            decode_callback_action("hri:42:#sys"),
            Some(CallbackAction::HistoryRollbackById {
                target: "#sys".to_string(),
                rev_id: 42,
            })
        );
        assert_eq!(
            decode_callback_action("hr:1:#sys"),
            Some(CallbackAction::HistoryRollback {
                target: "#sys".to_string(),
                version: 1,
            })
        );
        assert_eq!(decode_callback_action("cmd:set /x /g"), None);
        assert_eq!(decode_callback_action("fcmd:log 1"), None);

        let (rooms_tags, rooms_arg) = extract_skill_flags("#deck", SkillId::Rooms.flags()).unwrap();
        assert!(rooms_tags.has_ignore_ascii_case("deck"));
        assert_eq!(rooms_arg, "");

        let (logs_tags, logs_arg) =
            extract_skill_flags("prod #all #when:2026-01-01 #d", SkillId::Logs.flags()).unwrap();
        assert!(logs_tags.has_ignore_ascii_case("all"));
        assert_eq!(
            logs_tags.first_ignore_ascii_case("when"),
            Some("2026-01-01")
        );
        assert!(logs_tags.has_ignore_ascii_case("d"));
        assert_eq!(logs_arg, "prod");

        assert!(extract_skill_flags("#raw", SkillId::Echo.flags()).is_none());
        assert_eq!(SkillId::Time.io_kind(), crate::registry::IoKind::Network);
        assert_eq!(SkillId::Pick.io_kind(), crate::registry::IoKind::Db);
    }

    #[tokio::test]
    async fn conversational_turns_skip_explicit_only_skills_and_td_alias() {
        let rt = rb_infra::test_support::test_runtime().unwrap();
        let pref = rb_store::UserPref::default();

        for (msg, expected_pass) in [
            ("echo hi", true),
            ("td foo", true),
            ("404", true),
            ("ping", false),
        ] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: msg.to_string(),
                conversational: true,
                ..Default::default()
            })
            .unwrap();
            let out = dispatch_message(&rt, &inv, &pref, &inv.msg, Locale::En, 1_796_947_200)
                .await
                .unwrap();
            assert_eq!(
                matches!(out, SkillOutcome::Pass),
                expected_pass,
                "msg={msg:?}, out={out:?}"
            );
        }
    }

    #[tokio::test]
    async fn intercept_turn_deduplicates_stage2_skill_tags() {
        let rt = rb_infra::test_support::test_runtime().unwrap();
        let inv = rb_core::dsl::parse(rb_core::Request {
            msg: "#links#LINKS hello".to_string(),
            ..Default::default()
        })
        .unwrap();
        let out = intercept_turn(
            &rt,
            &inv,
            &rb_store::UserPref::default(),
            Locale::En,
            1_796_947_200,
        )
        .await
        .unwrap();
        match out {
            SkillOutcome::Prompt(p) => {
                assert_eq!(p.consumed_tags, vec!["cheerio".to_string()]);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[tokio::test]
    async fn inline_en_flag_overrides_help_locale() {
        let rt = rb_infra::test_support::test_runtime().unwrap();
        let pref = rb_store::UserPref::default();
        let inv = rb_core::dsl::parse(rb_core::Request {
            msg: "help #en".to_string(),
            ..Default::default()
        })
        .unwrap();
        let out = dispatch_message(&rt, &inv, &pref, &inv.msg, Locale::Zh, 1_796_947_200)
            .await
            .unwrap();
        match out {
            SkillOutcome::Reply(rb_core::Reply::Text { text, .. }) => {
                assert!(
                    text.contains("Quick Guide")
                        || text.contains("Commands")
                        || text.contains("Categories"),
                    "expected English help output, got: {text}"
                );
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[test]
    fn wiki_en_flag_is_stripped_from_arg() {
        let (tags, cleaned) =
            extract_skill_flags("#en Rust", SkillId::Wiki.flags()).expect("expected #en flag");
        assert!(tags.has("en"));
        assert_eq!(cleaned, "Rust");
        assert!(SkillId::Wiki.flags().contains(&"zh"));
    }
}
