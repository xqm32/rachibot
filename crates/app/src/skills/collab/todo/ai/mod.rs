//! AI planning, natural-language mutation, extraction, splitting, and review for Todo boards.

mod apply;

use std::fmt::Write as _;
use std::sync::Arc;

use rb_core::i18n::{self, LocaleTable};
use rb_core::media::split_first_word;
use rb_core::time::{SHANGHAI_OFFSET_SECS, unix_secs_to_utc_parts, weekday_from_days};
use rb_core::{Part, Result};
use rb_store::EntryKind;

#[allow(unused_imports)]
pub(crate) use self::apply::{apply_todo_ai_response, extract_json_object};
use super::{TodoBoard, TodoText, load_board, sorted_items};
use crate::skills::{PromptPatch, SkillContext, SkillOutcome};

const TODO_CONSUMED_TAGS: &[&str] = &[
    "group", "all", "done", "preview", "global", "p1", "p2", "p3", "high", "med", "low", "due",
];

pub(super) struct TodoAiText {
    ai_syntax: &'static str,
    ai_example: &'static str,
    extract_syntax: &'static str,
    extract_example: &'static str,
    split_syntax: &'static str,
    split_prompt: &'static str,
    split_extra_note: &'static str,
    plan_default_prompt: &'static str,
    plan_extra_note: &'static str,
    review_default_prompt: &'static str,
    review_extra_note: &'static str,
    ask_syntax: &'static str,
    ask_example: &'static str,
    plan_empty: &'static str,
    review_empty: &'static str,
    split_not_found: &'static str,
    no_model_configured: &'static str,
    pub(super) missing_done: &'static str,
    pub(super) missing_undone: &'static str,
    pub(super) missing_edit: &'static str,
    pub(super) missing_remove: &'static str,
    pub(super) cleared_done_log: &'static str,
    pub(super) unknown_action: &'static str,
    pub(super) changes_header: &'static str,
    pub(super) preview_header: &'static str,
    agent_schema: &'static str,
    agent_extract_extra: &'static str,
    agent_split_extra: &'static str,
    plan_sys: &'static str,
    review_sys: &'static str,
    ask_sys: &'static str,
}

pub(super) static TODO_AI_TEXT: LocaleTable<TodoAiText> = LocaleTable {
    zh: &TodoAiText {
        ai_syntax: "/x todo ai <自然语言指令>（或回复一条消息）",
        ai_example: "/x todo ai 帮我加个明天下午3点开会的高优待办，顺便把1号标完成",
        extract_syntax: "/x todo extract <文本内容>（或回复消息/带图）",
        extract_example: "/x todo extract 今晚记得交报告，周末去买菜",
        split_syntax: "/x todo split <待办编号> [补充说明]",
        split_prompt: "请把待办 #{id} 拆解为 3~6 个具体可执行的子步骤并用 add 动作添加到清单。",
        split_extra_note: "\n补充说明：",
        plan_default_prompt: "请基于我当前的未完成待办清单，为我制定清晰可执行的今日/近期行动计划。",
        plan_extra_note: "\n补充偏好：",
        review_default_prompt: "请结合我当前的待办与已完成事项进行复盘，给出进展评价与下一步建议。",
        review_extra_note: "\n补充要求：",
        ask_syntax: "/x todo ask <问题>",
        ask_example: "/x todo ask 我这周最紧急的任务是什么？",
        plan_empty: "当前没有未完成的待办，无需规划。\n💡 可用 /x todo add <内容> 或 /x todo ai <描述> 添加",
        review_empty: "待办清单为空，暂时没有可复盘的内容。\n💡 可用 /x todo add <内容> 或 /x todo ai <描述> 添加",
        split_not_found: "未找到待办 #{id}，请先发 /x todo 查看编号",
        no_model_configured: "尚未配置待办 AI 默认模型，请先用 /x set /todo <别名或模型> 设置（或直接指定模型，如 {example}）",
        missing_done: "待办 #{id} 不存在，跳过完成操作",
        missing_undone: "待办 #{id} 不存在，跳过恢复未完成操作",
        missing_edit: "待办 #{id} 不存在，跳过编辑操作",
        missing_remove: "待办 #{id} 不存在，跳过删除操作",
        cleared_done_log: "🧹 清理了 {n} 条已完成待办",
        unknown_action: "已忽略未知动作：{op}",
        changes_header: "📝 清单变更：",
        preview_header: "👀 预览变更（未保存）：",
        agent_schema: r#"你是智能待办清单助手。你必须只输出一个合法的 JSON 对象（可包裹在 Markdown 代码块内），严格使用如下结构：
{
  "reply": "给用户的简明中文确认回复",
  "actions": [
    {"op": "add", "title": "待办标题", "priority": "high|med|low|", "due": "YYYY-MM-DD 或 YYYY-MM-DD HH:MM", "tags": ["标签"]},
    {"op": "done", "id": 1},
    {"op": "undone", "id": 1},
    {"op": "edit", "id": 1, "title": "新标题", "priority": "high|med|low|", "due": "YYYY-MM-DD", "tags": ["标签"]},
    {"op": "remove", "id": 1},
    {"op": "clear_done"}
  ]
}
规则：
1. 操作现有任务（done/undone/edit/remove）必须引用 <todo-list> 中真实存在的 id，严禁捏造 id。
2. 结合 <current-time> 将“今天/明天/周五/下周一”等相对日期换算为标准 YYYY-MM-DD（精确到时间时用 YYYY-MM-DD HH:MM）。
3. 如果用户只是询问或无需修改清单，actions 置为空数组 []，在 reply 中回答即可。
4. edit 动作中只传需要修改的字段；若要清空 due，传 ""。"#,
        agent_extract_extra: "\n特别要求：从用户提供的文本、聊天记录或图片中精准提炼可执行待办事项，去重后用 add 动作加入清单。",
        agent_split_extra: "\n特别要求：将指定母待办拆解为 3~6 个独立具体、可落地的子任务并使用 add 动作加入清单（不要删除原待办，除非用户明确要求）。",
        plan_sys: "你是高效的时间管理与任务规划助手。请结合 <current-time> 与 <todo-list> 中的未完成事项，按紧急重要度、截止时间与依赖关系排出今日/近期执行顺序，给出每一步的简短行动建议，使用简洁分点列表（不要输出 Markdown 表格），语言简洁清晰（中文）。",
        review_sys: "你是效率复盘教练。请结合 <current-time> 与 <todo-list> 中的已完成与未完成待办，总结当前推进亮点、识别逾期/堆积瓶颈，并给出 2~3 条可落地的下一步建议，使用简洁分点列表（中文）。",
        ask_sys: "你是用户的智能待办清单助手。请严格基于 <current-time> 与 <todo-list> 中的真实任务条目，用简洁清晰的中文分点回答用户的问题。",
    },
    en: &TodoAiText {
        ai_syntax: "/x todo ai <instruction> (or reply to a message)",
        ai_example: "/x todo ai add high-prio meeting tomorrow 3pm and mark #1 done",
        extract_syntax: "/x todo extract <text> (or reply / image)",
        extract_example: "/x todo extract submit report tonight and buy groceries",
        split_syntax: "/x todo split <id> [extra notes]",
        split_prompt: "Break todo #{id} down into 3-6 actionable subtasks using add actions.",
        split_extra_note: "\nAdditional notes: ",
        plan_default_prompt: "Build a clear, actionable schedule for today/upcoming days from my pending todos.",
        plan_extra_note: "\nAdditional preferences: ",
        review_default_prompt: "Review my current completed and pending todos and suggest next improvements.",
        review_extra_note: "\nAdditional notes: ",
        ask_syntax: "/x todo ask <question>",
        ask_example: "/x todo ask What is most urgent this week?",
        plan_empty: "No pending todos to plan.\n💡 Add one with /x todo add <title> or /x todo ai <prompt>",
        review_empty: "Your todo list is empty; nothing to review yet.\n💡 Add one with /x todo add <title> or /x todo ai <prompt>",
        split_not_found: "Todo #{id} not found; check IDs with /x todo",
        no_model_configured: "No default todo AI model configured; set one with /x set /todo <alias/model> or target directly (e.g. {example})",
        missing_done: "Todo #{id} not found; skipped done",
        missing_undone: "Todo #{id} not found; skipped reopen",
        missing_edit: "Todo #{id} not found; skipped edit",
        missing_remove: "Todo #{id} not found; skipped remove",
        cleared_done_log: "🧹 Cleared {n} completed todos",
        unknown_action: "ignored unknown action: {op}",
        changes_header: "📝 Changes:",
        preview_header: "👀 Preview (not saved):",
        agent_schema: r#"You are a smart Todo List assistant. You MUST output only one valid JSON object (no prose outside optional Markdown fences) with this exact schema:
{
  "reply": "concise English confirmation for the user",
  "actions": [
    {"op": "add", "title": "task title", "priority": "high|med|low|", "due": "YYYY-MM-DD or YYYY-MM-DD HH:MM", "tags": ["tag"]},
    {"op": "done", "id": 1},
    {"op": "undone", "id": 1},
    {"op": "edit", "id": 1, "title": "new title", "priority": "high|med|low|", "due": "YYYY-MM-DD", "tags": ["tag"]},
    {"op": "remove", "id": 1},
    {"op": "clear_done"}
  ]
}
Rules:
1. Reference real IDs from <todo-list> when calling done/undone/edit/remove; never invent IDs.
2. Resolve relative dates ("today", "tomorrow", "next Monday") against <current-time> into YYYY-MM-DD (or YYYY-MM-DD HH:MM).
3. If the user is only asking a question or no changes are needed, set actions to [] and answer in reply.
4. For edit actions, only include fields that change; pass "" to clear due."#,
        agent_extract_extra: "\nSpecial requirement: extract concrete actionable todo items from the text, chat log, or image provided, deduplicate them, and add them with add actions.",
        agent_split_extra: "\nSpecial requirement: break the specified parent todo down into 3-6 concrete, independent subtasks added via add actions without deleting the parent unless explicitly asked.",
        plan_sys: "You are an efficient task-planning assistant. Using <current-time> and pending items in <todo-list>, prioritize today's/upcoming execution order by urgency, deadlines, and dependencies with brief next-step advice using clean bullet points (no Markdown tables) in English.",
        review_sys: "You are a productivity coach. Review completed and pending items in <todo-list> against <current-time>, highlight progress, flag overdue bottlenecks, and give 2-3 concrete next steps using clean bullet points in English.",
        ask_sys: "You are a smart Todo List assistant. Answer concisely in English using clean bullet points based strictly on <current-time> and real items in <todo-list>.",
    },
};

pub(crate) fn is_ai_subcommand(sub_lower: &str) -> bool {
    matches!(
        sub_lower,
        "ai" | "plan"
            | "规划"
            | "split"
            | "拆解"
            | "review"
            | "总结"
            | "extract"
            | "提取"
            | "ask"
            | "问"
    )
}

enum Intent {
    Advise {
        sub_cmd: &'static str,
        prompt: String,
    },
    Mutate {
        prompt: String,
        preview: bool,
        split_id: Option<i64>,
        extract: bool,
    },
}

fn combine_user_input(primary: &str, ref_text: &str) -> String {
    match (primary.trim(), ref_text.trim()) {
        ("", r) => r.to_string(),
        (p, "") => p.to_string(),
        (p, r) => format!("{p}\n\n<referenced_text>\n{r}\n</referenced_text>"),
    }
}

fn parse_intent(
    ctx: SkillContext<'_>,
    txt: &TodoText,
    ai: &TodoAiText,
    effective_rest: &str,
    sub_lower: &str,
    tail: &str,
) -> Result<Intent> {
    let preview = ctx.has_tag("preview");
    let has_att = ctx.inv.attachment.is_some() || !ctx.inv.image.is_empty();
    let ref_text = &ctx.inv.ref_text;

    match sub_lower {
        "ai" => {
            let prompt = combine_user_input(tail, ref_text);
            if prompt.is_empty() && !has_att {
                return Err(ctx.usage(ai.ai_syntax, ai.ai_example));
            }
            Ok(Intent::Mutate {
                prompt,
                preview,
                split_id: None,
                extract: false,
            })
        }
        "extract" | "提取" => {
            let prompt = combine_user_input(tail, ref_text);
            if prompt.is_empty() && !has_att {
                return Err(ctx.usage(ai.extract_syntax, ai.extract_example));
            }
            Ok(Intent::Mutate {
                prompt,
                preview,
                split_id: None,
                extract: true,
            })
        }
        "split" | "拆解" => {
            let (id_str, hint) = split_first_word(tail);
            let Ok(id) = super::parse_single_id(txt, id_str) else {
                return Err(ctx.usage(ai.split_syntax, "/x todo split 1"));
            };
            let id_s = id.to_string();
            let mut prompt = i18n::render(ai.split_prompt, &[("id", &id_s)]);
            if !hint.trim().is_empty() {
                let _ = write!(prompt, "{}{}", ai.split_extra_note, hint.trim());
            }
            Ok(Intent::Mutate {
                prompt,
                preview,
                split_id: Some(id),
                extract: false,
            })
        }
        "plan" | "规划" => {
            let mut prompt = ai.plan_default_prompt.to_string();
            if !tail.trim().is_empty() {
                let _ = write!(prompt, "{}{}", ai.plan_extra_note, tail.trim());
            }
            Ok(Intent::Advise {
                sub_cmd: "plan",
                prompt,
            })
        }
        "review" | "总结" => {
            let mut prompt = ai.review_default_prompt.to_string();
            if !tail.trim().is_empty() {
                let _ = write!(prompt, "{}{}", ai.review_extra_note, tail.trim());
            }
            Ok(Intent::Advise {
                sub_cmd: "review",
                prompt,
            })
        }
        "ask" | "问" => {
            let prompt = combine_user_input(tail, ref_text);
            if prompt.is_empty() {
                return Err(ctx.usage(ai.ask_syntax, ai.ask_example));
            }
            Ok(Intent::Advise {
                sub_cmd: "ask",
                prompt,
            })
        }
        _ if effective_rest.trim().is_empty() && ref_text.trim().is_empty() && !has_att => {
            Ok(Intent::Advise {
                sub_cmd: "plan",
                prompt: ai.plan_default_prompt.to_string(),
            })
        }
        _ => Ok(Intent::Mutate {
            prompt: combine_user_input(effective_rest, ref_text),
            preview,
            split_id: None,
            extract: false,
        }),
    }
}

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

pub(crate) fn run(
    ctx: SkillContext<'_>,
    txt: &TodoText,
    scope: &str,
    group_mode: bool,
    effective_rest: &str,
    sub_lower: &str,
    tail: &str,
) -> Result<SkillOutcome> {
    let ai = ctx.text(&TODO_AI_TEXT);
    let intent = parse_intent(ctx, txt, ai, effective_rest, sub_lower, tail)?;
    let board = load_board(ctx.db(), scope, ctx.now_unix)?;

    let (advise, preview, user_prompt, sys_prompt) = match intent {
        Intent::Advise { sub_cmd, prompt } => {
            if sub_cmd == "plan" && board.counts().0 == 0 {
                return ctx.reply(ai.plan_empty);
            }
            if sub_cmd == "review" && board.items.is_empty() {
                return ctx.reply(ai.review_empty);
            }
            let sys = match sub_cmd {
                "plan" => ai.plan_sys,
                "review" => ai.review_sys,
                _ => ai.ask_sys,
            };
            (true, false, prompt, sys.to_string())
        }
        Intent::Mutate {
            prompt,
            preview,
            split_id,
            extract,
        } => {
            if let Some(id) = split_id
                && board.find(id).is_none()
            {
                let id_s = id.to_string();
                return Err(ctx.not_found(ai.split_not_found, &[("id", &id_s)]));
            }
            let mut sys = ai.agent_schema.to_string();
            if extract {
                sys.push_str(ai.agent_extract_extra);
            } else if split_id.is_some() {
                sys.push_str(ai.agent_split_extra);
            }
            (false, preview, prompt, sys)
        }
    };

    let route_override = if ctx.inv.name.is_empty() {
        let found = ["todo", "default"].into_iter().find_map(|cand| {
            ctx.db()
                .entries()
                .get_arc(EntryKind::Alias, cand)
                .transpose()
                .and_then(|r| {
                    r.ok()
                        .filter(|v| !v.trim().is_empty())
                        .map(|_| cand.to_string())
                })
        });
        let Some(route) = found else {
            let mut ex = "/x/g todo".to_string();
            if !ctx.arg().trim().is_empty() {
                ex.push(' ');
                ex.push_str(ctx.arg().trim());
            }
            return Err(ctx.bad_input(ai.no_model_configured, &[("example", &ex)]));
        };
        Some(route)
    } else {
        None
    };

    let board_ctx = format_board_context(&board, group_mode, ctx.now_unix);
    let post_process = if advise {
        None
    } else {
        let db = ctx.db().clone();
        let scope_owned = scope.to_string();
        let loc = ctx.locale;
        let actor = ctx.inv.qq.clone();
        Some(Arc::new(move |raw: String| {
            apply_todo_ai_response(&db, &scope_owned, group_mode, preview, loc, &actor, &raw)
        }) as crate::skills::PostProcessor)
    };

    ctx.prompt(PromptPatch {
        extra_parts: vec![Part::text(board_ctx)],
        system_notes: vec![sys_prompt],
        consumed_tags: TODO_CONSUMED_TAGS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        route_override,
        msg_override: Some(user_prompt),
        post_process,
        ..Default::default()
    })
}
