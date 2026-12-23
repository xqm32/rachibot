//! LLM-first personal & shared group Todo assistant (`todo`, `td`, `待办`) backed by `rb-store` `ns = "todo"`.

mod ai;
mod model;

use rb_core::i18n::{self, Locale};
use rb_core::media::split_first_word;
use rb_core::{DomainError, Reply, Result};
use rb_store::Db;

pub(crate) use model::{
    TODO_TEXT, TodoBoard, TodoPriority, board_buttons, format_board, load_board, sorted_items,
    update_board,
};

use crate::{SkillContext, SkillOutcome};

pub(crate) fn todo_scope(qq: &str, group: &str, group_mode: bool) -> String {
    let owner = if qq.trim().is_empty() {
        "_anon"
    } else {
        qq.trim()
    };
    if group_mode {
        if group.trim().is_empty() {
            format!("group:dm:{owner}")
        } else {
            format!("group:{}", group.trim())
        }
    } else {
        owner.to_string()
    }
}

fn strip_todo_group_prefix(ctx: SkillContext<'_>) -> (String, bool, &str) {
    let mut group_mode = ctx.has_tag("group");
    let mut effective_rest = ctx.arg();
    let (first, tail) = split_first_word(effective_rest);
    if first.eq_ignore_ascii_case("group") || first == "群" {
        group_mode = true;
        effective_rest = tail;
    }
    let scope = todo_scope(ctx.owner(), &ctx.group_scope(), group_mode);
    (scope, group_mode, effective_rest)
}

pub(crate) fn complete_from_button(
    db: &Db,
    qq: &str,
    group: &str,
    group_mode: bool,
    id: i64,
    loc: Locale,
    now_unix: i64,
) -> Result<Reply> {
    let txt = TODO_TEXT.get(loc);
    let scope = todo_scope(qq, group, group_mode);
    let id_s = id.to_string();
    let (board, ()) = update_board(db, &scope, now_unix, |b| {
        if b.set_done(id, true, now_unix).is_none() {
            return Err(DomainError::not_found(i18n::render(
                txt.not_found_id,
                &[("id", &id_s)],
            )));
        }
        Ok((true, ()))
    })?;
    Ok(Reply::text_with_buttons(
        format_board(txt, &board, "pending", group_mode, now_unix),
        board_buttons(qq, txt, &board, group_mode),
    ))
}

pub(crate) async fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&TODO_TEXT);
    let (scope, group_mode, effective_rest) = strip_todo_group_prefix(ctx);
    let trimmed = effective_rest.trim();
    let has_media = ctx.inv.attachment.is_some() || !ctx.inv.image.is_empty();
    let has_ref = !ctx.inv.ref_text.trim().is_empty();
    let has_input = !trimmed.is_empty() || has_ref || has_media;

    if !has_input && ctx.inv.name.is_empty() {
        let scope_db = scope.clone();
        let now = ctx.now_unix;
        let board = ctx
            .db()
            .read(move |db| load_board(db, &scope_db, now))
            .await?;
        if ctx.has_tag("raw") {
            let raw_json = serde_json::to_value(&board)
                .map_err(|e| DomainError::internal(format!("encode todo json: {e}")))?;
            return ctx.reply_json(raw_json);
        }
        let filter = if ctx.has_tag("all") {
            "all"
        } else if ctx.has_tag("done") {
            "done"
        } else {
            "pending"
        };
        return ctx.reply_buttons(
            format_board(txt, &board, filter, group_mode, ctx.now_unix),
            board_buttons(ctx.owner(), txt, &board, group_mode),
        );
    }

    if ctx.inv.name.is_empty()
        && !has_ref
        && !has_media
        && matches!(trimmed.to_ascii_lowercase().as_str(), "help" | "?")
    {
        return ctx.reply(txt.help);
    }

    ai::run(ctx, &scope, group_mode, effective_rest).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::Request;
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;
    use rb_store::{Db, EntryKind, UserPref};

    use super::*;
    use crate::collab::todo::ai::{apply_todo_ai_response, extract_json_object};
    use crate::{CallbackAction, complete_todo_callback, decode_callback_action, dispatch_message};

    async fn run_msg(rt: &rb_infra::Runtime, req: Request, loc: Locale) -> SkillOutcome {
        let inv = parse(req).unwrap();
        let pref = UserPref::default();
        dispatch_message(rt, &inv, &pref, &inv.msg, loc, 1_796_947_200)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn empty_todo_views_board_and_nl_routes_to_llm() {
        let rt = crate::context::test_rt();
        let req = |msg: &str, ref_text: &str| Request {
            qq: "u1".to_string(),
            group: "g1".to_string(),
            msg: msg.to_string(),
            ref_text: ref_text.to_string(),
            ..Default::default()
        };
        let view_out = run_msg(&rt, req("todo", ""), Locale::Zh).await;
        assert!(matches!(
            view_out,
            SkillOutcome::Reply(Reply::Text { text, .. }) if text.contains("待办清单（空）")
        ));

        rt.db
            .sync_db()
            .entries()
            .set(
                EntryKind::Alias,
                "default",
                "gemini/gemini-2.5-flash",
                "u1",
                1,
            )
            .unwrap();
        let nl_out = run_msg(&rt, req("todo 明天3点开会高优", ""), Locale::Zh).await;
        assert!(matches!(nl_out, SkillOutcome::Prompt(_)));

        match run_msg(
            &rt,
            req("todo extract tasks", "unique-ref-body"),
            Locale::En,
        )
        .await
        {
            SkillOutcome::Prompt(p) => assert_eq!(p.msg_override.as_deref(), Some("extract tasks")),
            other => panic!("unexpected {other:?}"),
        }
        match run_msg(&rt, req("todo", "unique-ref-body"), Locale::En).await {
            SkillOutcome::Prompt(p) => assert_eq!(p.msg_override.as_deref(), Some("")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn todo_ai_apply_and_signed_button_completion_work() {
        let rt = crate::context::test_rt();
        let db = rt.db.sync_db();
        let raw = r#"```json
{
  "reply": "Added release prep.",
  "actions": [
    {"op": "add", "title": "Ship Rust v3", "priority": "high", "due": "2026-12-20", "tags": ["release"]},
    {"op": "add", "title": "Write notes"}
  ]
}
```"#;
        let out = apply_todo_ai_response(db, "u1", false, false, Locale::En, "u1", raw);
        assert!(out.contains("Ship Rust v3"));
        assert!(out.contains("2 pending / 0 done"));

        // Rendered personal board buttons are bound to owner QQ and reject clicks from other users.
        let view = run_msg(
            &rt,
            Request {
                qq: "u1".to_string(),
                group: "g1".to_string(),
                msg: "todo".to_string(),
                ..Default::default()
            },
            Locale::En,
        )
        .await;
        let SkillOutcome::Reply(Reply::Text { buttons, .. }) = view else {
            panic!("expected reply with buttons");
        };
        let btn_data = &buttons[0][0].data;
        let Some(CallbackAction::TodoComplete {
            group_mode,
            id,
            owner,
        }) = decode_callback_action(btn_data)
        else {
            panic!("expected owner-bound TodoComplete button, got {btn_data:?}");
        };
        assert!(!group_mode);
        assert_eq!(owner.as_deref(), Some("u1"));

        let other_user_err = complete_todo_callback(
            std::sync::Arc::clone(&rt),
            "u2".to_string(),
            "g1".to_string(),
            group_mode,
            id,
            owner.clone(),
            rb_core::Surface::Http,
        )
        .await
        .unwrap_err();
        assert_eq!(other_user_err.kind(), rb_core::ErrorKind::Forbidden);

        db.prefs()
            .update("u1", "g1", |p| p.lang = Some(Locale::En))
            .unwrap();
        let reply = complete_todo_callback(
            std::sync::Arc::clone(&rt),
            "u1".to_string(),
            "g1".to_string(),
            group_mode,
            id,
            owner,
            rb_core::Surface::Http,
        )
        .await
        .unwrap();
        assert!(matches!(
            reply,
            Reply::Text { text, .. } if text.contains("1 pending / 1 done")
        ));

        let qa_raw = r#"{"reply": "Focus on writing release notes next.", "actions": []}"#;
        let qa_out = apply_todo_ai_response(db, "u1", false, false, Locale::En, "u1", qa_raw);
        assert_eq!(qa_out, "Focus on writing release notes next.");

        let clear_raw = r#"{"reply": "All cleared.", "actions": [{"op": "clear_all"}]}"#;
        let clear_out = apply_todo_ai_response(db, "u1", false, false, Locale::En, "u1", clear_raw);
        assert!(clear_out.contains("clear_all is disabled"));
        let still_there = load_board(db, "u1", 1_796_947_200).unwrap();
        assert_eq!(still_there.counts(), (1, 1));

        let nested = r#"{{{ prefix {"reply": "ok", "actions": []} trailing"#;
        assert_eq!(
            extract_json_object(nested),
            Some(r#"{"reply": "ok", "actions": []}"#)
        );

        let non_ascii_due_raw = r#"{"reply": "Added.", "actions": [{"op": "add", "title": "Review", "due": "本周五下午之前"}]}"#;
        let _ = apply_todo_ai_response(db, "u1", false, false, Locale::Zh, "u1", non_ascii_due_raw);
        let board = load_board(db, "u1", 1_796_947_200).unwrap();
        let rendered = format_board(
            TODO_TEXT.get(Locale::Zh),
            &board,
            "pending",
            false,
            1_796_947_200,
        );
        assert!(rendered.contains("本周五下午之前"));
    }

    #[test]
    fn dm_group_todo_and_button_completion_share_scope() {
        let db = Db::open_in_memory().unwrap();
        let scope = todo_scope("u1", "dm:u1", true);
        assert_eq!(scope, "group:dm:u1");
        let _ = apply_todo_ai_response(
            &db,
            &scope,
            true,
            false,
            Locale::En,
            "u1",
            r#"{"reply":"ok","actions":[{"op":"add","title":"DM shared item"}]}"#,
        );
        let reply =
            complete_from_button(&db, "u1", "", true, 1, Locale::En, 1_796_947_200).unwrap();
        assert!(matches!(
            reply,
            Reply::Text { text, .. } if text.contains("all 1 completed")
        ));
    }
}
