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
    pub help: &'static str,
    pub not_found_id: &'static str,
    pub personal_label: &'static str,
    pub group_label: &'static str,
    pub counts_footer: &'static str,
}

pub(crate) static TODO_TEXT: LocaleTable<TodoText> = LocaleTable {
    zh: &TodoText {
        empty_title: "待办内容不能为空",
        list_full: "待办列表已达上限（最多 {max} 条），可发「/x todo 清理已完成」释放空间",
        overdue: " ⚠️已逾期",
        personal_title: "📋 待办清单",
        group_title: "📋 群待办清单",
        empty_board: "{title}（空）\n💡 直接对我说就行：/x todo 帮我加周报和交水电费",
        no_done_items: "{title}（暂无已完成条目，当前 {pending} 条未完成）\n💡 查看未完成：/x todo",
        all_done_board: "{title}（全部 {done} 条已完成 🎉）\n💡 看全部：/x#all todo · 清已完成：/x todo 清理已完成",
        board_header: "{title}（{pending} 未完成 / {done} 已完成）",
        board_footer: "\n💡 直接说指令即可管理：如「/x todo 把1号标完成，再加个明天开会」或「/x todo 今天先做什么」",
        refresh_btn: "🔄 刷新待办",
        help: "📋 待办清单（LLM 原生助手，触发词：/x todo · /x td · /x 待办；群待办可加 #group 或开头写 group）\n• 查看清单（0 延迟）：/x todo（未完成）、/x#done todo（已完成）、/x#all todo（全部）、/x#raw todo（JSON）\n• 自然语言管理与提问：直接说需求即可（支持回复消息或图片），例如：\n  - 「/x todo 加个明天下午3点开会的高优待办，顺便把1号标完成」\n  - 「/x todo 把2号拆解成几个子步骤」\n  - 「/x todo 我这周最紧急的任务是什么 / 帮我做今日规划与复盘」\n  - 回复任意消息发「/x todo」（或加需求）自动提取待办\n• 预览模式：加 #preview 可先预览变更不落库（/x#preview todo 清空已完成）\n• 模型设置：/x set /todo <别名或模型>（未设置时回退到默认 /，也可用 /x/g todo ... 临时指定）",
        not_found_id: "未找到待办 #{id}",
        personal_label: "📋 当前待办",
        group_label: "📋 群待办",
        counts_footer: "{label}：{pending} 未完成 / {done} 已完成",
    },
    en: &TodoText {
        empty_title: "Todo title cannot be empty",
        list_full: "Todo list is full (max {max} items); ask /x todo clear completed first",
        overdue: " ⚠️Overdue",
        personal_title: "📋 Todo List",
        group_title: "📋 Group Todo List",
        empty_board: "{title} (empty)\n💡 Just tell me in plain language: /x todo add weekly report & pay utilities",
        no_done_items: "{title} (no completed items; {pending} pending)\n💡 View pending: /x todo",
        all_done_board: "{title} (all {done} completed 🎉)\n💡 View all: /x#all todo · Clean up: /x todo clear completed",
        board_header: "{title} ({pending} pending / {done} done)",
        board_footer: "\n💡 Manage with natural language: e.g. /x todo mark #1 done and add meeting tomorrow or /x todo what should I do first?",
        refresh_btn: "🔄 Refresh",
        help: "📋 Todo List (LLM-first assistant; triggers: /x todo · /x td; add #group or leading group for shared group board)\n• Instant Board View: /x todo (pending), /x#done todo (completed), /x#all todo (all), /x#raw todo (JSON)\n• Natural Language Control & Q&A: just describe what you need (supports reply & image):\n  - /x todo add high-prio meeting tomorrow 3pm and mark #1 done\n  - /x todo break #2 down into smaller subtasks\n  - /x todo plan my day / review progress / what is most urgent?\n  - Reply to any message with /x todo to extract actionable todos\n• Dry-Run Preview: add #preview to inspect edits without saving (/x#preview todo clear done)\n• Model Config: /x set /todo <alias/model> (falls back to default / when unset; or target via /x/g todo ...)",
        not_found_id: "Todo #{id} not found",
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

fn format_item_line(txt: &TodoText, it: &TodoItem, now_unix: i64) -> String {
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
            && it
                .due
                .get(..10)
                .is_some_and(|d| rb_core::time::parse_date_ymd(d).is_some() && d < today.as_str());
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

/// Builds the canonical HMAC-signed payload for `t:d:` / `tg:d:` completion callback buttons.
pub(crate) fn todo_complete_mac_payload(scope: &str, id: i64) -> String {
    format!("todo:{scope}:{id}")
}

pub(crate) fn board_buttons(
    rt: &crate::infra::Runtime,
    scope: &str,
    txt: &TodoText,
    board: &TodoBoard,
    group_mode: bool,
) -> Vec<Vec<ActionButton>> {
    let prefix = if group_mode { "tg:" } else { "t:" };
    let items: Vec<ActionButton> = sorted_items(&board.items, true)
        .into_iter()
        .filter(|it| !it.done)
        .take(4)
        .map(|it| {
            let mac = rt.sign_callback(&todo_complete_mac_payload(scope, it.id));
            ActionButton {
                label: format!("✅ #{} {}", it.id, truncate_chars(&it.title, 12)),
                data: format!("{prefix}d:{}:{mac}", it.id),
            }
        })
        .collect();
    let mut rows = rb_core::ui::pack_button_rows(items, 2);
    rows.push(vec![ActionButton {
        label: txt.refresh_btn.to_string(),
        data: format!("{prefix}ls"),
    }]);
    rows
}
