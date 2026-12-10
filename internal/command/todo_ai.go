package command

import (
	"encoding/json"
	"fmt"
	"slices"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

// TodoAction is a sealed Sum Type representing a validated AI todo mutation.
// Concrete variants are AddTodoAction, SetTodoDoneAction, EditTodoAction,
// RemoveTodoAction, and ClearDoneTodosAction.
type TodoAction interface {
	isTodoAction()
}

// AddTodoAction adds a new task to the board.
type AddTodoAction struct {
	Title    string
	Priority TodoPriority
	Due      string
	Tags     []string
}

func (AddTodoAction) isTodoAction() {}

// SetTodoDoneAction updates the completion status of an existing task.
type SetTodoDoneAction struct {
	ID   int
	Done bool
}

func (SetTodoDoneAction) isTodoAction() {}

// EditTodoAction modifies selected fields of an existing task.
type EditTodoAction struct {
	ID       int
	Title    *string
	Priority *TodoPriority
	Due      *string
	Tags     *[]string
}

func (EditTodoAction) isTodoAction() {}

// RemoveTodoAction deletes an existing task by ID.
type RemoveTodoAction struct {
	ID int
}

func (RemoveTodoAction) isTodoAction() {}

// ClearDoneTodosAction deletes all completed tasks from the board.
type ClearDoneTodosAction struct{}

func (ClearDoneTodosAction) isTodoAction() {}

type todoAIWireAction struct {
	Op       string   `json:"op"`
	ID       int      `json:"id,omitempty"`
	Title    *string  `json:"title,omitempty"`
	Priority *string  `json:"priority,omitempty"`
	Due      *string  `json:"due,omitempty"`
	Tags     []string `json:"tags,omitempty"`
}

type todoAIWireResponse struct {
	Reply   string             `json:"reply"`
	Actions []todoAIWireAction `json:"actions"`
}

type todoAIResponse struct {
	Reply    string
	Actions  []TodoAction
	Warnings []string
}

func formatTodoBoardForPrompt(board TodoBoard, groupMode bool, now time.Time) string {
	shNow := now.In(shanghaiLoc)
	scope := "personal"
	if groupMode {
		scope = "group"
	}
	var b strings.Builder
	fmt.Fprintf(&b, "<current-time>%s (%s)</current-time>\n", shNow.Format(time.RFC3339), shNow.Weekday().String())
	fmt.Fprintf(&b, "<todo-list scope=%q count=%d>\n", scope, len(board.items))
	if len(board.items) == 0 {
		b.WriteString("(empty)\n")
	} else {
		for _, it := range sortTodoItems(board.items, true) {
			status := "pending"
			if it.Done {
				status = "done"
			}
			lineJSON, err := json.Marshal(struct {
				ID       int          `json:"id"`
				Status   string       `json:"status"`
				Title    string       `json:"title"`
				Priority TodoPriority `json:"priority,omitempty"`
				Due      string       `json:"due,omitempty"`
				Tags     []string     `json:"tags,omitempty"`
			}{
				ID:       it.ID,
				Status:   status,
				Title:    it.Title,
				Priority: it.Priority,
				Due:      it.Due,
				Tags:     it.Tags,
			})
			if err != nil {
				continue
			}
			b.Write(lineJSON)
			b.WriteByte('\n')
		}
	}
	b.WriteString("</todo-list>")
	return b.String()
}

func todoAgentSystemPrompt(loc i18n.Locale, extractMode, splitMode bool) string {
	if loc == i18n.En {
		var extra string
		switch {
		case extractMode:
			extra = "\nSpecial requirement: extract concrete actionable todo items from the text, chat log, or image provided, deduplicate them, and add them with add actions."
		case splitMode:
			extra = "\nSpecial requirement: break the specified parent todo down into 3-6 concrete, independent subtasks added via add actions without deleting the parent unless explicitly asked."
		}
		return `You are a smart Todo List assistant. You MUST output only one valid JSON object (no prose outside optional Markdown fences) with this exact schema:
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
4. For edit actions, only include fields that change; pass "" to clear due.` + extra
	}
	var extra string
	switch {
	case extractMode:
		extra = "\n特别要求：从用户提供的文本、聊天记录或图片中精准提炼可执行待办事项，去重后用 add 动作加入清单。"
	case splitMode:
		extra = "\n特别要求：将指定编号的父任务拆解为 3~6 个具体、可独立推进的子步骤并用 add 动作添加，可保留或更新原任务备注/标签，但不要擅自删除原任务（除非用户明确要求）。"
	}
	return `你是用户的智能待办清单（Todo List）助手。你必须只输出一个合法 JSON 对象（不要包含 Markdown 围栏以外的多余解释），格式严格如下：
{
  "reply": "给用户的简洁中文反馈",
  "actions": [
    {"op": "add", "title": "任务标题", "priority": "high|med|low|", "due": "YYYY-MM-DD 或 YYYY-MM-DD HH:MM", "tags": ["标签"]},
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
4. edit 动作中只传需要修改的字段；若要清空 due，传 ""。` + extra
}

func todoAdvisorySystemPrompt(loc i18n.Locale, mode string) string {
	switch mode {
	case "plan":
		return i18n.ByLocale(loc,
			"你是高效的时间管理与任务规划助手。请结合 <current-time> 与 <todo-list> 中的未完成事项，按紧急重要度、截止时间与依赖关系排出今日/近期执行顺序，给出每一步的简短行动建议，使用简洁分点列表（不要输出 Markdown 表格），语言简洁清晰（中文）。",
			"You are an efficient task-planning assistant. Using <current-time> and pending items in <todo-list>, prioritize today's/upcoming execution order by urgency, deadlines, and dependencies with brief next-step advice using clean bullet points (no Markdown tables) in English.",
		)
	case "review":
		return i18n.ByLocale(loc,
			"你是效率复盘教练。请结合 <current-time> 与 <todo-list> 中的已完成与未完成待办，总结当前推进亮点、识别逾期/堆积瓶颈，并给出 2~3 条可落地的下一步建议，使用简洁分点列表（中文）。",
			"You are a productivity coach. Review completed and pending items in <todo-list> against <current-time>, highlight progress, flag overdue bottlenecks, and give 2-3 concrete next steps using clean bullet points in English.",
		)
	default:
		return i18n.ByLocale(loc,
			"你是用户的智能待办清单助手。请严格基于 <current-time> 与 <todo-list> 中的真实任务条目，用简洁清晰的中文分点回答用户的问题。",
			"You are a smart Todo List assistant. Answer concisely in English using clean bullet points based strictly on <current-time> and real items in <todo-list>.",
		)
	}
}

func extractJSONObject(raw string) (string, bool) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return "", false
	}
	if strings.HasPrefix(trimmed, "{") && strings.HasSuffix(trimmed, "}") && json.Valid([]byte(trimmed)) {
		return trimmed, true
	}

	search := trimmed
	for {
		_, rest, ok := strings.Cut(search, "```")
		if !ok {
			break
		}
		block, afterEnd, ok := strings.Cut(rest, "```")
		if !ok {
			break
		}
		if nl := strings.IndexByte(block, '\n'); nl >= 0 && !strings.HasPrefix(strings.TrimSpace(block[:nl]), "{") {
			block = block[nl+1:]
		}
		candidate := strings.TrimSpace(block)
		if strings.HasPrefix(candidate, "{") && json.Valid([]byte(candidate)) {
			return candidate, true
		}
		search = afterEnd
	}

	// Single-pass O(N) bracket scanner: validates top-level balanced objects immediately and,
	// if unclosed leading '{' prevented depth from returning to 0, falls back to the outermost
	// balanced candidate in strictly linear time (no quadratic re-scan on adversarial "{{{{").
	type jsonSpan struct {
		start, end int
	}
	var braceStarts []int
	var candidates []jsonSpan
	inString := false
	escaped := false

	for i := 0; i < len(trimmed); i++ {
		ch := trimmed[i]
		if inString {
			if escaped {
				escaped = false
				continue
			}
			if ch == '\\' {
				escaped = true
				continue
			}
			if ch == '"' {
				inString = false
			}
			continue
		}
		switch ch {
		case '"':
			if len(braceStarts) > 0 {
				inString = true
			}
		case '{':
			braceStarts = append(braceStarts, i)
		case '}':
			if len(braceStarts) == 0 {
				continue
			}
			start := braceStarts[len(braceStarts)-1]
			braceStarts = braceStarts[:len(braceStarts)-1]
			if len(braceStarts) == 0 {
				candidate := trimmed[start : i+1]
				if json.Valid([]byte(candidate)) {
					return candidate, true
				}
			} else {
				candidates = append(candidates, jsonSpan{start: start, end: i + 1})
			}
		}
	}

	// Scan unmatched-depth candidates from largest/outermost downwards.
	for _, span := range slices.Backward(candidates) {
		candidate := trimmed[span.start:span.end]
		if json.Valid([]byte(candidate)) {
			return candidate, true
		}
	}
	return "", false
}

func parseTodoWireAction(loc i18n.Locale, act todoAIWireAction) (TodoAction, string) {
	op := strings.ToLower(strings.TrimSpace(act.Op))
	switch op {
	case "add":
		var prio TodoPriority
		if act.Priority != nil {
			prio, _ = parseTodoPriority(*act.Priority)
		}
		title := ""
		if act.Title != nil {
			title = *act.Title
		}
		due := ""
		if act.Due != nil {
			due = *act.Due
		}
		return AddTodoAction{
			Title:    title,
			Priority: prio,
			Due:      due,
			Tags:     act.Tags,
		}, ""
	case "done":
		return SetTodoDoneAction{ID: act.ID, Done: true}, ""
	case "undone":
		return SetTodoDoneAction{ID: act.ID, Done: false}, ""
	case "edit":
		var titlePtr *string
		if act.Title != nil && strings.TrimSpace(*act.Title) != "" {
			t := *act.Title
			titlePtr = &t
		}
		var prioPtr *TodoPriority
		if act.Priority != nil {
			rawPrio := strings.TrimSpace(*act.Priority)
			if rawPrio == "" {
				var cleared TodoPriority
				prioPtr = &cleared
			} else if p, ok := parseTodoPriority(rawPrio); ok {
				prioPtr = &p
			}
		}
		var tagsPtr *[]string
		if act.Tags != nil {
			t := act.Tags
			tagsPtr = &t
		}
		return EditTodoAction{
			ID:       act.ID,
			Title:    titlePtr,
			Priority: prioPtr,
			Due:      act.Due,
			Tags:     tagsPtr,
		}, ""
	case "remove", "delete", "rm":
		return RemoveTodoAction{ID: act.ID}, ""
	case "clear_done":
		return ClearDoneTodosAction{}, ""
	default:
		if op == "" {
			return nil, ""
		}
		return nil, fmt.Sprintf(i18n.ByLocale(loc, "已忽略未知动作：%s", "ignored unknown action: %s"), op)
	}
}

func parseTodoAIResponse(loc i18n.Locale, raw string) (todoAIResponse, bool) {
	obj, ok := extractJSONObject(raw)
	if !ok {
		return todoAIResponse{}, false
	}
	var wire todoAIWireResponse
	if err := json.Unmarshal([]byte(obj), &wire); err != nil {
		return todoAIResponse{}, false
	}
	if strings.TrimSpace(wire.Reply) == "" && wire.Actions == nil {
		return todoAIResponse{}, false
	}
	actions := make([]TodoAction, 0, len(wire.Actions))
	var warnings []string
	for _, w := range wire.Actions {
		act, warn := parseTodoWireAction(loc, w)
		if warn != "" {
			warnings = append(warnings, warn)
		}
		if act != nil {
			actions = append(actions, act)
		}
	}
	return todoAIResponse{
		Reply:    wire.Reply,
		Actions:  actions,
		Warnings: warnings,
	}, true
}

func applyTodoActionsLocale(loc i18n.Locale, board *TodoBoard, actions []TodoAction, actor string, now time.Time) (logs, warnings []string, changed bool) {
	for _, rawAct := range actions {
		switch act := rawAct.(type) {
		case AddTodoAction:
			it, err := board.AddLocale(loc, act.Title, act.Priority, act.Due, act.Tags, actor, now)
			if err != nil {
				warnings = append(warnings, model.UserErrorMessage(err))
				continue
			}
			changed = true
			logs = append(logs, fmt.Sprintf("➕ #%d %s", it.ID, it.Title))

		case SetTodoDoneAction:
			prev, found := board.Find(act.ID)
			if !found {
				if act.Done {
					warnings = append(warnings, fmt.Sprintf(i18n.ByLocale(loc, "待办 #%d 不存在，跳过完成操作", "Todo #%d not found; skipped done"), act.ID))
				} else {
					warnings = append(warnings, fmt.Sprintf(i18n.ByLocale(loc, "待办 #%d 不存在，跳过恢复未完成操作", "Todo #%d not found; skipped reopen"), act.ID))
				}
				continue
			}
			it, _ := board.SetDone(act.ID, act.Done, now)
			if prev.Done == it.Done && (prev.DoneAt != nil) == (it.DoneAt != nil) {
				continue
			}
			changed = true
			icon := "✅"
			if !act.Done {
				icon = "↩️"
			}
			logs = append(logs, fmt.Sprintf("%s #%d %s", icon, it.ID, it.Title))

		case EditTodoAction:
			prev, found := board.Find(act.ID)
			if !found {
				warnings = append(warnings, fmt.Sprintf(i18n.ByLocale(loc, "待办 #%d 不存在，跳过编辑操作", "Todo #%d not found; skipped edit"), act.ID))
				continue
			}
			it, _ := board.Edit(act.ID, act.Title, act.Priority, act.Due, act.Tags)
			if todoItemsContentEqual(prev, it) {
				continue
			}
			changed = true
			logs = append(logs, fmt.Sprintf("✏️ #%d %s", it.ID, it.Title))

		case RemoveTodoAction:
			it, ok := board.Remove(act.ID)
			if !ok {
				warnings = append(warnings, fmt.Sprintf(i18n.ByLocale(loc, "待办 #%d 不存在，跳过删除操作", "Todo #%d not found; skipped remove"), act.ID))
				continue
			}
			changed = true
			logs = append(logs, fmt.Sprintf("🗑️ #%d %s", it.ID, it.Title))

		case ClearDoneTodosAction:
			n := board.ClearDone()
			if n > 0 {
				changed = true
				logs = append(logs, fmt.Sprintf(i18n.ByLocale(loc, "🧹 清理了 %d 条已完成待办", "🧹 Cleared %d completed todos"), n))
			}
		}
	}
	return logs, warnings, changed
}

func todoItemsContentEqual(a, b TodoItem) bool {
	return a.Title == b.Title &&
		a.Priority == b.Priority &&
		a.Due == b.Due &&
		slices.Equal(a.Tags, b.Tags)
}
