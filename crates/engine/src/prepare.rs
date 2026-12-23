//! Turn preparation pipeline: guard checks, DSL lowering, `OpenCode` isolation fast-path,
//! extension hooks, alias resolution, context loading, and `#vs` / `#judge` validation.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rb_core::dsl::{
    BuiltinTag, Invocation, MAX_CONTEXT_LENGTH, TagSet, parse, peek_raw_header_locale,
};
use rb_core::i18n::Locale;
use rb_core::{
    DomainError, ErrorKind, Message, Part, Reply, Request, Result, Role, SessionKey, Target,
    locale_text,
};
use rb_infra::Runtime;
use rb_skills::{
    PromptPatch, SkillId, SkillOutcome, enrich_inline_context, inspect_bare_context, intercept_turn,
};
use rb_store::{EntryKind, ResolvedChain, UserPref, entries::format_alias_chain};
use smallvec::{SmallVec, smallvec};

use crate::Metrics;
use crate::guards::Guards;
use crate::plan::{
    ExecutionPlan, OpenCodePlan, StandardPlan, extract_image_options, validate_target,
};

const DEFAULT_CONTEXT_LEN: u8 = 7;
const MAX_VERSUS_CONTENDERS: usize = 3;
const MAX_ALIAS_HOPS: usize = MAX_CONTEXT_LENGTH as usize;

locale_text!(pub(crate) PREPARE_TEXT (PrepareText) => {
    rate_limited: {
        zh: "请求过于频繁，请稍后再试",
        en: "Too many requests; please try again shortly",
    },
    versus_empty_target: {
        zh: "#vs 需要指定至少一个对比模型别名，例如 #vs:gpt,claude",
        en: "#vs requires at least one contender model alias, e.g. #vs:gpt,claude",
    },
    versus_no_postprocess: {
        zh: "该命令不支持与 #vs 多模型对比模式同时使用",
        en: "This command cannot be combined with #vs versus comparison mode",
    },
    versus_max_contenders: {
        zh: "#vs 最多同时对比 {max} 个额外模型",
        en: "#vs supports at most {max} extra models",
    },
    opencode_text_only: {
        zh: "OpenCode 仅支持文本输入，请附带文字说明",
        en: "OpenCode only accepts text prompts; please include a text message",
    },
});

#[derive(Debug)]
pub(crate) enum TurnPreparation {
    Immediate(Reply),
    Ai(ExecutionPlan),
}

pub(crate) async fn prepare_turn(
    rt: &Runtime,
    guards: &Guards,
    metrics: &Metrics,
    req: Request,
) -> Result<TurnPreparation> {
    if !guards.limiter.allow(&req.qq) {
        metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
        let raw_loc =
            peek_raw_header_locale(&req.msg).unwrap_or_else(|| req.surface.default_locale());
        return Err(DomainError::i18n(ErrorKind::RateLimited, |loc| {
            PREPARE_TEXT.get(loc).rate_limited
        })
        .with_locale(raw_loc));
    }

    let default_loc = req.surface.default_locale();
    let raw_loc_hint = peek_raw_header_locale(&req.msg);
    let err_scope = raw_loc_hint
        .is_none()
        .then(|| (req.qq.clone(), req.group.clone()));
    let inv = match parse(req) {
        Ok(inv) => inv,
        Err(err) => {
            let loc = match (raw_loc_hint, err_scope) {
                (Some(loc), _) => loc,
                (None, Some((qq, group))) => rt
                    .db
                    .read(move |db| {
                        Ok(db
                            .prefs()
                            .effective(SessionKey {
                                qq: &qq,
                                group: &group,
                            })?
                            .lang)
                    })
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or(default_loc),
                (None, None) => default_loc,
            };
            return Err(err.with_locale(loc));
        }
    };

    let cached_prefix = if inv.ref_text.is_empty() {
        rb_store::CacheLookup::Hit(None)
    } else {
        rt.db.get_entry_cached(EntryKind::Cfg, "prefix")
    };
    let need_prefix_db = matches!(cached_prefix, rb_store::CacheLookup::Miss);
    let qq = inv.qq.clone();
    let group = inv.group.clone();
    let (pref, clear_epoch, db_prefix) = rt
        .db
        .read(move |db| {
            let sk = SessionKey {
                qq: &qq,
                group: &group,
            };
            let pref = db.prefs().effective(sk).unwrap_or_default();
            let clear_epoch = db.sessions().clear_epoch(sk);
            let ref_prefix = if need_prefix_db {
                db.entries().get(EntryKind::Cfg, "prefix")?
            } else {
                None
            };
            Ok((pref, clear_epoch, ref_prefix))
        })
        .await
        .unwrap_or_default();
    let ref_prefix = match cached_prefix {
        rb_store::CacheLookup::Hit(v) => v,
        rb_store::CacheLookup::Miss => db_prefix,
    };
    let loc = resolve_invocation_locale(&inv, &pref);
    prepare_turn_localized(
        rt,
        metrics,
        inv,
        &pref,
        clear_epoch,
        ref_prefix.as_deref(),
        loc,
    )
    .await
    .map_err(|e| e.with_locale(loc))
}

fn apply_configured_prefix(raw_ref: &str, prefix: Option<&str>) -> String {
    let mut ref_text = raw_ref.to_string();
    if !ref_text.is_empty()
        && let Some(prefix) = prefix
        && !prefix.is_empty()
        && let Some(stripped) = ref_text.strip_prefix(prefix)
    {
        ref_text = stripped.trim().to_string();
    }
    ref_text
}

fn build_opencode_prompt(system_notes: &[String], extra_parts: &[Part], user_msg: &str) -> String {
    if system_notes.is_empty() && extra_parts.is_empty() {
        return user_msg.to_string();
    }
    let mut sections: Vec<&str> = Vec::with_capacity(system_notes.len() + extra_parts.len() + 1);
    for note in system_notes {
        let trimmed = note.trim();
        if !trimmed.is_empty() {
            sections.push(trimmed);
        }
    }
    for part in extra_parts {
        if let Part::Text(text) = part {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                sections.push(trimmed);
            }
        }
    }
    let msg_trimmed = user_msg.trim();
    if !msg_trimmed.is_empty() {
        sections.push(msg_trimmed);
    }
    sections.join("\n\n")
}

async fn resolve_alias_opt(rt: &Runtime, name: &str) -> Option<ResolvedChain> {
    if let Some(hit) = rt.db.resolve_alias_cached(name, MAX_ALIAS_HOPS) {
        return hit.ok();
    }
    let owned = name.to_string();
    rt.db
        .read(move |db| Ok(db.entries().resolve_alias(&owned, MAX_ALIAS_HOPS).ok()))
        .await
        .ok()
        .flatten()
}

async fn resolve_routing_chains(
    rt: &Runtime,
    chain_name: &str,
    prefetched: Option<(String, ResolvedChain)>,
    vs_vals: Vec<String>,
    judge_raw: Option<String>,
) -> Result<(ResolvedChain, Vec<String>, Option<String>)> {
    let cached_main = match prefetched {
        Some((name, resolved)) if name == chain_name => Some(resolved),
        _ => match rt.db.resolve_alias_cached(chain_name, MAX_ALIAS_HOPS) {
            Some(res) => Some(res?),
            None => None,
        },
    };
    let mut vs_cached: Vec<Option<String>> = Vec::with_capacity(vs_vals.len());
    let mut all_vs_hit = true;
    for raw in &vs_vals {
        if let Some(res) = rt.db.resolve_alias_cached(raw, MAX_ALIAS_HOPS) {
            vs_cached.push(Some(res?.target_spec));
        } else {
            all_vs_hit = false;
            vs_cached.push(None);
        }
    }
    let (judge_hit, cached_judge) = match judge_raw.as_deref() {
        None => (true, None),
        Some(raw) => match rt.db.resolve_alias_cached(raw, MAX_ALIAS_HOPS) {
            Some(res) => (true, Some(res?.target_spec)),
            None => (false, None),
        },
    };

    if cached_main.is_some() && all_vs_hit && judge_hit {
        let Some(resolved) = cached_main else {
            return Err(DomainError::internal("missing cached alias chain"));
        };
        let vs_specs = vs_cached.into_iter().flatten().collect();
        return Ok((resolved, vs_specs, cached_judge));
    }

    let chain_owned = chain_name.to_string();
    let main_miss = cached_main.is_none();
    let (db_main, vs_specs, judge_spec) = rt
        .db
        .read(move |db| {
            let main = if main_miss {
                Some(db.entries().resolve_alias(&chain_owned, MAX_ALIAS_HOPS)?)
            } else {
                None
            };
            let mut specs = Vec::with_capacity(vs_vals.len());
            for (raw, hit) in vs_vals.into_iter().zip(vs_cached) {
                match hit {
                    Some(spec) => specs.push(spec),
                    None => specs.push(
                        db.entries()
                            .resolve_alias(&raw, MAX_ALIAS_HOPS)?
                            .target_spec,
                    ),
                }
            }
            let judge_spec = if judge_hit {
                cached_judge
            } else if let Some(raw_judge) = judge_raw {
                Some(
                    db.entries()
                        .resolve_alias(&raw_judge, MAX_ALIAS_HOPS)?
                        .target_spec,
                )
            } else {
                None
            };
            Ok((main, specs, judge_spec))
        })
        .await?;

    let Some(resolved) = cached_main.or(db_main) else {
        return Err(DomainError::internal("missing resolved alias chain"));
    };
    Ok((resolved, vs_specs, judge_spec))
}

async fn prepare_turn_localized(
    rt: &Runtime,
    metrics: &Metrics,
    inv: Invocation,
    pref: &UserPref,
    clear_epoch: u64,
    ref_prefix: Option<&str>,
    loc: Locale,
) -> Result<TurnPreparation> {
    let now = rb_core::time::now_unix_secs();

    // Pre-extension fast-path for explicit `/opencode/...` or `/alias` routes pointing to OpenCode:
    // bypass all Stage-1/Stage-2 skills, `#prompt` instructions, `$TICKER` enrichment, and history.
    // Non-OpenCode results are kept in `prefetched_resolved` so the main path does not re-resolve.
    let mut prefetched_resolved: Option<(String, ResolvedChain)> = None;
    if inv.tags.first_ignore_ascii_case("vs").is_none()
        && !inv.name.is_empty()
        && let Some(resolved) = resolve_alias_opt(rt, &inv.name).await
    {
        if let Ok(target @ Target::OpenCode { .. }) = Target::parse(&resolved.target_spec) {
            let ref_text = apply_configured_prefix(&inv.ref_text, ref_prefix);
            if ref_text.trim().is_empty() && inv.msg.trim().is_empty() {
                if inv.attachment.is_some() {
                    return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                        PREPARE_TEXT.get(loc).opencode_text_only
                    }));
                }
                metrics.skill_turns.fetch_add(1, Ordering::Relaxed);
                return Ok(TurnPreparation::Immediate(Reply::text(format_alias_chain(
                    &resolved.chain,
                ))));
            }
            metrics.ai_turns.fetch_add(1, Ordering::Relaxed);
            return Ok(TurnPreparation::Ai(ExecutionPlan::OpenCode(Box::new(
                OpenCodePlan {
                    qq: inv.qq,
                    group: inv.group,
                    locale: loc,
                    target,
                    raw_msg: inv.msg,
                    raw_ref: ref_text,
                    want_memo: inv.tags.has_builtin(BuiltinTag::Memo),
                    post_process: None,
                },
            ))));
        }
        prefetched_resolved = Some((inv.name.clone(), resolved));
    }

    let mut chain_start: SmallVec<[String; 2]> = smallvec![inv.name.clone()];
    let mut patch = PromptPatch::default();
    if !inv.escaped {
        match intercept_turn(rt, &inv, pref, loc, now).await? {
            SkillOutcome::Reply(reply) => {
                metrics.skill_turns.fetch_add(1, Ordering::Relaxed);
                return Ok(TurnPreparation::Immediate(reply));
            }
            SkillOutcome::Prompt(p) => patch.merge(*p),
            SkillOutcome::Pass => {}
        }
    }

    let tag_route = if inv.name.is_empty() {
        find_tag_route(rt, &inv.tags).await?
    } else {
        None
    };
    if let Some(route) = &tag_route {
        chain_start = smallvec![route.clone()];
    }

    if chain_start.len() == 1
        && chain_start[0].is_empty()
        && let Some(override_route) = &patch.route_override
    {
        chain_start = smallvec![override_route.clone()];
    }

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
        return Ok(TurnPreparation::Immediate(
            inspect_bare_context(rt, &inv, pref, loc, now).await?,
        ));
    }

    let effective_tags = if patch.extra_tags.is_empty() {
        inv.tags.clone()
    } else {
        inv.tags.merge(&patch.extra_tags)
    };
    let vs_vals = validate_versus_tags(&effective_tags, patch.post_process.is_some())?;
    let judge_raw = (!vs_vals.is_empty())
        .then(|| {
            effective_tags
                .first_ignore_ascii_case("judge")
                .map(str::to_string)
        })
        .flatten();

    let (resolved, vs_specs, judge_spec) =
        resolve_routing_chains(rt, &chain_start[0], prefetched_resolved, vs_vals, judge_raw)
            .await?;

    let target = Target::parse(&resolved.target_spec)?;
    let (versus, judge) = parse_versus_specs(&vs_specs, judge_spec.as_deref())?;

    let ref_text = apply_configured_prefix(&inv.ref_text, ref_prefix);

    if inv.attachment.is_none()
        && patch.extra_parts.is_empty()
        && ref_text.trim().is_empty()
        && patch
            .msg_override
            .as_deref()
            .unwrap_or(&inv.msg)
            .trim()
            .is_empty()
    {
        metrics.skill_turns.fetch_add(1, Ordering::Relaxed);
        return Ok(TurnPreparation::Immediate(Reply::text(format_alias_chain(
            &resolved.chain,
        ))));
    }

    let want_memo = effective_tags.has_builtin(BuiltinTag::Memo);
    if matches!(target, Target::OpenCode { .. }) && versus.is_empty() {
        let user_msg = patch.msg_override.unwrap_or(inv.msg);
        let eff_msg = build_opencode_prompt(&patch.system_notes, &patch.extra_parts, &user_msg);
        if eff_msg.trim().is_empty() && ref_text.trim().is_empty() {
            return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
                PREPARE_TEXT.get(loc).opencode_text_only
            }));
        }
        metrics.ai_turns.fetch_add(1, Ordering::Relaxed);
        return Ok(TurnPreparation::Ai(ExecutionPlan::OpenCode(Box::new(
            OpenCodePlan {
                qq: inv.qq,
                group: inv.group,
                locale: loc,
                target,
                raw_msg: eff_msg,
                raw_ref: ref_text,
                want_memo,
                post_process: patch.post_process,
            },
        ))));
    }

    let (image_opts, mut img_consumed) = extract_image_options(&target, &effective_tags);
    if img_consumed.is_empty() {
        for vt in &versus {
            let (_, contender_consumed) = extract_image_options(vt, &effective_tags);
            if !contender_consumed.is_empty() {
                img_consumed = contender_consumed;
                break;
            }
        }
    }

    let mut consumed = patch.consumed_tags;
    consumed.extend(img_consumed.into_iter().map(str::to_string));
    if judge.is_some() {
        consumed.push("judge".to_string());
    }

    let prompt_keys = collect_prompt_keys(&effective_tags, &consumed);
    let stateless_zero = inv.context.length() == Some(0);
    let skip_context = stateless_zero
        || (patch.skip_context
            && !inv.context.enabled()
            && !effective_tags.has_builtin(BuiltinTag::Context));
    let (context_len, explicit_len) =
        compute_context_request(&inv, &effective_tags, pref, skip_context);

    let cached_prompts = if prompt_keys.is_empty() {
        Some(Vec::new())
    } else {
        let key_refs: Vec<&str> = prompt_keys.iter().map(String::as_str).collect();
        rt.db
            .get_entries_batch_cached(EntryKind::Prompt, &key_refs)
            .map(|vals| {
                vals.into_iter()
                    .flatten()
                    .filter(|s| !s.trim().is_empty())
                    .collect::<Vec<_>>()
            })
    };

    let (prompt_notes, history) = match (cached_prompts, context_len) {
        (Some(notes), 0) => (notes, Vec::new()),
        (cached, ctx_len) => {
            let need_prompts = cached.is_none();
            let sess_qq = inv.qq.clone();
            let sess_group = inv.group.clone();
            let (db_notes, history) = rt
                .db
                .read(move |db| {
                    let notes = if need_prompts {
                        let key_refs: Vec<&str> = prompt_keys.iter().map(String::as_str).collect();
                        db.entries()
                            .get_batch(EntryKind::Prompt, &key_refs)?
                            .into_iter()
                            .flatten()
                            .filter(|s| !s.trim().is_empty())
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let history = if ctx_len == 0 {
                        Vec::new()
                    } else {
                        let sk = SessionKey {
                            qq: &sess_qq,
                            group: &sess_group,
                        };
                        db.sessions().load_context(sk, ctx_len, now)?
                    };
                    Ok((notes, history))
                })
                .await?;
            (cached.unwrap_or(db_notes), history)
        }
    };

    let mut instructions = patch.system_notes;
    instructions.extend(prompt_notes);

    let jev_rule_yaml = validate_target(&target, &instructions)?;
    for vt in &versus {
        let _ = validate_target(vt, &instructions)?;
    }

    let eff_msg_owned = patch.msg_override.take().unwrap_or_else(|| inv.msg.clone());
    patch.system_notes = Vec::new();
    patch.consumed_tags = Vec::new();
    if !inv.escaped {
        enrich_inline_context(rt, &eff_msg_owned, loc, &mut patch).await;
    }

    let user_parts = build_user_parts(&inv, patch.extra_parts, &eff_msg_owned, &ref_text);
    let turn_messages = vec![Message {
        role: Role::User,
        parts: user_parts,
    }];
    let mut all_messages = history;
    all_messages.extend(turn_messages.iter().cloned());

    let judge_question = if judge.is_none() {
        String::new()
    } else if ref_text.is_empty() {
        eff_msg_owned.clone()
    } else if eff_msg_owned.is_empty() {
        ref_text.clone()
    } else {
        format!("{ref_text}\n\n{eff_msg_owned}")
    };

    metrics.ai_turns.fetch_add(1, Ordering::Relaxed);
    Ok(TurnPreparation::Ai(ExecutionPlan::Standard(Box::new(
        StandardPlan {
            qq: inv.qq,
            group: inv.group,
            locale: loc,
            target,
            image_opts: image_opts.map(Box::new),
            jev_rule_yaml,
            versus,
            judge,
            effective_tags,
            instructions: Arc::from(instructions),
            all_messages: Arc::from(all_messages),
            turn_messages,
            raw_msg: eff_msg_owned,
            raw_ref: ref_text,
            judge_question,
            want_memo,
            skip_context,
            explicit_len,
            clear_epoch,
            post_process: patch.post_process,
        },
    ))))
}

fn resolve_invocation_locale(inv: &Invocation, pref: &UserPref) -> Locale {
    inv.tags
        .locale()
        .or(pref.lang)
        .unwrap_or_else(|| inv.surface.default_locale())
}

fn is_reserved_route_tag(tag: &str) -> bool {
    BuiltinTag::is_reserved_key(tag) || SkillId::from_tag(tag).is_some()
}

async fn find_tag_route(rt: &Runtime, tags: &TagSet) -> Result<Option<String>> {
    let keys: SmallVec<[String; 4]> = tags
        .bare_keys()
        .filter(|k| !k.is_empty() && !is_reserved_route_tag(k))
        .map(str::to_string)
        .collect();
    if keys.is_empty() {
        return Ok(None);
    }
    let cached = {
        let key_refs: SmallVec<[&str; 4]> = keys.iter().map(String::as_str).collect();
        rt.db.get_entries_batch_cached(EntryKind::Alias, &key_refs)
    };
    if let Some(vals) = cached {
        return Ok(keys
            .into_iter()
            .zip(vals)
            .find_map(|(k, v)| v.is_some_and(|s| !s.trim().is_empty()).then_some(k)));
    }
    rt.db
        .read(move |db| {
            let key_refs: SmallVec<[&str; 4]> = keys.iter().map(String::as_str).collect();
            Ok(db
                .entries()
                .find_first_non_empty(EntryKind::Alias, &key_refs)?
                .map(str::to_string))
        })
        .await
}

fn compute_context_request(
    inv: &Invocation,
    effective_tags: &TagSet,
    pref: &UserPref,
    skip_context: bool,
) -> (usize, Option<u8>) {
    if skip_context {
        return (0, None);
    }
    let enabled = inv.context.enabled()
        || effective_tags.has_builtin(BuiltinTag::Context)
        || pref.context_enabled.unwrap_or(false);
    let explicit_len = inv.context.length();
    if !enabled && explicit_len.is_none() {
        return (0, None);
    }
    let len = explicit_len
        .or(pref.context_len)
        .unwrap_or(DEFAULT_CONTEXT_LEN)
        .min(MAX_CONTEXT_LENGTH);
    (usize::from(len), explicit_len)
}

fn collect_prompt_keys(tags: &TagSet, consumed: &[String]) -> Vec<String> {
    tags.entries()
        .iter()
        .filter(|entry| {
            !entry.key.is_empty()
                && (!BuiltinTag::is_reserved_key(&entry.key)
                    || (BuiltinTag::parse(&entry.key) == Some(BuiltinTag::Judge)
                        && entry.has_bare
                        && entry.values.is_empty()))
                && !consumed.iter().any(|c| c.eq_ignore_ascii_case(&entry.key))
        })
        .map(|entry| entry.key.clone())
        .collect()
}

fn build_user_parts(
    inv: &Invocation,
    mut extra: Vec<Part>,
    msg: &str,
    ref_text: &str,
) -> SmallVec<[Part; 1]> {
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

fn validate_versus_tags(tags: &TagSet, has_post_process: bool) -> Result<Vec<String>> {
    let vs_vals: Vec<String> = tags
        .values_ignore_ascii_case("vs")
        .map(str::to_string)
        .collect();
    if vs_vals.is_empty() {
        return Ok(Vec::new());
    }
    if vs_vals.iter().any(|v| v.trim().is_empty()) {
        return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
            PREPARE_TEXT.get(loc).versus_empty_target
        }));
    }
    if vs_vals.len() > MAX_VERSUS_CONTENDERS {
        let max_str = MAX_VERSUS_CONTENDERS.to_string();
        return Err(DomainError::i18n_tpl(
            ErrorKind::InvalidInput,
            |loc| PREPARE_TEXT.get(loc).versus_max_contenders,
            &[("max", &max_str)],
        ));
    }
    if has_post_process {
        return Err(DomainError::i18n(ErrorKind::InvalidInput, |loc| {
            PREPARE_TEXT.get(loc).versus_no_postprocess
        }));
    }
    Ok(vs_vals)
}

fn parse_versus_specs(
    vs_specs: &[String],
    judge_spec: Option<&str>,
) -> Result<(Vec<Target>, Option<Target>)> {
    let mut versus = Vec::with_capacity(vs_specs.len());
    for spec in vs_specs {
        versus.push(Target::parse(spec)?);
    }
    let judge = if let Some(spec) = judge_spec {
        let jt = Target::parse(spec)?;
        let _ = validate_target(&jt, &[])?;
        Some(jt)
    } else {
        None
    };
    Ok((versus, judge))
}
