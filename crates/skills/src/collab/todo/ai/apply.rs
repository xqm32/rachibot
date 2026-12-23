//! JSON extraction and transactional board mutation applier for AI Todo responses.

use rb_core::i18n::{self, Locale};
use rb_core::json_struct;
use rb_core::time::now_unix_secs;
use rb_store::Db;

use super::super::{TODO_TEXT, TodoBoard, TodoPriority, format_board, load_board, update_board};
use super::{TODO_AI_TEXT, TodoAiText};

json_struct! {
    struct WireAction {
        op: String,
        id: i64,
        title: Option<String>,
        priority: Option<String>,
        due: Option<String>,
        tags: Option<Vec<Option<String>>>,
    }
}

json_struct! {
    struct WireResponse {
        reply: String,
        actions: Option<Vec<WireAction>>,
    }
}

fn is_valid_wire_response(s: &str) -> bool {
    serde_json::from_str::<WireResponse>(s)
        .is_ok_and(|w| w.actions.is_some() || !w.reply.trim().is_empty())
}

pub(crate) fn extract_json_object(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') && trimmed.ends_with('}') && is_valid_wire_response(trimmed) {
        return Some(trimmed);
    }
    let mut search = trimmed;
    while let Some((_, rest)) = search.split_once("```") {
        let Some((mut block, after_end)) = rest.split_once("```") else {
            break;
        };
        if let Some((first_line, body)) = block.split_once('\n')
            && !first_line.trim().starts_with('{')
        {
            block = body;
        }
        let cand = block.trim();
        if cand.starts_with('{') && is_valid_wire_response(cand) {
            return Some(cand);
        }
        search = after_end;
    }

    for (start, _) in trimmed.match_indices('{').take(32) {
        let Some(sub) = trimmed.get(start..) else {
            continue;
        };
        let mut stream =
            serde_json::Deserializer::from_str(sub).into_iter::<serde::de::IgnoredAny>();
        if let Some(Ok(_)) = stream.next() {
            let end = start + stream.byte_offset();
            if end > start
                && let Some(cand) = trimmed.get(start..end)
                && is_valid_wire_response(cand)
            {
                return Some(cand);
            }
        }
    }
    None
}

pub(crate) fn apply_todo_ai_response(
    db: &Db,
    scope: &str,
    group_mode: bool,
    preview: bool,
    loc: Locale,
    actor: &str,
    raw_text: &str,
) -> String {
    let ai = TODO_AI_TEXT.get(loc);
    let txt = TODO_TEXT.get(loc);
    let Some(obj) = extract_json_object(raw_text) else {
        return raw_text.trim().to_string();
    };
    let Ok(wire) = serde_json::from_str::<WireResponse>(obj) else {
        return raw_text.trim().to_string();
    };
    if wire.reply.trim().is_empty() && wire.actions.is_none() {
        return raw_text.trim().to_string();
    }

    let now = now_unix_secs();
    let actions = wire.actions.unwrap_or_default();
    let (mut logs, mut warnings) = (Vec::new(), Vec::new());

    let board = if preview {
        match load_board(db, scope, now) {
            Ok(mut b) => {
                (logs, warnings, _) = apply_actions(loc, ai, &mut b, &actions, actor, now);
                b
            }
            Err(e) => {
                if e.kind() == rb_core::ErrorKind::Internal || e.has_diagnostic() {
                    tracing::error!(error = %e, "todo ai preview load_board failed");
                }
                return e.render(loc).into_owned();
            }
        }
    } else {
        match update_board(db, scope, now, |b| {
            let (l, w, changed) = apply_actions(loc, ai, b, &actions, actor, now);
            logs = l;
            warnings = w;
            Ok((changed, ()))
        }) {
            Ok((b, ())) => b,
            Err(e) => {
                if e.kind() == rb_core::ErrorKind::Internal || e.has_diagnostic() {
                    tracing::error!(error = %e, "todo ai update_board failed");
                }
                return e.render(loc).into_owned();
            }
        }
    };

    let mut sections = Vec::new();
    if !wire.reply.trim().is_empty() {
        sections.push(wire.reply.trim().to_string());
    }
    if !logs.is_empty() {
        let hdr = if preview {
            ai.preview_header
        } else {
            ai.changes_header
        };
        sections.push(format!("{hdr}\n{}", logs.join("\n")));
    }
    if !warnings.is_empty() {
        sections.push(
            warnings
                .into_iter()
                .map(|w| format!("⚠️ {w}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if !logs.is_empty() {
        let (pending, done) = board.counts();
        let label = if group_mode {
            txt.group_label
        } else {
            txt.personal_label
        };
        let (p_s, d_s) = (pending.to_string(), done.to_string());
        sections.push(i18n::render(
            txt.counts_footer,
            &[("label", label), ("pending", &p_s), ("done", &d_s)],
        ));
    }
    if sections.is_empty() {
        return format_board(txt, &board, "pending", group_mode, now);
    }
    sections.join("\n\n")
}

fn apply_actions(
    loc: Locale,
    ai: &TodoAiText,
    board: &mut TodoBoard,
    actions: &[WireAction],
    actor: &str,
    now: i64,
) -> (Vec<String>, Vec<String>, bool) {
    let (mut logs, mut warnings, mut changed) = (Vec::new(), Vec::new(), false);
    for act in actions {
        let id_s = act.id.to_string();
        match act.op.trim().to_ascii_lowercase().as_str() {
            "add" => {
                let prio = act
                    .priority
                    .as_deref()
                    .and_then(TodoPriority::parse)
                    .unwrap_or_default();
                let clean_tags: Vec<String> = act
                    .tags
                    .as_deref()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| t.as_deref().map(str::to_string))
                    .collect();
                match board.add(
                    loc,
                    now,
                    super::super::model::NewTodo {
                        title: act.title.as_deref().unwrap_or(""),
                        prio,
                        due: act.due.as_deref().unwrap_or(""),
                        tags: &clean_tags,
                        by: actor,
                    },
                ) {
                    Ok(it) => {
                        changed = true;
                        logs.push(format!("➕ #{} {}", it.id, it.title));
                    }
                    Err(e) => warnings.push(e.render(loc).into_owned()),
                }
            }
            "done" | "undone" => {
                let done = act.op.trim().eq_ignore_ascii_case("done");
                let Some(prev) = board.find(act.id).cloned() else {
                    warnings.push(i18n::render(
                        if done {
                            ai.missing_done
                        } else {
                            ai.missing_undone
                        },
                        &[("id", &id_s)],
                    ));
                    continue;
                };
                if let Some(it) = board.set_done(act.id, done, now)
                    && (prev.done != it.done || prev.done_at.is_some() != it.done_at.is_some())
                {
                    changed = true;
                    logs.push(format!(
                        "{} #{} {}",
                        if done { "✅" } else { "↩️" },
                        it.id,
                        it.title
                    ));
                }
            }
            "edit" => {
                let Some(prev) = board.find(act.id).cloned() else {
                    warnings.push(i18n::render(ai.missing_edit, &[("id", &id_s)]));
                    continue;
                };
                let clean_tags: Option<Vec<String>> = act.tags.as_deref().map(|list| {
                    list.iter()
                        .filter_map(|t| t.as_deref().map(str::to_string))
                        .collect()
                });
                if let Some(it) = board.edit(
                    act.id,
                    act.title.as_deref().filter(|s| !s.trim().is_empty()),
                    act.priority.as_deref().and_then(TodoPriority::parse),
                    act.due.as_deref(),
                    clean_tags.as_deref(),
                ) && (prev.title != it.title
                    || prev.priority != it.priority
                    || prev.due != it.due
                    || prev.tags != it.tags)
                {
                    changed = true;
                    logs.push(format!("✏️ #{} {}", it.id, it.title));
                }
            }
            "remove" | "delete" | "rm" => match board.remove(act.id) {
                Some(it) => {
                    changed = true;
                    logs.push(format!("🗑️ #{} {}", it.id, it.title));
                }
                None => warnings.push(i18n::render(ai.missing_remove, &[("id", &id_s)])),
            },
            "clear_done" => {
                let n = board.clear_done();
                if n > 0 {
                    changed = true;
                    let n_s = n.to_string();
                    logs.push(i18n::render(ai.cleared_done_log, &[("n", &n_s)]));
                }
            }
            "clear_all" => {
                warnings.push(ai.clear_all_disabled.to_string());
            }
            "" => {}
            other => warnings.push(i18n::render(ai.unknown_action, &[("op", other)])),
        }
    }
    (logs, warnings, changed)
}

#[cfg(test)]
mod tests {
    use rb_core::i18n::Locale;
    use rb_store::Db;

    use super::{apply_todo_ai_response, extract_json_object};

    #[test]
    fn extract_json_object_handles_prose_trailing_braces_and_fences() {
        let fenced =
            "Here is the update:\n```json\n{\"reply\": \"done\", \"actions\": []}\n```\nNote: {ok}";
        assert_eq!(
            extract_json_object(fenced),
            Some("{\"reply\": \"done\", \"actions\": []}")
        );

        let prose_then_json = "Prefix {broken prose {\"reply\": \"ok\", \"actions\": [{\"op\": \"add\", \"title\": \"hi\"}]} trailing } \"ignored\"";
        assert_eq!(
            extract_json_object(prose_then_json),
            Some("{\"reply\": \"ok\", \"actions\": [{\"op\": \"add\", \"title\": \"hi\"}]}")
        );

        assert_eq!(extract_json_object("no json here {nope}"), None);
    }

    #[test]
    fn apply_handles_nulls_and_empty_noop_reply() {
        let db = Db::open_in_memory().unwrap();
        let raw_nulls = r#"{"reply": null, "actions": [{"op": "add", "id": null, "title": "Clean tags", "tags": ["a", null, "b"]}]}"#;
        let out = apply_todo_ai_response(&db, "u1", false, false, Locale::En, "u1", raw_nulls);
        assert!(out.contains("Clean tags"), "{out}");

        let noop_empty = r#"{"reply": "   ", "actions": [{"op": null, "id": null}]}"#;
        let noop_out =
            apply_todo_ai_response(&db, "u1", false, false, Locale::En, "u1", noop_empty);
        assert!(noop_out.contains("Clean tags"), "{noop_out}");
        assert_ne!(noop_out.trim(), "");
    }
}
