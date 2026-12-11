//! Stage-1 command/phrase/pattern and Stage-2 tag dispatch for compiled [`SkillId`]s.

use rb_core::Result;
use rb_core::dsl::Invocation;
use rb_core::i18n::Locale;
use rb_core::media::split_first_word;

use crate::infra::Runtime;
use crate::skills::context::{SkillContext, SkillOutcome, TriggerKind};
use crate::skills::registry::SkillId;
use crate::skills::{dev, market};

const PATTERN_COMMAND_PREFIXES: &[&str] = &["fx"];

fn match_word_ci<'a>(msg: &'a str, prefix: &str) -> Option<&'a str> {
    let trimmed = msg.trim_start();
    if trimmed.len() < prefix.len() || !trimmed.is_char_boundary(prefix.len()) {
        return None;
    }
    let (head, rest) = trimmed.split_at(prefix.len());
    if !head.eq_ignore_ascii_case(prefix) {
        return None;
    }
    if rest.is_empty() {
        return Some("");
    }
    let first = rest.chars().next()?;
    if !first.is_whitespace() {
        return None;
    }
    Some(rest.trim_start())
}

/// Returns `true` when `word` matches a registered Stage-1 command, Stage-2 tag, or pattern command.
pub fn is_known_command(word: &str) -> bool {
    SkillId::from_trigger(word).is_some()
        || SkillId::from_tag(word).is_some()
        || PATTERN_COMMAND_PREFIXES
            .iter()
            .any(|p| p.eq_ignore_ascii_case(word))
}

/// Decodes interactive button callback payloads into synthetic command strings.
pub fn decode_callback_command(data: &str) -> Option<String> {
    if let Some(arg) = data.strip_prefix("v:") {
        return Some(format!("vote {arg}"));
    }
    if let Some(rest) = data.strip_prefix("t:") {
        if let Some(id) = rest.strip_prefix("d:") {
            return Some(format!("todo done {id}"));
        }
        return (rest == "ls").then(|| "todo".to_string());
    }
    if let Some(rest) = data.strip_prefix("tg:") {
        if let Some(id) = rest.strip_prefix("d:") {
            return Some(format!("todo group done {id}"));
        }
        return (rest == "ls").then(|| "todo group".to_string());
    }
    data.strip_prefix("cmd:").map(str::to_string)
}

/// Resolves a Stage-1 command trigger (longest multi-word phrase first, then first-word lookup)
/// without allocating or touching I/O.
pub fn lookup_trigger_for_message(msg: &str) -> Option<(SkillId, &str, &str)> {
    for &(phrase, skill) in SkillId::PHRASES {
        if let Some(arg) = match_word_ci(msg, phrase) {
            return Some((skill, phrase, arg));
        }
    }
    let (first, arg) = split_first_word(msg);
    if first.is_empty() {
        return None;
    }
    SkillId::from_trigger(first).map(|id| (id, first, arg))
}

/// Executes an already-resolved `(skill, word, arg)` trigger without re-scanning `msg`.
pub async fn dispatch_resolved(
    rt: &Runtime,
    inv: &Invocation,
    skill: SkillId,
    word: &str,
    arg: &str,
    locale: Locale,
    now_unix: i64,
) -> Result<SkillOutcome> {
    skill
        .run(SkillContext {
            rt,
            inv,
            trigger: TriggerKind::Command { word, arg },
            locale,
            now_unix,
        })
        .await
}

async fn dispatch_pattern_skills(ctx: SkillContext<'_>, msg: &str) -> Result<SkillOutcome> {
    if let Some(quotes) = market::quotes::parse_market_query(msg) {
        return market::quotes::run_quotes(ctx, &quotes).await;
    }
    if let Some(fx_q) = market::fx::parse_fx_query(msg) {
        return market::fx::run_fx(ctx, &fx_q).await;
    }
    let trimmed = msg.trim();
    if dev::registry::is_http_cat_code(trimmed) {
        return ctx.reply(dev::registry::http_cat_url(trimmed));
    }
    Ok(SkillOutcome::Pass)
}

/// Dispatches a Stage-1 command message (`first_word rest`), then pattern-based fallbacks when no
/// model route is specified, returning [`SkillOutcome::Pass`] when unclaimed.
pub async fn dispatch_message(
    rt: &Runtime,
    inv: &Invocation,
    msg: &str,
    locale: Locale,
    now_unix: i64,
) -> Result<SkillOutcome> {
    if let Some((skill, word, arg)) = lookup_trigger_for_message(msg) {
        return dispatch_resolved(rt, inv, skill, word, arg, locale, now_unix).await;
    }
    if inv.name.is_empty() {
        let ctx = SkillContext {
            rt,
            inv,
            trigger: TriggerKind::Command { word: "", arg: msg },
            locale,
            now_unix,
        };
        return dispatch_pattern_skills(ctx, msg).await;
    }
    Ok(SkillOutcome::Pass)
}

/// Executes a Stage-2 enricher tag (e.g., `"links"`), returning [`SkillOutcome::Pass`] if unregistered.
pub async fn dispatch_tag(
    tag: &str,
    rt: &Runtime,
    inv: &Invocation,
    msg: &str,
    locale: Locale,
    now_unix: i64,
) -> Result<SkillOutcome> {
    let Some(skill) = SkillId::from_tag(tag) else {
        return Ok(SkillOutcome::Pass);
    };
    skill
        .run(SkillContext {
            rt,
            inv,
            trigger: TriggerKind::Tag {
                name: tag,
                arg: msg,
            },
            locale,
            now_unix,
        })
        .await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::skills::registry::SkillCategory;

    #[test]
    fn static_dispatch_table_has_unique_triggers_phrases_and_tags() {
        let mut seen_triggers = HashSet::new();
        let mut seen_phrases = HashSet::new();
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
            for &phrase in skill.phrases() {
                assert!(
                    seen_phrases.insert(phrase),
                    "duplicate skill phrase {phrase:?}"
                );
                assert!(
                    !seen_triggers.contains(phrase),
                    "phrase overlaps trigger: {phrase:?}"
                );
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
        assert!(!is_known_command("nonexistent"));
        assert_eq!(SkillId::from_trigger("?"), Some(SkillId::Help));
        assert_eq!(SkillId::from_trigger("💰💰"), Some(SkillId::Balance));
        assert_eq!(SkillId::from_tag("LINKS"), Some(SkillId::Links));
        assert_eq!(
            lookup_trigger_for_message("list models llama").map(|x| x.0),
            Some(SkillId::Models)
        );
        assert_eq!(lookup_trigger_for_message("你好"), None);
        assert_eq!(SkillId::from_trigger("nonexistent"), None);
        assert_eq!(
            decode_callback_command("t:d:3"),
            Some("todo done 3".to_string())
        );
        assert_eq!(
            decode_callback_command("tg:ls"),
            Some("todo group".to_string())
        );
        assert_eq!(decode_callback_command("v:2"), Some("vote 2".to_string()));
    }
}
