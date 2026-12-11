//! Turn preparation pipeline: guard checks, DSL lowering, skill dispatch, alias resolution,
//! context loading, and `#vs` / `#judge` validation.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::future::join_all;
use rb_core::dsl::{Invocation, MAX_CONTEXT_LENGTH, TagSet, parse, peek_raw_header_locale};
use rb_core::i18n::Locale;
use rb_core::i18n::LocaleTable;
use rb_core::{
    DomainError, ErrorKind, Message, Part, Reply, Request, Result, Role, SessionKey, Target,
};
use rb_store::{EntryKind, UserPref, entries::format_alias_chain};
use smallvec::{SmallVec, smallvec};

use crate::engine::Metrics;
use crate::engine::guards::Guards;
use crate::engine::plan::{ResolvedAIPlan, extract_image_options, validate_target};
use crate::infra::Runtime;
use crate::skills::market::quotes::{extract_market_tokens, format_inline_market_context};
use crate::skills::{
    PromptPatch, SkillId, SkillOutcome, dispatch_message, dispatch_resolved, dispatch_tag,
    lookup_trigger_for_message,
};

const DEFAULT_CONTEXT_LEN: u8 = 7;
const MAX_VERSUS_CONTENDERS: usize = 3;
const MAX_ENRICH_TICKERS: usize = 5;

pub(crate) struct PrepareText {
    pub rate_limited: &'static str,
    pub clear_empty: &'static str,
    pub clear_done: &'static str,
    pub context_empty: &'static str,
    pub versus_no_postprocess: &'static str,
    pub versus_max_contenders: &'static str,
}

pub(crate) static PREPARE_TEXT: LocaleTable<PrepareText> = LocaleTable {
    zh: &PrepareText {
        rate_limited: "请求过于频繁，请稍后再试",
        clear_empty: "📭 当前没有需要清空的会话记忆",
        clear_done: "🧹 已清空当前会话记忆",
        context_empty: "📭 当前暂无对话记忆",
        versus_no_postprocess: "该命令不支持与 #vs 多模型对比模式同时使用",
        versus_max_contenders: "#vs 最多同时对比 {max} 个额外模型",
    },
    en: &PrepareText {
        rate_limited: "Too many requests; please try again shortly",
        clear_empty: "📭 No conversation memory to clear",
        clear_done: "🧹 Conversation memory cleared",
        context_empty: "📭 No conversation memory yet",
        versus_no_postprocess: "This command cannot be combined with #vs versus comparison mode",
        versus_max_contenders: "#vs supports at most {max} extra models",
    },
};

pub(crate) enum TurnPreparation {
    Immediate(Reply),
    Ai(Box<ResolvedAIPlan>),
}

pub(crate) async fn prepare_turn(
    rt: &Runtime,
    guards: &Guards,
    metrics: &Metrics,
    req: Request,
) -> Result<TurnPreparation> {
    let pref = rt
        .db
        .prefs()
        .effective(SessionKey {
            qq: &req.qq,
            group: &req.group,
        })
        .unwrap_or_default();
    let raw_loc = peek_raw_header_locale(&req.msg)
        .or(pref.lang)
        .unwrap_or_default();
    if !guards.limiter.allow(&req.qq) {
        metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
        return Err(DomainError::i18n(ErrorKind::RateLimited, |loc| {
            PREPARE_TEXT.get(loc).rate_limited
        })
        .with_locale(raw_loc));
    }

    let inv = parse(req).map_err(|e| e.with_locale(raw_loc))?;
    let loc = resolve_invocation_locale(&inv, &pref);
    prepare_turn_localized(rt, metrics, inv, &pref, loc)
        .await
        .map_err(|e| e.with_locale(loc))
}

async fn prepare_turn_localized(
    rt: &Runtime,
    metrics: &Metrics,
    inv: Invocation,
    pref: &UserPref,
    loc: Locale,
) -> Result<TurnPreparation> {
    let now = rb_core::time::now_unix_secs();

    let mut chain_start: SmallVec<[String; 2]> = inv.chain.clone();
    let tag_route = if inv.name.is_empty() {
        find_tag_route(rt, &inv.tags)?
    } else {
        None
    };
    if let Some(route) = &tag_route {
        chain_start = smallvec![route.clone()];
    }

    // Builtins `clear` and `context` only fire when no explicit model/tag route was given.
    if !inv.escaped && inv.name.is_empty() && tag_route.is_none() {
        match inv.msg.trim() {
            "clear" => {
                let text = if rt.db.sessions().clear_context(inv.session())? {
                    PREPARE_TEXT.get(loc).clear_done
                } else {
                    PREPARE_TEXT.get(loc).clear_empty
                };
                metrics.skill_turns.fetch_add(1, Ordering::Relaxed);
                return Ok(TurnPreparation::Immediate(Reply::text(text)));
            }
            "context" => {
                let reply = inspect_context(rt, &inv, loc, now)?;
                metrics.skill_turns.fetch_add(1, Ordering::Relaxed);
                return Ok(TurnPreparation::Immediate(reply));
            }
            _ => {}
        }
    }

    let mut patch = PromptPatch::default();
    if !inv.escaped {
        let allow_stage1 = inv.name.is_empty() && tag_route.is_none();
        let outcome = dispatch_stage1(rt, &inv, loc, now, allow_stage1).await?;
        match outcome {
            SkillOutcome::Reply(reply) => {
                metrics.skill_turns.fetch_add(1, Ordering::Relaxed);
                return Ok(TurnPreparation::Immediate(reply));
            }
            SkillOutcome::Prompt(p) => patch.merge(*p),
            SkillOutcome::Pass => {}
        }

        // Concurrent Stage-2 tag enrichers (e.g. `#links`)
        let tag_futs: Vec<_> = inv
            .tags
            .keys()
            .filter(|tag| SkillId::from_tag(tag).is_some())
            .map(|tag| {
                let msg = patch.msg_override.as_deref().unwrap_or(&inv.msg);
                dispatch_tag(tag, rt, &inv, msg, loc, now)
            })
            .collect();
        for res in join_all(tag_futs).await {
            match res? {
                SkillOutcome::Reply(reply) => {
                    metrics.skill_turns.fetch_add(1, Ordering::Relaxed);
                    return Ok(TurnPreparation::Immediate(reply));
                }
                SkillOutcome::Prompt(p) => patch.merge(*p),
                SkillOutcome::Pass => {}
            }
        }

        // Best-effort inline `$TICKER` quote enrichment before AI generation.
        let cur_msg = patch.msg_override.as_deref().unwrap_or(&inv.msg);
        let inline_tickers = extract_market_tokens(cur_msg, MAX_ENRICH_TICKERS);
        if !inline_tickers.is_empty()
            && let Some(block) =
                format_inline_market_context(&rt.http.trusted, loc, &inline_tickers).await
        {
            patch.extra_parts.push(Part::text(block));
        }
    }

    if let Some(override_route) = &patch.route_override {
        if chain_start.len() == 1 && chain_start[0].is_empty() {
            chain_start = smallvec![override_route.clone()];
        } else {
            chain_start.push(override_route.clone());
        }
    }

    let eff_msg = patch.msg_override.as_deref().unwrap_or(&inv.msg);
    if !inv.escaped
        && tag_route.is_none()
        && inv.msg.is_empty()
        && inv.ref_text.is_empty()
        && inv.attachment.is_none()
        && inv.context.enabled()
        && patch.extra_parts.is_empty()
        && patch.msg_override.is_none()
        && patch.route_override.is_none()
    {
        metrics.skill_turns.fetch_add(1, Ordering::Relaxed);
        return Ok(TurnPreparation::Immediate(inspect_context(
            rt, &inv, loc, now,
        )?));
    }

    let resolved = rt
        .db
        .entries()
        .resolve_alias(&chain_start, usize::from(MAX_CONTEXT_LENGTH))?;
    let target = Target::parse(&resolved.target_spec)?;
    let effective_tags = if patch.extra_tags.is_empty() {
        inv.tags.clone()
    } else {
        inv.tags.merge(&patch.extra_tags)
    };
    let (image_opts, img_consumed) = extract_image_options(&target, &effective_tags);

    if !inv.escaped && (effective_tags.has_bare("name") || eff_msg == "name") {
        metrics.skill_turns.fetch_add(1, Ordering::Relaxed);
        return Ok(TurnPreparation::Immediate(Reply::text(
            resolved.target_spec,
        )));
    }
    if !inv.escaped && (effective_tags.has_bare("chain") || eff_msg == "chain") {
        metrics.skill_turns.fetch_add(1, Ordering::Relaxed);
        return Ok(TurnPreparation::Immediate(Reply::text(format_alias_chain(
            &resolved.chain,
        ))));
    }

    let skip_context =
        patch.skip_context && !inv.context.enabled() && !effective_tags.has("context");
    let (history, explicit_len) = if skip_context {
        (Vec::new(), None)
    } else {
        load_context_for_plan(rt, &inv, pref, now)?
    };

    let mut consumed = patch.consumed_tags;
    consumed.extend(img_consumed.into_iter().map(str::to_string));
    consumed.extend(Locale::ALL.iter().map(|l| l.as_str().to_string()));
    consumed.extend(["lang", "memo"].into_iter().map(str::to_string));

    let mut instructions = patch.system_notes;
    instructions.extend(load_tag_instructions(rt, &effective_tags, &consumed)?);

    let mut ref_text = inv.ref_text.clone();
    if !ref_text.is_empty()
        && let Some(prefix) = rt.db.entries().get(EntryKind::Cfg, "prefix")?
        && !prefix.is_empty()
        && let Some(stripped) = ref_text.strip_prefix(&prefix)
    {
        ref_text = stripped.trim().to_string();
    }

    let user_parts = build_user_parts(&inv, patch.extra_parts, eff_msg, &ref_text);
    if user_parts.is_empty() {
        metrics.skill_turns.fetch_add(1, Ordering::Relaxed);
        return Ok(TurnPreparation::Immediate(Reply::text(format_alias_chain(
            &resolved.chain,
        ))));
    }
    let turn_messages = vec![Message {
        role: Role::User,
        parts: user_parts,
    }];
    let mut all_messages = history;
    all_messages.extend(turn_messages.iter().cloned());

    let jev_rule_yaml = validate_target(&target, &instructions)?;
    let (versus, judge) = resolve_versus(rt, &effective_tags, &instructions)?;
    if !versus.is_empty() && patch.post_process.is_some() {
        return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
            PREPARE_TEXT.get(loc).versus_no_postprocess
        }));
    }

    let want_memo = effective_tags.has("memo");
    let judge_question = if ref_text.is_empty() {
        eff_msg.to_string()
    } else if eff_msg.is_empty() {
        ref_text.clone()
    } else {
        format!("{ref_text}\n\n{eff_msg}")
    };

    metrics.ai_turns.fetch_add(1, Ordering::Relaxed);
    Ok(TurnPreparation::Ai(Box::new(ResolvedAIPlan {
        qq: inv.qq,
        group: inv.group,
        locale: loc,
        target,
        image_opts,
        jev_rule_yaml,
        versus,
        judge,
        effective_tags,
        instructions: Arc::from(instructions),
        all_messages: Arc::from(all_messages),
        turn_messages,
        enriched_text: patch.extra_text,
        raw_msg: eff_msg.to_string(),
        raw_ref: ref_text,
        judge_question,
        want_memo,
        skip_context,
        explicit_len,
        post_process: patch.post_process,
    })))
}

async fn dispatch_stage1(
    rt: &Runtime,
    inv: &Invocation,
    loc: Locale,
    now: i64,
    allow_all: bool,
) -> Result<SkillOutcome> {
    if allow_all {
        return dispatch_message(rt, inv, &inv.msg, loc, now).await;
    }
    let Some((skill, word, arg)) = lookup_trigger_for_message(&inv.msg) else {
        return Ok(SkillOutcome::Pass);
    };
    if !skill.supports_prefixed_model() {
        return Ok(SkillOutcome::Pass);
    }
    dispatch_resolved(rt, inv, skill, word, arg, loc, now).await
}

fn resolve_invocation_locale(inv: &Invocation, pref: &UserPref) -> Locale {
    let mut found = None;
    for entry in inv.tags.entries() {
        if entry.has_bare
            && let Some(loc) = Locale::from_tag(&entry.key)
        {
            found = Some(loc);
        } else if entry.key.eq_ignore_ascii_case("lang")
            && let Some(val) = entry.values.last()
            && let Some(loc) = Locale::parse(val)
        {
            found = Some(loc);
        }
    }
    found.or(pref.lang).unwrap_or_default()
}

fn find_tag_route(rt: &Runtime, tags: &TagSet) -> Result<Option<String>> {
    let keys: SmallVec<[&str; 4]> = tags.keys().collect();
    if keys.is_empty() {
        return Ok(None);
    }
    let vals = rt.db.entries().get_batch(EntryKind::Alias, &keys)?;
    for (idx, val) in vals.into_iter().enumerate() {
        if let Some(v) = val
            && !v.trim().is_empty()
        {
            return Ok(Some(keys[idx].to_string()));
        }
    }
    Ok(None)
}

fn load_context_for_plan(
    rt: &Runtime,
    inv: &Invocation,
    pref: &UserPref,
    now: i64,
) -> Result<(Vec<Message>, Option<u8>)> {
    let enabled = inv.context.enabled() || pref.context_enabled.unwrap_or(false);
    let explicit_len = inv.context.length();
    if !enabled && explicit_len.is_none() {
        return Ok((Vec::new(), None));
    }
    let len = explicit_len
        .or(pref.context_len)
        .unwrap_or(DEFAULT_CONTEXT_LEN)
        .min(MAX_CONTEXT_LENGTH);
    if len == 0 {
        return Ok((Vec::new(), explicit_len));
    }
    let msgs = rt
        .db
        .sessions()
        .load_context(inv.session(), usize::from(len), now)?;
    Ok((msgs, explicit_len))
}

fn inspect_context(rt: &Runtime, inv: &Invocation, loc: Locale, now: i64) -> Result<Reply> {
    let pref = rt.db.prefs().effective(inv.session())?;
    let limit = usize::from(
        inv.context
            .length()
            .or(pref.context_len)
            .unwrap_or(DEFAULT_CONTEXT_LEN),
    );
    let msgs = rt.db.sessions().load_context(inv.session(), limit, now)?;
    if inv.tags.has("raw") {
        let json_val = serde_json::to_value(&msgs)
            .map_err(|e| DomainError::internal(format!("encode context json: {e}")))?;
        return Ok(Reply::Json(json_val));
    }
    if msgs.is_empty() {
        return Ok(Reply::text(PREPARE_TEXT.get(loc).context_empty));
    }
    let mut lines = Vec::with_capacity(msgs.len());
    for msg in msgs {
        let emoji = match msg.role {
            Role::System => "⚙️",
            Role::User => "🤔",
            Role::Assistant => "🤖",
            Role::Tool => "🔧",
        };
        let snippet: String = msg
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::Text(t) => Some(t.as_ref()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(format!("{emoji} {}", snippet.trim()));
    }
    Ok(Reply::text(lines.join("\n")))
}

fn load_tag_instructions(rt: &Runtime, tags: &TagSet, consumed: &[String]) -> Result<Vec<String>> {
    let active_keys: Vec<&str> = tags
        .keys()
        .filter(|k| {
            !k.is_empty()
                && !consumed.iter().any(|c| c.eq_ignore_ascii_case(k))
                && !k.eq_ignore_ascii_case("vs")
                && !k.eq_ignore_ascii_case("judge")
        })
        .collect();
    if active_keys.is_empty() {
        return Ok(Vec::new());
    }
    let vals = rt.db.entries().get_batch(EntryKind::Prompt, &active_keys)?;
    Ok(vals
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.as_ref().to_string())
        .collect())
}

fn build_user_parts(
    inv: &Invocation,
    mut extra: Vec<Part>,
    msg: &str,
    ref_text: &str,
) -> SmallVec<[Part; 2]> {
    let mut parts = SmallVec::with_capacity(3 + extra.len());
    if let Some(att) = &inv.attachment {
        parts.push(att.clone());
    }
    for part in extra.drain(..) {
        parts.push(part);
    }
    if !ref_text.trim().is_empty() {
        parts.push(Part::text(format!(
            "<reply>\n{}\n</reply>",
            ref_text.trim()
        )));
    }
    if !msg.trim().is_empty() {
        parts.push(Part::text(msg.trim()));
    }
    parts
}

fn resolve_versus(
    rt: &Runtime,
    tags: &TagSet,
    instructions: &[String],
) -> Result<(Vec<Target>, Option<Target>)> {
    let vs_vals = tags.values("vs");
    if vs_vals.is_empty() {
        return Ok((Vec::new(), None));
    }
    if vs_vals.len() > MAX_VERSUS_CONTENDERS {
        let max_str = MAX_VERSUS_CONTENDERS.to_string();
        return Err(DomainError::i18n_tpl(
            ErrorKind::InvalidInput,
            |loc| PREPARE_TEXT.get(loc).versus_max_contenders,
            &[("max", &max_str)],
        ));
    }
    let mut versus = Vec::with_capacity(vs_vals.len());
    for raw in vs_vals {
        let resolved = rt
            .db
            .entries()
            .resolve_alias(std::slice::from_ref(raw), usize::from(MAX_CONTEXT_LENGTH))?;
        let t = Target::parse(&resolved.target_spec)?;
        let _ = validate_target(&t, instructions)?;
        versus.push(t);
    }

    let judge = if let Some(raw_judge) = tags.first("judge") {
        let resolved = rt
            .db
            .entries()
            .resolve_alias(&[raw_judge.to_string()], usize::from(MAX_CONTEXT_LENGTH))?;
        let jt = Target::parse(&resolved.target_spec)?;
        let _ = validate_target(&jt, &[])?;
        Some(jt)
    } else {
        None
    };

    Ok((versus, judge))
}
