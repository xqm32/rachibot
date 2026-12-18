//! Unified LLM-first Todo assistant prompt construction and action application.

mod apply;

use std::sync::Arc;

use rb_core::i18n::{Locale, LocaleTable};
use rb_core::time::{SHANGHAI_OFFSET_SECS, unix_secs_to_utc_parts, weekday_from_days};
use rb_core::{Part, Result};
use rb_store::EntryKind;

#[allow(unused_imports)]
pub(crate) use self::apply::{apply_todo_ai_response, extract_json_object};
use super::{TodoBoard, load_board, sorted_items};
use crate::skills::{PromptPatch, SkillContext, SkillId, SkillOutcome};

const TODO_CONSUMED_TAGS: &[&str] = &["group", "all", "done", "preview", "raw"];

pub(super) struct TodoAiText {
    default_prompt: &'static str,
    no_model_configured: &'static str,
    pub(super) missing_done: &'static str,
    pub(super) missing_undone: &'static str,
    pub(super) missing_edit: &'static str,
    pub(super) missing_remove: &'static str,
    pub(super) cleared_done_log: &'static str,
    pub(super) cleared_all_log: &'static str,
    pub(super) unknown_action: &'static str,
    pub(super) changes_header: &'static str,
    pub(super) preview_header: &'static str,
    agent_schema: &'static str,
}

pub(super) static TODO_AI_TEXT: LocaleTable<TodoAiText> = LocaleTable {
    zh: &TodoAiText {
        default_prompt: "请结合当前未完成待办，帮我整理重点、规划今日执行顺序并指出风险。",
        no_model_configured: "尚未配置待办 AI 默认模型，请先用 /x set /todo <别名或模型> 设置（或直接指定模型，如 {example}）",
        missing_done: "待办 #{id} 不存在，跳过完成操作",
        missing_undone: "待办 #{id} 不存在，跳过恢复未完成操作",
        missing_edit: "待办 #{id} 不存在，跳过编辑操作",
        missing_remove: "待办 #{id} 不存在，跳过删除操作",
        cleared_done_log: "🧹 清理了 {n} 条已完成待办",
        cleared_all_log: "🧹 已清空全部 {n} 条待办",
        unknown_action: "已忽略未知动作：{op}",
        changes_header: "📝 清单变更：",
        preview_header: "👀 预览变更（未保存）：",
        agent_schema: r#"你是智能待办清单助手。你必须只输出一个合法的 JSON 对象（可包裹在 Markdown 代码块内），严格使用如下结构：
{
  "reply": "给用户的简明中文回复",
  "actions": [
    {"op": "add", "title": "待办标题", "priority": "high|med|low|", "due": "YYYY-MM-DD 或 YYYY-MM-DD HH:MM", "tags": ["标签"]},
    {"op": "done", "id": 1},
    {"op": "undone", "id": 1},
    {"op": "edit", "id": 1, "title": "新标题", "priority": "high|med|low|", "due": "YYYY-MM-DD", "tags": ["标签"]},
    {"op": "remove", "id": 1},
    {"op": "clear_done"},
    {"op": "clear_all"}
  ]
}
规则：
1. 操作现有任务（done/undone/edit/remove）必须引用 <todo-list> 中真实存在的 id，严禁捏造 id。
2. 结合 <current-time> 将“今天/明天/周五/下周一”等相对日期换算为标准 YYYY-MM-DD（精确到时间时用 YYYY-MM-DD HH:MM）。
3. 如果用户是在提问、做规划/复盘或无需修改清单，actions 置为空数组 []，在 reply 中用简洁分点直接回答。
4. 如果用户提供文本/引用消息/图片要求提取待办，提炼并去重后用 add 动作加入；要求拆解某项待办时，新增 3~6 个具体可执行子任务（除非明确要求，否则保留原待办）。
5. edit 动作只传需要修改的字段；若要清空 due，传 ""。仅在用户明确要求“清空全部待办”时才使用 clear_all。"#,
    },
    en: &TodoAiText {
        default_prompt: "Summarize my pending todos, prioritize today's execution order, and highlight any deadlines or bottlenecks.",
        no_model_configured: "No default todo AI model configured; set one with /x set /todo <alias/model> or target directly (e.g. {example})",
        missing_done: "Todo #{id} not found; skipped done",
        missing_undone: "Todo #{id} not found; skipped reopen",
        missing_edit: "Todo #{id} not found; skipped edit",
        missing_remove: "Todo #{id} not found; skipped remove",
        cleared_done_log: "🧹 Cleared {n} completed todos",
        cleared_all_log: "🧹 Cleared all {n} todos",
        unknown_action: "ignored unknown action: {op}",
        changes_header: "📝 Changes:",
        preview_header: "👀 Preview (not saved):",
        agent_schema: r#"You are a smart Todo List assistant. You MUST output only one valid JSON object (no prose outside optional Markdown fences) with this exact schema:
{
  "reply": "concise English reply for the user",
  "actions": [
    {"op": "add", "title": "task title", "priority": "high|med|low|", "due": "YYYY-MM-DD or YYYY-MM-DD HH:MM", "tags": ["tag"]},
    {"op": "done", "id": 1},
    {"op": "undone", "id": 1},
    {"op": "edit", "id": 1, "title": "new title", "priority": "high|med|low|", "due": "YYYY-MM-DD", "tags": ["tag"]},
    {"op": "remove", "id": 1},
    {"op": "clear_done"},
    {"op": "clear_all"}
  ]
}
Rules:
1. Reference real IDs from <todo-list> when calling done/undone/edit/remove; never invent IDs.
2. Resolve relative dates ("today", "tomorrow", "next Monday") against <current-time> into YYYY-MM-DD (or YYYY-MM-DD HH:MM).
3. If the user is asking a question, planning, reviewing, or no list change is needed, set actions to [] and answer concisely in reply.
4. When asked to extract todos from text, replies, or images, deduplicate and add them via add actions; when asked to split a task, add 3-6 concrete subtasks while keeping the parent unless told to remove it.
5. For edit actions, only include changed fields; pass "" to clear due. Only use clear_all when the user explicitly asks to wipe every todo."#,
    },
};

fn format_board_context(board: &TodoBoard, group_mode: bool, now_unix: i64) -> String {
    const WEEKDAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    let sh_unix = now_unix.saturating_add(SHANGHAI_OFFSET_SECS);
    let (yr, mo, dy, hr, min, sec) = unix_secs_to_utc_parts(sh_unix);
    let wd = WEEKDAYS[usize::try_from(weekday_from_days(sh_unix.div_euclid(86_400))).unwrap_or(0)];
    let scope = if group_mode { "group" } else { "personal" };

    let mut out = format!(
        "<current-time>{yr:04}-{mo:02}-{dy:02}T{hr:02}:{min:02}:{sec:02}+08:00 ({wd})</current-time>\n<todo-list scope=\"{scope}\" count=\"{}\">\n",
        board.items.len()
    );
    if board.items.is_empty() {
        out.push_str("(empty)\n");
    } else {
        for it in sorted_items(&board.items, true) {
            let line = serde_json::json!({
                "id": it.id,
                "status": if it.done { "done" } else { "pending" },
                "title": it.title,
                "priority": it.priority,
                "due": it.due,
                "tags": it.tags,
            });
            out.push_str(&line.to_string());
            out.push('\n');
        }
    }
    out.push_str("</todo-list>");
    out
}

pub(crate) async fn run(
    ctx: SkillContext<'_>,
    scope: &str,
    group_mode: bool,
    effective_rest: &str,
) -> Result<SkillOutcome> {
    let ai = ctx.text(&TODO_AI_TEXT);
    let preview = ctx.has_tag("preview");
    let has_media = ctx.inv.attachment.is_some() || !ctx.inv.image.is_empty();
    let has_ref = !ctx.inv.ref_text.trim().is_empty();
    let trimmed_rest = effective_rest.trim();

    let user_prompt = if trimmed_rest.is_empty() && !has_ref && !has_media {
        ai.default_prompt.to_string()
    } else {
        trimmed_rest.to_string()
    };

    let scope_db = scope.to_string();
    let now = ctx.now_unix;
    let check_routes = ctx.inv.name.is_empty();
    let bare_tags: Vec<String> = if check_routes {
        ctx.inv
            .tags
            .bare_keys()
            .filter(|k| {
                !k.is_empty()
                    && !TODO_CONSUMED_TAGS.iter().any(|t| t.eq_ignore_ascii_case(k))
                    && Locale::from_tag(k).is_none()
                    && SkillId::from_tag(k).is_none()
                    && !matches!(
                        k.to_ascii_lowercase().as_str(),
                        "vs" | "judge" | "context" | "memo" | "lang"
                    )
            })
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };

    let (board, route_override, missing_model) = ctx
        .db()
        .read(move |db| {
            let board = load_board(db, &scope_db, now)?;
            if !check_routes {
                return Ok((board, None, false));
            }
            let has_tag_route = if bare_tags.is_empty() {
                false
            } else {
                let refs: Vec<&str> = bare_tags.iter().map(String::as_str).collect();
                db.entries()
                    .find_first_non_empty(EntryKind::Alias, &refs)?
                    .is_some()
            };
            if has_tag_route {
                return Ok((board, None, false));
            }
            let Some(route) = db
                .entries()
                .find_first_non_empty(EntryKind::Alias, &["todo", "default", ""])?
            else {
                return Ok((board, None, true));
            };
            let ov = (!route.is_empty()).then(|| route.to_string());
            Ok((board, ov, false))
        })
        .await?;

    if missing_model {
        let mut ex = "/x/g todo".to_string();
        if !ctx.arg().trim().is_empty() {
            ex.push(' ');
            ex.push_str(ctx.arg().trim());
        }
        return Err(ctx.bad_input(ai.no_model_configured, &[("example", &ex)]));
    }

    let board_ctx = format_board_context(&board, group_mode, ctx.now_unix);
    let db = ctx.db().clone();
    let scope_owned = scope.to_string();
    let loc = ctx.locale;
    let actor = ctx.inv.qq.clone();
    let post_process: crate::skills::PostProcessor = Arc::new(move |raw: String| {
        let db = db.clone();
        let scope = scope_owned.clone();
        let actor = actor.clone();
        Box::pin(async move {
            match db
                .write(move |sync_db| {
                    Ok(apply_todo_ai_response(
                        sync_db, &scope, group_mode, preview, loc, &actor, &raw,
                    ))
                })
                .await
            {
                Ok(s) => s,
                Err(err) => format!("❌ {}", err.render(loc)),
            }
        })
    });

    ctx.prompt(PromptPatch {
        extra_parts: vec![Part::text(board_ctx)],
        system_notes: vec![ai.agent_schema.to_string()],
        consumed_tags: TODO_CONSUMED_TAGS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        route_override,
        msg_override: Some(user_prompt),
        skip_context: true,
        post_process: Some(post_process),
        ..Default::default()
    })
}
