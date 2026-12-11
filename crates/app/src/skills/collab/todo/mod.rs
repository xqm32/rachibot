//! Personal & shared group Todo board (`todo`, `td`, `待办`) backed by `rb-store` `ns = "todo"`.

mod ai;
mod model;

use std::collections::HashSet;

use rb_core::dsl::TagSet;
use rb_core::i18n;
use rb_core::media::split_first_word;
use rb_core::{DomainError, Result};

pub(crate) use model::{
    NewTodo, TODO_TEXT, TodoBoard, TodoPriority, TodoText, board_buttons, format_board,
    format_item_line, load_board, sorted_items, update_board,
};

use crate::skills::{SkillContext, SkillOutcome};

fn strip_todo_group_prefix(ctx: SkillContext<'_>) -> (String, bool, &str) {
    let mut group_mode = ctx.has_tag("group");
    let mut effective_rest = ctx.arg();
    let (first, tail) = split_first_word(effective_rest);
    if first.eq_ignore_ascii_case("group") || first == "群" {
        group_mode = true;
        effective_rest = tail;
    }
    let scope = if group_mode {
        format!("group:{}", ctx.group_scope())
    } else {
        ctx.owner().to_string()
    };
    (scope, group_mode, effective_rest)
}

fn extract_tag_meta(tags: &TagSet) -> (Option<TodoPriority>, Option<String>) {
    let prio = [
        ("p1", TodoPriority::High),
        ("high", TodoPriority::High),
        ("p2", TodoPriority::Med),
        ("med", TodoPriority::Med),
        ("p3", TodoPriority::Low),
        ("low", TodoPriority::Low),
    ]
    .into_iter()
    .find_map(|(tag, p)| tags.has(tag).then_some(p));
    (prio, tags.first("due").map(|v| v.trim().to_string()))
}

pub(crate) fn parse_single_id(txt: &TodoText, raw: &str) -> Result<i64> {
    let id = raw
        .trim()
        .trim_start_matches('#')
        .parse::<i64>()
        .ok()
        .filter(|&v| v > 0);
    id.ok_or_else(|| DomainError::bad_input(txt.invalid_id))
}

fn parse_ids(txt: &TodoText, raw: &str) -> Result<Vec<i64>> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for f in raw.split_whitespace() {
        let Ok(id) = f.trim_start_matches('#').parse::<i64>() else {
            return Err(DomainError::bad_input(i18n::render(
                txt.invalid_id_detail,
                &[("raw", f)],
            )));
        };
        if id <= 0 {
            return Err(DomainError::bad_input(i18n::render(
                txt.invalid_id_detail,
                &[("raw", f)],
            )));
        }
        if seen.insert(id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return Err(DomainError::bad_input(txt.missing_id));
    }
    Ok(ids)
}

pub(crate) fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TODO_TEXT);
    let (scope, group_mode, effective_rest) = strip_todo_group_prefix(ctx);
    let (sub, tail) = split_first_word(effective_rest);
    let sub_lower = sub.to_ascii_lowercase();

    if !ctx.inv.name.is_empty() || ai::is_ai_subcommand(&sub_lower) {
        return ai::run(
            ctx,
            txt,
            &scope,
            group_mode,
            effective_rest,
            &sub_lower,
            tail,
        );
    }
    if sub_lower == "help" || sub_lower == "?" {
        return ctx.reply(txt.help);
    }

    match sub_lower.as_str() {
        "" | "list" | "ls" | "all" => {
            let board = load_board(ctx.db(), &scope, ctx.now_unix)?;
            if ctx.has_tag("raw") {
                let raw_json = serde_json::to_value(&board)
                    .map_err(|e| DomainError::internal(format!("encode todo json: {e}")))?;
                return ctx.reply_json(raw_json);
            }
            let filter = if sub_lower == "all" || ctx.has_tag("all") {
                "all"
            } else if ctx.has_tag("done") {
                "done"
            } else {
                "pending"
            };
            ctx.reply_buttons(
                format_board(txt, &board, filter, group_mode, ctx.now_unix),
                board_buttons(txt, &board, group_mode),
            )
        }
        "add" | "a" | "新增" | "添加" => {
            let title = if tail.trim().is_empty() {
                ctx.inv.ref_text.trim()
            } else {
                tail.trim()
            };
            if title.is_empty() {
                return Err(ctx.usage(txt.add_syntax, txt.add_example));
            }
            let (prio, due) = extract_tag_meta(&ctx.inv.tags);
            let owner = ctx.owner();
            let (_, added) = update_board(ctx.db(), &scope, ctx.now_unix, |b| {
                let it = b.add(
                    ctx.locale,
                    ctx.now_unix,
                    NewTodo {
                        title,
                        prio: prio.unwrap_or_default(),
                        due: due.as_deref().unwrap_or(""),
                        tags: &[],
                        by: owner,
                    },
                )?;
                Ok((true, it))
            })?;
            ctx.reply(format!(
                "{}{}",
                txt.added,
                format_item_line(txt, &added, ctx.now_unix)
            ))
        }
        "done" | "ok" | "finish" | "完成" => {
            if tail.trim().is_empty() {
                let board = load_board(ctx.db(), &scope, ctx.now_unix)?;
                return ctx.reply(format_board(txt, &board, "done", group_mode, ctx.now_unix));
            }
            toggle_done(ctx, txt, &scope, tail, true)
        }
        "undone" | "undo" | "reopen" | "未完成" => toggle_done(ctx, txt, &scope, tail, false),
        "rm" | "del" | "remove" | "删除" => {
            let ids = parse_ids(txt, tail)
                .map_err(|_| ctx.usage(txt.rm_syntax, "/x todo rm 1 · /x todo rm 1 2"))?;
            let (_, (mut lines, missing)) = update_board(ctx.db(), &scope, ctx.now_unix, |b| {
                let (mut rem, mut miss) = (Vec::new(), Vec::new());
                for id in &ids {
                    match b.remove(*id) {
                        Some(it) => rem.push(format!("🗑️ #{} {}", it.id, it.title)),
                        None => miss.push(format!("#{id}")),
                    }
                }
                if rem.is_empty() {
                    return Err(ctx.not_found(txt.not_found_ids, &[("ids", &miss.join(" "))]));
                }
                Ok((true, (rem, miss)))
            })?;
            if !missing.is_empty() {
                lines.push(i18n::render(
                    txt.warn_not_found,
                    &[("ids", &missing.join(" "))],
                ));
            }
            ctx.reply(lines.join("\n"))
        }
        "edit" | "修改" => {
            let (id_str, raw_title) = split_first_word(tail);
            let Ok(id) = parse_single_id(txt, id_str) else {
                return Err(ctx.usage(txt.edit_syntax, txt.edit_example));
            };
            let new_title = raw_title.trim();
            let (prio, due) = extract_tag_meta(&ctx.inv.tags);
            if new_title.is_empty() && (!raw_title.is_empty() || (prio.is_none() && due.is_none()))
            {
                return Err(ctx.usage(txt.edit_syntax, txt.edit_example));
            }
            let title_opt = (!new_title.is_empty()).then_some(new_title);
            let id_s = id.to_string();
            let (_, edited) = update_board(ctx.db(), &scope, ctx.now_unix, |b| {
                let it = b
                    .edit(id, title_opt, prio, due.as_deref(), None)
                    .ok_or_else(|| ctx.not_found(txt.not_found_id, &[("id", &id_s)]))?;
                Ok((true, it))
            })?;
            ctx.reply(format!(
                "{}{}",
                txt.updated,
                format_item_line(txt, &edited, ctx.now_unix)
            ))
        }
        "prio" | "p" | "优先级" => {
            let (id_str, raw_prio) = split_first_word(tail);
            let Ok(id) = parse_single_id(txt, id_str) else {
                return Err(ctx.usage(txt.prio_syntax, "/x todo prio 1 high · /x todo prio 1 p1"));
            };
            if raw_prio.is_empty() {
                return Err(ctx.usage(txt.prio_syntax, "/x todo prio 1 high · /x todo prio 1 p1"));
            }
            let Some(prio) = TodoPriority::parse(raw_prio) else {
                return Err(ctx.bad_input(txt.unsupported_prio, &[("raw", raw_prio)]));
            };
            let id_s = id.to_string();
            let (_, edited) = update_board(ctx.db(), &scope, ctx.now_unix, |b| {
                let it = b
                    .edit(id, None, Some(prio), None, None)
                    .ok_or_else(|| ctx.not_found(txt.not_found_id, &[("id", &id_s)]))?;
                Ok((true, it))
            })?;
            ctx.reply(format!(
                "{}{}",
                txt.prio_updated,
                format_item_line(txt, &edited, ctx.now_unix)
            ))
        }
        "due" | "截止" => {
            let (id_str, raw_due) = split_first_word(tail);
            let Ok(id) = parse_single_id(txt, id_str) else {
                return Err(ctx.usage(
                    txt.due_syntax,
                    "/x todo due 1 2026-12-20 · /x todo due 1 clear",
                ));
            };
            if raw_due.is_empty() {
                return Err(ctx.usage(
                    txt.due_syntax,
                    "/x todo due 1 2026-12-20 · /x todo due 1 clear",
                ));
            }
            let trimmed = raw_due.trim();
            let due_val = if trimmed.eq_ignore_ascii_case("clear")
                || trimmed.eq_ignore_ascii_case("none")
                || trimmed == "无"
            {
                ""
            } else {
                trimmed
            };
            let id_s = id.to_string();
            let (_, edited) = update_board(ctx.db(), &scope, ctx.now_unix, |b| {
                let it = b
                    .edit(id, None, None, Some(due_val), None)
                    .ok_or_else(|| ctx.not_found(txt.not_found_id, &[("id", &id_s)]))?;
                Ok((true, it))
            })?;
            ctx.reply(format!(
                "{}{}",
                txt.due_updated,
                format_item_line(txt, &edited, ctx.now_unix)
            ))
        }
        "clear" | "clean" | "清理" => {
            if tail.trim().eq_ignore_ascii_case("all") || ctx.has_tag("all") {
                let (_, n) = update_board(ctx.db(), &scope, ctx.now_unix, |b| {
                    let count = b.clear_all();
                    Ok((count > 0, count))
                })?;
                let n_s = n.to_string();
                return ctx.reply(i18n::render(txt.cleared_all, &[("n", &n_s)]));
            }
            let (_, n) = update_board(ctx.db(), &scope, ctx.now_unix, |b| {
                let count = b.clear_done();
                Ok((count > 0, count))
            })?;
            if n == 0 {
                return ctx.reply(txt.no_done_clear);
            }
            let n_s = n.to_string();
            ctx.reply(i18n::render(txt.cleared_done, &[("n", &n_s)]))
        }
        _ => Err(ctx.usage(txt.main_syntax, txt.main_example)),
    }
}

fn toggle_done(
    ctx: SkillContext<'_>,
    txt: &TodoText,
    scope: &str,
    tail: &str,
    done: bool,
) -> Result<SkillOutcome> {
    let ids = parse_ids(txt, tail).map_err(|_| {
        if done {
            ctx.usage(txt.done_syntax, "/x todo done 1 · /x todo done 1 2")
        } else {
            ctx.usage(txt.undone_syntax, "/x todo undone 1")
        }
    })?;
    let icon = if done { "✅" } else { "↩️" };
    let (_, (mut lines, missing)) = update_board(ctx.db(), scope, ctx.now_unix, |b| {
        let (mut upd, mut miss) = (Vec::new(), Vec::new());
        for id in &ids {
            match b.set_done(*id, done, ctx.now_unix) {
                Some(it) => upd.push(format!("{icon} #{} {}", it.id, it.title)),
                None => miss.push(format!("#{id}")),
            }
        }
        if upd.is_empty() {
            return Err(ctx.not_found(txt.not_found_ids, &[("ids", &miss.join(" "))]));
        }
        Ok((true, (upd, miss)))
    })?;
    if !missing.is_empty() {
        lines.push(i18n::render(
            txt.warn_not_found,
            &[("ids", &missing.join(" "))],
        ));
    }
    ctx.reply(lines.join("\n"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::i18n::Locale;
    use rb_store::Db;

    use super::*;
    use crate::skills::collab::todo::ai::{apply_todo_ai_response, extract_json_object};

    #[test]
    fn todo_ai_extract_and_apply_persists_correctly() {
        let db = Db::open_in_memory().unwrap();
        let raw = r#"```json
{
  "reply": "Added release prep.",
  "actions": [
    {"op": "add", "title": "Ship Rust v3", "priority": "high", "due": "2026-12-20", "tags": ["release"]},
    {"op": "done", "id": 1}
  ]
}
```"#;
        let out = apply_todo_ai_response(&db, "u1", false, false, Locale::En, "u1", raw);
        assert!(out.contains("Ship Rust v3"));
        assert!(out.contains("0 pending / 1 done"));

        let board = load_board(&db, "u1", 1_796_947_200).unwrap();
        assert_eq!(board.items.len(), 1);
        assert!(board.items[0].done);
        assert_eq!(board.items[0].priority, TodoPriority::High);

        let nested = r#"{{{ prefix {"reply": "ok", "actions": []} trailing"#;
        assert_eq!(
            extract_json_object(nested),
            Some(r#"{"reply": "ok", "actions": []}"#)
        );
    }
}
