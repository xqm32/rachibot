//! Domain model, localized string tables, SQLite board persistence, and formatters for Todo.

use std::collections::HashSet;

use rb_core::i18n::{self, Locale, LocaleTable};
use rb_core::media::truncate_chars;
use rb_core::time::{format_shanghai_date, format_utc_iso8601};
use rb_core::{ActionButton, DomainError, Result};
use rb_store::{Db, KvMutation};
use serde::{Deserialize, Serialize};

pub(crate) const MAX_TODO_ITEMS: usize = 100;
const MAX_TODO_TITLE_LEN: usize = 200;

pub(crate) struct TodoText {
    pub empty_title: &'static str,
    pub list_full: &'static str,
    pub overdue: &'static str,
    pub personal_title: &'static str,
    pub group_title: &'static str,
    pub empty_board: &'static str,
    pub no_done_items: &'static str,
    pub all_done_board: &'static str,
    pub board_header: &'static str,
    pub board_footer: &'static str,
    pub refresh_btn: &'static str,
    pub invalid_id: &'static str,
    pub invalid_id_detail: &'static str,
    pub missing_id: &'static str,
    pub help: &'static str,
    pub add_syntax: &'static str,
    pub add_example: &'static str,
    pub added: &'static str,
    pub rm_syntax: &'static str,
    pub not_found_ids: &'static str,
    pub warn_not_found: &'static str,
    pub edit_syntax: &'static str,
    pub edit_example: &'static str,
    pub not_found_id: &'static str,
    pub updated: &'static str,
    pub prio_syntax: &'static str,
    pub unsupported_prio: &'static str,
    pub prio_updated: &'static str,
    pub due_syntax: &'static str,
    pub due_updated: &'static str,
    pub cleared_all: &'static str,
    pub no_done_clear: &'static str,
    pub cleared_done: &'static str,
    pub main_syntax: &'static str,
    pub main_example: &'static str,
    pub done_syntax: &'static str,
    pub undone_syntax: &'static str,
    pub personal_label: &'static str,
    pub group_label: &'static str,
    pub counts_footer: &'static str,
}

pub(crate) static TODO_TEXT: LocaleTable<TodoText> = LocaleTable {
    zh: &TodoText {
        empty_title: "待办内容不能为空",
        list_full: "待办列表已达上限（最多 {max} 条），请先清理已完成条目：/x todo clear",
        overdue: " ⚠️已逾期",
        personal_title: "📋 待办清单",
        group_title: "📋 群待办清单",
        empty_board: "{title}（空）\n💡 添加示例：/x todo add 买牛奶 · /x todo ai 帮我加周报和交水电费",
        no_done_items: "{title}（暂无已完成条目，当前 {pending} 条未完成）\n💡 查看未完成：/x todo",
        all_done_board: "{title}（全部 {done} 条已完成 🎉）\n💡 查看全部：/x todo all · 清理已完成：/x todo clear",
        board_header: "{title}（{pending} 未完成 / {done} 已完成）",
        board_footer: "\n💡 常用：/x todo done <编号> · /x todo ai <指令> · /x todo plan",
        refresh_btn: "🔄 刷新待办",
        invalid_id: "无效编号",
        invalid_id_detail: "无效的待办编号：{raw}（需为正整数，如 1 或 1 2）",
        missing_id: "请提供待办编号",
        help: "📋 待办清单（触发词：/x todo · /x td · /x 待办；群待办可用 todo group 或 /x#group todo）\n• 基础操作：/x todo（看未完成）、/x todo done（看已完成）、/x todo all（看全部）、/x todo add <内容>（前缀标签：/x#p1#due:2026-12-20 todo add <内容>，支持 #p1/#p2/#p3）\n• 状态管理：/x todo done/undone/rm <编号...>、/x todo edit <编号> <新内容>、/x todo prio <编号> <high|med|low|none>、/x todo due <编号> <日期|clear>、/x todo clear [all]\n• AI 助手：/x todo ai <自然语言指令>、/x todo extract <文本或回复消息>、/x todo split <编号>、/x todo plan、/x todo review、/x todo ask <问题>\n• 模型设置：/x set /todo <别名或模型>（未设置时回退到默认 /，也可用 /x/g todo ... 临时指定）",
        add_syntax: "/x todo add <待办内容>（可选前缀 /x#p1#due:YYYY-MM-DD）",
        add_example: "/x todo add 交水电费 · /x#p1#due:2026-12-20 todo add 交房租",
        added: "➕ 已添加：",
        rm_syntax: "/x todo rm <编号...>",
        not_found_ids: "未找到对应待办：{ids}",
        warn_not_found: "⚠️ 未找到：{ids}",
        edit_syntax: "/x todo edit <编号> <新内容>",
        edit_example: "/x todo edit 1 买两盒牛奶",
        not_found_id: "未找到待办 #{id}",
        updated: "✏️ 已更新：",
        prio_syntax: "/x todo prio <编号> <high|med|low|none>",
        unsupported_prio: "不支持的优先级：{raw}（可选 high/p1、med/p2、low/p3、none）",
        prio_updated: "✏️ 已更新优先级：",
        due_syntax: "/x todo due <编号> <日期|clear>",
        due_updated: "✏️ 已更新截止时间：",
        cleared_all: "🧹 已清空全部 {n} 条待办",
        no_done_clear: "当前没有已完成的待办需要清理（如需清空全部请发 /x todo clear all）",
        cleared_done: "🧹 已清理 {n} 条已完成待办",
        main_syntax: "/x todo [group] [add|done|undone|edit|prio|due|rm|clear|all|ai|plan|split|extract|review|ask]",
        main_example: "/x todo add 买牛奶 · /x todo group add 聚餐 · /x todo ai 整理本周待办",
        done_syntax: "/x todo done <编号...>",
        undone_syntax: "/x todo undone <编号...>",
        personal_label: "📋 当前待办",
        group_label: "📋 群待办",
        counts_footer: "{label}：{pending} 未完成 / {done} 已完成",
    },
    en: &TodoText {
        empty_title: "Todo title cannot be empty",
        list_full: "Todo list is full (max {max} items); run /x todo clear first",
        overdue: " ⚠️Overdue",
        personal_title: "📋 Todo List",
        group_title: "📋 Group Todo List",
        empty_board: "{title} (empty)\n💡 Example: /x todo add buy milk · /x todo ai plan this week",
        no_done_items: "{title} (no completed items; {pending} pending)\n💡 View pending: /x todo",
        all_done_board: "{title} (all {done} completed 🎉)\n💡 View all: /x todo all · Clear done: /x todo clear",
        board_header: "{title} ({pending} pending / {done} done)",
        board_footer: "\n💡 Quick: /x todo done <id> · /x todo ai <prompt> · /x todo plan",
        refresh_btn: "🔄 Refresh",
        invalid_id: "Invalid todo ID",
        invalid_id_detail: "Invalid todo ID: {raw} (expected positive integer, e.g. 1 or 1 2)",
        missing_id: "Please provide a todo ID",
        help: "📋 Todo List (triggers: /x todo · /x td; use todo group or /x#group todo for shared group board)\n• Basics: /x todo (pending), /x todo done (completed), /x todo all, /x todo add <title> (header tags: /x#p1#due:2026-12-20 todo add <title>; supports #p1/#p2/#p3)\n• Manage: /x todo done/undone/rm <id...>, /x todo edit <id> <title>, /x todo prio <id> <high|med|low|none>, /x todo due <id> <date|clear>, /x todo clear [all]\n• AI Assistant: /x todo ai <prompt>, /x todo extract <text/reply>, /x todo split <id>, /x todo plan, /x todo review, /x todo ask <question>\n• Model Config: /x set /todo <alias/model> (falls back to default / when unset; or target directly via /x/g todo ...)",
        add_syntax: "/x todo add <title> (optional header /x#p1#due:YYYY-MM-DD)",
        add_example: "/x todo add buy milk · /x#p1#due:2026-12-20 todo add pay rent",
        added: "➕ Added: ",
        rm_syntax: "/x todo rm <id...>",
        not_found_ids: "Todo not found: {ids}",
        warn_not_found: "⚠️ Not found: {ids}",
        edit_syntax: "/x todo edit <id> <new title>",
        edit_example: "/x todo edit 1 Buy 2 cartons of milk",
        not_found_id: "Todo #{id} not found",
        updated: "✏️ Updated: ",
        prio_syntax: "/x todo prio <id> <high|med|low|none>",
        unsupported_prio: "Unsupported priority: {raw} (use high/p1, med/p2, low/p3, none)",
        prio_updated: "✏️ Priority updated: ",
        due_syntax: "/x todo due <id> <date|clear>",
        due_updated: "✏️ Due date updated: ",
        cleared_all: "🧹 Cleared all {n} todos",
        no_done_clear: "No completed todos to clear (send /x todo clear all to clear everything)",
        cleared_done: "🧹 Cleared {n} completed todos",
        main_syntax: "/x todo [group] [add|done|undone|edit|prio|due|rm|clear|all|ai|plan|split|extract|review|ask]",
        main_example: "/x todo add buy milk · /x todo group add team lunch · /x todo ai plan this week",
        done_syntax: "/x todo done <id...>",
        undone_syntax: "/x todo undone <id...>",
        personal_label: "📋 Todo List",
        group_label: "📋 Group Todo List",
        counts_footer: "{label}: {pending} pending / {done} done",
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TodoPriority {
    #[default]
    #[serde(rename = "")]
    None,
    High,
    Med,
    Low,
}

impl TodoPriority {
    #[allow(clippy::trivially_copy_pass_by_ref)]
    const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub(crate) const fn rank(self) -> u8 {
        match self {
            Self::High => 0,
            Self::Med => 1,
            Self::Low => 2,
            Self::None => 3,
        }
    }

    pub(crate) const fn badge(self) -> &'static str {
        match self {
            Self::High => "🔴",
            Self::Med => "🟡",
            Self::Low => "🟢",
            Self::None => "",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "high" | "p1" | "高" | "urgent" => Some(Self::High),
            "med" | "medium" | "p2" | "中" | "normal" => Some(Self::Med),
            "low" | "p3" | "低" => Some(Self::Low),
            "none" | "clear" | "无" | "" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TodoItem {
    pub id: i64,
    pub title: String,
    pub done: bool,
    #[serde(default, skip_serializing_if = "TodoPriority::is_none")]
    pub priority: TodoPriority,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub due: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(
        rename = "createdBy",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub created_by: String,
    #[serde(rename = "createdAt", default)]
    pub created_at: String,
    #[serde(rename = "doneAt", default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TodoBoard {
    #[serde(rename = "nextId")]
    next_id: i64,
    pub(crate) items: Vec<TodoItem>,
}

impl Default for TodoBoard {
    fn default() -> Self {
        Self {
            next_id: 1,
            items: Vec::new(),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct NewTodo<'a> {
    pub title: &'a str,
    pub prio: TodoPriority,
    pub due: &'a str,
    pub tags: &'a [String],
    pub by: &'a str,
}

impl TodoBoard {
    fn normalize(&mut self) {
        let mut seen = HashSet::with_capacity(self.items.len());
        let mut repaired = Vec::with_capacity(self.items.len());
        let mut max_id = 0_i64;
        for mut it in std::mem::take(&mut self.items) {
            if it.id <= 0 || !seen.insert(it.id) {
                continue;
            }
            if it.done && it.done_at.is_none() {
                it.done_at = Some(if it.created_at.is_empty() {
                    format_utc_iso8601(0)
                } else {
                    it.created_at.clone()
                });
            } else if !it.done {
                it.done_at = None;
            }
            max_id = max_id.max(it.id);
            repaired.push(it);
        }
        self.items = repaired;
        self.next_id = self.next_id.max(max_id + 1).max(1);
    }

    pub(crate) fn counts(&self) -> (usize, usize) {
        let pending = self.items.iter().filter(|it| !it.done).count();
        (pending, self.items.len() - pending)
    }

    pub(crate) fn add(
        &mut self,
        loc: Locale,
        now_unix: i64,
        spec: NewTodo<'_>,
    ) -> Result<TodoItem> {
        let NewTodo {
            title,
            prio,
            due,
            tags,
            by,
        } = spec;
        let txt = TODO_TEXT.get(loc);
        self.normalize();
        let cleaned = truncate_chars(title.trim(), MAX_TODO_TITLE_LEN).to_string();
        if cleaned.is_empty() {
            return Err(DomainError::bad_input(txt.empty_title));
        }
        if self.items.len() >= MAX_TODO_ITEMS {
            let max_s = MAX_TODO_ITEMS.to_string();
            return Err(DomainError::bad_input(i18n::render(
                txt.list_full,
                &[("max", &max_s)],
            )));
        }
        let item = TodoItem {
            id: self.next_id,
            title: cleaned,
            done: false,
            priority: prio,
            due: truncate_chars(due.trim(), 40).to_string(),
            tags: clean_todo_tags(tags),
            created_by: by.trim().to_string(),
            created_at: format_utc_iso8601(now_unix),
            done_at: None,
        };
        self.next_id += 1;
        self.items.push(item.clone());
        Ok(item)
    }

    pub(crate) fn find(&self, id: i64) -> Option<&TodoItem> {
        self.items.iter().find(|it| it.id == id)
    }

    pub(crate) fn set_done(&mut self, id: i64, done: bool, now_unix: i64) -> Option<TodoItem> {
        let it = self.items.iter_mut().find(|it| it.id == id)?;
        if it.done != done {
            it.done = done;
            it.done_at = done.then(|| format_utc_iso8601(now_unix));
        } else if done && it.done_at.is_none() {
            it.done_at = Some(format_utc_iso8601(now_unix));
        } else if !done {
            it.done_at = None;
        }
        Some(it.clone())
    }

    pub(crate) fn remove(&mut self, id: i64) -> Option<TodoItem> {
        let pos = self.items.iter().position(|it| it.id == id)?;
        Some(self.items.remove(pos))
    }

    pub(crate) fn edit(
        &mut self,
        id: i64,
        title: Option<&str>,
        prio: Option<TodoPriority>,
        due: Option<&str>,
        tags: Option<&[String]>,
    ) -> Option<TodoItem> {
        let it = self.items.iter_mut().find(|it| it.id == id)?;
        if let Some(t) = title {
            let cleaned = truncate_chars(t.trim(), MAX_TODO_TITLE_LEN);
            if !cleaned.is_empty() {
                it.title = cleaned.to_string();
            }
        }
        if let Some(p) = prio {
            it.priority = p;
        }
        if let Some(d) = due {
            it.due = truncate_chars(d.trim(), 40).to_string();
        }
        if let Some(tg) = tags {
            it.tags = clean_todo_tags(tg);
        }
        Some(it.clone())
    }

    pub(crate) fn clear_done(&mut self) -> usize {
        let before = self.items.len();
        self.items.retain(|it| !it.done);
        before - self.items.len()
    }

    pub(crate) fn clear_all(&mut self) -> usize {
        self.normalize();
        let n = self.items.len();
        self.items.clear();
        n
    }
}

fn clean_todo_tags(tags: &[String]) -> Vec<String> {
    let mut seen = HashSet::with_capacity(tags.len());
    let mut out = Vec::with_capacity(tags.len().min(6));
    for t in tags {
        let cleaned = truncate_chars(t.trim().trim_start_matches('#').trim(), 24);
        if !cleaned.is_empty() && seen.insert(cleaned.to_ascii_lowercase()) {
            out.push(cleaned.to_string());
            if out.len() >= 6 {
                break;
            }
        }
    }
    out
}

pub(crate) fn sorted_items(items: &[TodoItem], pending_first: bool) -> Vec<TodoItem> {
    let mut out = items.to_vec();
    out.sort_by(|a, b| {
        if pending_first && a.done != b.done {
            return a.done.cmp(&b.done);
        }
        if a.done && b.done {
            return b.id.cmp(&a.id);
        }
        a.priority
            .rank()
            .cmp(&b.priority.rank())
            .then_with(|| a.due.is_empty().cmp(&b.due.is_empty()))
            .then_with(|| a.due.cmp(&b.due))
            .then_with(|| a.id.cmp(&b.id))
    });
    out
}

pub(crate) fn load_board(db: &Db, scope: &str, now_unix: i64) -> Result<TodoBoard> {
    let mut board = db
        .namespace::<TodoBoard>("todo")
        .get(scope, "board", now_unix)?
        .unwrap_or_default();
    board.normalize();
    Ok(board)
}

pub(crate) fn update_board<R>(
    db: &Db,
    scope: &str,
    now_unix: i64,
    mutate: impl FnOnce(&mut TodoBoard) -> Result<(bool, R)>,
) -> Result<(TodoBoard, R)> {
    db.namespace::<TodoBoard>("todo")
        .mutate(scope, "board", now_unix, None, |existing| {
            let had_row = existing.is_some();
            let mut board = existing.unwrap_or_default();
            board.normalize();
            let (changed, res) = mutate(&mut board)?;
            board.normalize();
            let ret = board.clone();
            let op = if changed || !had_row {
                KvMutation::Set(board)
            } else {
                KvMutation::Unchanged
            };
            Ok((op, (ret, res)))
        })
}

pub(crate) fn format_item_line(txt: &TodoText, it: &TodoItem, now_unix: i64) -> String {
    let status = if it.done { "✅" } else { "⬜" };
    let mut out = format!("{status} #{} ", it.id);
    let badge = it.priority.badge();
    if !badge.is_empty() {
        out.push_str(badge);
        out.push(' ');
    }
    out.push_str(&it.title);

    let mut meta = Vec::new();
    if !it.due.is_empty() {
        let today = format_shanghai_date(now_unix);
        let overdue = !it.done
            && it.due.len() >= 10
            && rb_core::time::parse_date_ymd(&it.due[..10]).is_some()
            && it.due[..10] < *today;
        meta.push(if overdue {
            format!("📅 {}{}", it.due, txt.overdue)
        } else {
            format!("📅 {}", it.due)
        });
    }
    for t in &it.tags {
        meta.push(format!("[{t}]"));
    }
    if !meta.is_empty() {
        out.push_str(" · ");
        out.push_str(&meta.join(" "));
    }
    out
}

pub(crate) fn format_board(
    txt: &TodoText,
    board: &TodoBoard,
    filter: &str,
    group_mode: bool,
    now_unix: i64,
) -> String {
    let (pending, done) = board.counts();
    let title = if group_mode {
        txt.group_title
    } else {
        txt.personal_title
    };
    if board.items.is_empty() {
        return i18n::render(txt.empty_board, &[("title", title)]);
    }

    let sorted = sorted_items(&board.items, filter != "done");
    let filtered: Vec<&TodoItem> = sorted
        .iter()
        .filter(|it| match filter {
            "done" => it.done,
            "all" => true,
            _ => !it.done,
        })
        .collect();

    let pend_s = pending.to_string();
    let done_s = done.to_string();
    if filtered.is_empty() {
        return if filter == "done" {
            i18n::render(txt.no_done_items, &[("title", title), ("pending", &pend_s)])
        } else {
            i18n::render(txt.all_done_board, &[("title", title), ("done", &done_s)])
        };
    }

    let mut lines = Vec::with_capacity(filtered.len() + 2);
    lines.push(i18n::render(
        txt.board_header,
        &[("title", title), ("pending", &pend_s), ("done", &done_s)],
    ));
    for it in filtered {
        lines.push(format_item_line(txt, it, now_unix));
    }
    lines.push(txt.board_footer.to_string());
    lines.join("\n")
}

pub(crate) fn board_buttons(
    txt: &TodoText,
    board: &TodoBoard,
    group_mode: bool,
) -> Vec<Vec<ActionButton>> {
    let prefix = if group_mode { "tg:" } else { "t:" };
    let mut rows = Vec::new();
    let mut cur = Vec::new();
    for it in sorted_items(&board.items, true) {
        if it.done {
            continue;
        }
        cur.push(ActionButton {
            label: format!("✅ #{} {}", it.id, truncate_chars(&it.title, 12)),
            data: format!("{prefix}d:{}", it.id),
        });
        if cur.len() == 2 {
            rows.push(std::mem::take(&mut cur));
            if rows.len() == 2 {
                break;
            }
        }
    }
    if !cur.is_empty() && rows.len() < 2 {
        rows.push(cur);
    }
    rows.push(vec![ActionButton {
        label: txt.refresh_btn.to_string(),
        data: format!("{prefix}ls"),
    }]);
    rows
}
