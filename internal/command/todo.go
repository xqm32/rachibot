package command

import (
	"cmp"
	"encoding/json"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode"
	"unicode/utf8"

	"github.com/xqm32/rachibot/internal/model"
)

const (
	maxTodoItems     = 100
	maxTodoTitleLen  = 200
	maxTodoModelHops = 42
)

// TodoPriority represents the urgency level of a todo item.
type TodoPriority string

// Priority levels ordered from highest urgency to lowest.
const (
	TodoPrioHigh TodoPriority = "high"
	TodoPrioMed  TodoPriority = "med"
	TodoPrioLow  TodoPriority = "low"
)

// TodoMode encodes the exact lifecycle behavior of an AI todo request without
// boolean blindness.
type TodoMode uint8

// Todo AI evaluation modes.
const (
	TodoModeAdvise TodoMode = iota
	TodoModePreview
	TodoModeApply
)

// TodoItem represents a single task entry stored in a TodoBoard.
type TodoItem struct {
	ID        int          `json:"id"`
	Title     string       `json:"title"`
	Done      bool         `json:"done"`
	Priority  TodoPriority `json:"priority,omitempty"`
	Due       string       `json:"due,omitempty"`
	Tags      []string     `json:"tags,omitempty"`
	CreatedBy string       `json:"createdBy,omitempty"`
	CreatedAt time.Time    `json:"createdAt"`
	DoneAt    *time.Time   `json:"doneAt,omitempty"`
}

// TodoBoard encapsulates an ordered list of tasks and maintains monotonic ID,
// capacity, and normalization invariants across mutations.
type TodoBoard struct {
	nextID int
	items  []TodoItem
}

type todoBoardWire struct {
	NextID int        `json:"nextId"`
	Items  []TodoItem `json:"items"`
}

// MarshalJSON encodes TodoBoard into the Redis-compatible {"nextId":..., "items":[...]} schema.
func (b TodoBoard) MarshalJSON() ([]byte, error) {
	b.normalize()
	return json.Marshal(todoBoardWire{
		NextID: b.nextID,
		Items:  b.items,
	})
}

// UnmarshalJSON decodes TodoBoard from JSON and enforces its monotonic ID invariant.
func (b *TodoBoard) UnmarshalJSON(data []byte) error {
	var wire todoBoardWire
	if err := json.Unmarshal(data, &wire); err != nil {
		return err
	}
	b.nextID = wire.NextID
	b.items = wire.Items
	b.normalize()
	return nil
}

// NextID returns the next monotonic task ID to be assigned.
func (b TodoBoard) NextID() int {
	b.normalize()
	return b.nextID
}

// Len returns the number of tasks stored on the board.
func (b TodoBoard) Len() int {
	return len(b.items)
}

// Items returns a defensive shallow copy of the tasks stored on the board.
func (b TodoBoard) Items() []TodoItem {
	return slices.Clone(b.items)
}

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

// Optional models an explicit optional field without nil pointers or boolean flags.
type Optional[T any] struct {
	Set   bool
	Value T
}

// Some constructs an Optional carrying v.
func Some[T any](v T) Optional[T] {
	return Optional[T]{Set: true, Value: v}
}

// None constructs an unset Optional.
func None[T any]() Optional[T] {
	return Optional[T]{}
}

// EditTodoAction modifies selected fields of an existing task.
type EditTodoAction struct {
	ID       int
	Title    Optional[string]
	Priority Optional[TodoPriority]
	Due      Optional[string]
	Tags     Optional[[]string]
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
	Title    string   `json:"title,omitempty"`
	Priority string   `json:"priority,omitempty"`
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

func (b *TodoBoard) normalize() {
	maxID := 0
	for _, it := range b.items {
		if it.ID > maxID {
			maxID = it.ID
		}
	}
	if b.nextID <= maxID {
		b.nextID = maxID + 1
	}
	if b.nextID < 1 {
		b.nextID = 1
	}
}

func cleanTodoTags(tags []string) []string {
	if len(tags) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(tags))
	out := make([]string, 0, len(tags))
	for _, t := range tags {
		cleaned := strings.TrimSpace(strings.TrimPrefix(t, "#"))
		if cleaned == "" {
			continue
		}
		cleaned = model.TruncateRunes(cleaned, 24)
		lower := strings.ToLower(cleaned)
		if _, dup := seen[lower]; dup {
			continue
		}
		seen[lower] = struct{}{}
		out = append(out, cleaned)
		if len(out) >= 6 {
			break
		}
	}
	if len(out) == 0 {
		return nil
	}
	return out
}

func normalizeTodoTitle(raw string) string {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return ""
	}
	return model.TruncateRunes(trimmed, maxTodoTitleLen)
}

func normalizeTodoDue(raw string) string {
	return model.TruncateRunes(strings.TrimSpace(raw), 40)
}

// Add appends a new pending item to the board with a monotonic ID.
func (b *TodoBoard) Add(title string, prio TodoPriority, due string, tags []string, by string, now time.Time) (TodoItem, error) {
	b.normalize()
	cleaned := normalizeTodoTitle(title)
	if cleaned == "" {
		return TodoItem{}, model.ErrBadInput("待办内容不能为空")
	}
	if len(b.items) >= maxTodoItems {
		return TodoItem{}, model.ErrBadInput(fmt.Sprintf("待办列表已达上限（最多 %d 条），请先清理已完成条目：/xtodo clear", maxTodoItems))
	}
	item := TodoItem{
		ID:        b.nextID,
		Title:     cleaned,
		Priority:  prio,
		Due:       normalizeTodoDue(due),
		Tags:      cleanTodoTags(tags),
		CreatedBy: strings.TrimSpace(by),
		CreatedAt: now.UTC(),
	}
	b.nextID++
	b.items = append(b.items, item)
	return item, nil
}

// Find returns the item matching id if present.
func (b *TodoBoard) Find(id int) (TodoItem, bool) {
	for _, it := range b.items {
		if it.ID == id {
			return it, true
		}
	}
	return TodoItem{}, false
}

// SetDone updates the completion state of the item matching id.
func (b *TodoBoard) SetDone(id int, done bool, now time.Time) (TodoItem, bool) {
	for i := range b.items {
		if b.items[i].ID != id {
			continue
		}
		b.items[i].Done = done
		if done {
			ts := now.UTC()
			b.items[i].DoneAt = &ts
		} else {
			b.items[i].DoneAt = nil
		}
		return b.items[i], true
	}
	return TodoItem{}, false
}

// Remove deletes the item matching id from the board.
func (b *TodoBoard) Remove(id int) (TodoItem, bool) {
	for i := range b.items {
		if b.items[i].ID == id {
			removed := b.items[i]
			b.items = slices.Delete(b.items, i, i+1)
			return removed, true
		}
	}
	return TodoItem{}, false
}

// Edit updates selected fields on the item matching id.
func (b *TodoBoard) Edit(
	id int,
	title Optional[string],
	prio Optional[TodoPriority],
	due Optional[string],
	tags Optional[[]string],
) (TodoItem, bool) {
	for i := range b.items {
		if b.items[i].ID != id {
			continue
		}
		if title.Set {
			if cleaned := normalizeTodoTitle(title.Value); cleaned != "" {
				b.items[i].Title = cleaned
			}
		}
		if prio.Set {
			b.items[i].Priority = prio.Value
		}
		if due.Set {
			b.items[i].Due = normalizeTodoDue(due.Value)
		}
		if tags.Set {
			b.items[i].Tags = cleanTodoTags(tags.Value)
		}
		return b.items[i], true
	}
	return TodoItem{}, false
}

// MergeTodoBoards performs an MRDT-style 3-way merge across base (lowest common ancestor),
// local mutations, and a concurrently modified remote TodoBoard, preserving monotonic IDs,
// disjoint updates, and concurrent item additions without duplicate IDs.
func MergeTodoBoards(base, local, remote TodoBoard) TodoBoard {
	base.normalize()
	local.normalize()
	remote.normalize()

	baseByID := indexTodoItems(base.items)
	localByID := indexTodoItems(local.items)
	remoteByID := indexTodoItems(remote.items)

	nextID := max(base.nextID, local.nextID, remote.nextID)
	seen := make(map[int]struct{}, len(remote.items)+len(local.items))
	merged := make([]TodoItem, 0, len(remote.items)+len(local.items))

	// 1. Reconcile items present in remote (either inherited from base or newly added in remote).
	for _, rItem := range remote.items {
		bItem, inBase := baseByID[rItem.ID]
		lItem, inLocal := localByID[rItem.ID]

		if !inBase {
			seen[rItem.ID] = struct{}{}
			merged = append(merged, cloneTodoItem(rItem))
			continue
		}
		if !inLocal {
			// Deleted in local: delete wins iff untouched in remote; update wins on concurrent edit.
			if todoItemEqual(bItem, rItem) {
				continue
			}
			seen[rItem.ID] = struct{}{}
			merged = append(merged, cloneTodoItem(rItem))
			continue
		}
		seen[rItem.ID] = struct{}{}
		merged = append(merged, mergeTodoItem3Way(bItem, lItem, rItem))
	}

	// 2. Append items modified or newly added only in local.
	for _, lItem := range local.items {
		bItem, inBase := baseByID[lItem.ID]
		_, inRemote := remoteByID[lItem.ID]
		if inBase && inRemote {
			continue // already 3-way merged in Pass 1
		}
		if inBase {
			// Deleted in remote: keep only if concurrently edited in local.
			if todoItemEqual(bItem, lItem) {
				continue
			}
			if _, used := seen[lItem.ID]; !used {
				seen[lItem.ID] = struct{}{}
				merged = append(merged, cloneTodoItem(lItem))
			}
			continue
		}
		// New item added concurrently in local: remap ID only if colliding with a remote item.
		item := cloneTodoItem(lItem)
		if _, used := seen[item.ID]; used || item.ID <= 0 {
			item.ID = nextID
			nextID++
		}
		seen[item.ID] = struct{}{}
		if item.ID >= nextID {
			nextID = item.ID + 1
		}
		merged = append(merged, item)
	}

	out := TodoBoard{nextID: nextID, items: merged}
	out.normalize()
	return out
}

func indexTodoItems(items []TodoItem) map[int]TodoItem {
	out := make(map[int]TodoItem, len(items))
	for _, it := range items {
		out[it.ID] = it
	}
	return out
}

func cloneTodoItem(it TodoItem) TodoItem {
	cp := it
	cp.Tags = slices.Clone(it.Tags)
	if it.DoneAt != nil {
		ts := *it.DoneAt
		cp.DoneAt = &ts
	}
	return cp
}

func todoBoardsEqual(a, b TodoBoard) bool {
	if a.NextID() != b.NextID() || len(a.items) != len(b.items) {
		return false
	}
	for i := range a.items {
		if !todoItemEqual(a.items[i], b.items[i]) {
			return false
		}
	}
	return true
}

func todoItemEqual(a, b TodoItem) bool {
	if a.ID != b.ID || a.Title != b.Title || a.Done != b.Done ||
		a.Priority != b.Priority || a.Due != b.Due || a.CreatedBy != b.CreatedBy ||
		!a.CreatedAt.Equal(b.CreatedAt) || !slices.Equal(a.Tags, b.Tags) {
		return false
	}
	if (a.DoneAt == nil) != (b.DoneAt == nil) {
		return false
	}
	if a.DoneAt != nil && !a.DoneAt.Equal(*b.DoneAt) {
		return false
	}
	return true
}

func mergeTodoItem3Way(b, l, r TodoItem) TodoItem {
	out := cloneTodoItem(r)

	// Title: 3-way pick; deterministic tie-break on conflict.
	if l.Title != b.Title && r.Title == b.Title {
		out.Title = l.Title
	} else if l.Title != b.Title && r.Title != b.Title && l.Title > r.Title {
		out.Title = l.Title
	}

	// Priority: 3-way pick; higher urgency wins on concurrent conflict.
	if l.Priority != b.Priority && r.Priority == b.Priority {
		out.Priority = l.Priority
	} else if l.Priority != b.Priority && r.Priority != b.Priority &&
		todoPriorityRank(l.Priority) < todoPriorityRank(r.Priority) {
		out.Priority = l.Priority
	}

	// Due: 3-way pick; lexicographically earlier non-empty due wins on conflict.
	if l.Due != b.Due && r.Due == b.Due {
		out.Due = l.Due
	} else if l.Due != b.Due && r.Due != b.Due && l.Due != "" && (r.Due == "" || l.Due < r.Due) {
		out.Due = l.Due
	}

	// Tags: commutative OR-set join over (base ∪ additions) \ removals.
	out.Tags = mergeTodoTags3Way(b.Tags, l.Tags, r.Tags)

	// Done/DoneAt: 3-way pick; later DoneAt wins on concurrent toggle.
	if l.Done != b.Done && r.Done == b.Done {
		out.Done = l.Done
		if l.DoneAt != nil {
			ts := *l.DoneAt
			out.DoneAt = &ts
		} else {
			out.DoneAt = nil
		}
	} else if l.Done != b.Done && r.Done != b.Done {
		var lts, rts time.Time
		if l.DoneAt != nil {
			lts = *l.DoneAt
		}
		if r.DoneAt != nil {
			rts = *r.DoneAt
		}
		if lts.After(rts) || (lts.Equal(rts) && l.Done && !r.Done) {
			out.Done = l.Done
			if l.DoneAt != nil {
				ts := *l.DoneAt
				out.DoneAt = &ts
			} else {
				out.DoneAt = nil
			}
		}
	}
	return out
}

func mergeTodoTags3Way(base, local, remote []string) []string {
	toSet := func(tags []string) map[string]struct{} {
		m := make(map[string]struct{}, len(tags))
		for _, t := range tags {
			m[t] = struct{}{}
		}
		return m
	}
	bSet, lSet, rSet := toSet(base), toSet(local), toSet(remote)
	var combined []string
	seen := make(map[string]struct{}, len(local)+len(remote))
	add := func(t string) {
		if _, ok := seen[t]; !ok {
			seen[t] = struct{}{}
			combined = append(combined, t)
		}
	}
	for _, t := range remote {
		if _, inB := bSet[t]; !inB {
			add(t) // added by remote
			continue
		}
		if _, inL := lSet[t]; inL {
			add(t) // kept by both
		}
	}
	for _, t := range local {
		if _, inB := bSet[t]; !inB {
			add(t) // added by local
			continue
		}
		if _, inR := rSet[t]; inR {
			add(t) // kept by both
		}
	}
	return cleanTodoTags(combined)
}

// ClearDone removes all completed items and returns the count removed.
func (b *TodoBoard) ClearDone() int {
	kept := make([]TodoItem, 0, len(b.items))
	removed := 0
	for _, it := range b.items {
		if it.Done {
			removed++
			continue
		}
		kept = append(kept, it)
	}
	b.items = kept
	return removed
}

// ClearAll removes all items while preserving NextID and returns the count removed.
func (b *TodoBoard) ClearAll() int {
	b.normalize()
	removed := len(b.items)
	b.items = nil
	return removed
}

// Counts returns the number of pending and completed items on the board.
func (b *TodoBoard) Counts() (pending, done int) {
	for _, it := range b.items {
		if it.Done {
			done++
		} else {
			pending++
		}
	}
	return pending, done
}

func parseTodoPriority(raw string) (TodoPriority, bool) {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "high", "h", "p1", "1", "高":
		return TodoPrioHigh, true
	case "med", "medium", "m", "p2", "2", "中":
		return TodoPrioMed, true
	case "low", "l", "p3", "3", "低":
		return TodoPrioLow, true
	case "none", "clear", "0", "无":
		return "", true
	default:
		return "", false
	}
}

func parseTodoIDs(raw string) ([]int, error) {
	fields := strings.FieldsFunc(raw, func(r rune) bool {
		return unicode.IsSpace(r) || r == ',' || r == '，' || r == '、'
	})
	if len(fields) == 0 {
		return nil, model.ErrBadInput("请提供待办编号")
	}
	seen := make(map[int]struct{}, len(fields))
	ids := make([]int, 0, len(fields))
	for _, f := range fields {
		cleaned := strings.TrimPrefix(strings.TrimSpace(f), "#")
		id, err := strconv.Atoi(cleaned)
		if err != nil || id <= 0 {
			return nil, model.ErrBadInput(fmt.Sprintf("无效的待办编号：%s（需为正整数，如 1 或 1 2）", f))
		}
		if _, dup := seen[id]; dup {
			continue
		}
		seen[id] = struct{}{}
		ids = append(ids, id)
	}
	return ids, nil
}

func todoPriorityRank(p TodoPriority) int {
	switch p {
	case TodoPrioHigh:
		return 0
	case TodoPrioMed:
		return 1
	case TodoPrioLow:
		return 2
	default:
		return 3
	}
}

func todoPriorityBadge(p TodoPriority) string {
	switch p {
	case TodoPrioHigh:
		return "🔴"
	case TodoPrioMed:
		return "🟡"
	case TodoPrioLow:
		return "🟢"
	default:
		return ""
	}
}

func todoDueBadge(due string, done bool, now time.Time) string {
	if due == "" {
		return ""
	}
	overdue := false
	if !done && len(due) >= len("2006-01-02") {
		if dueDate, err := time.ParseInLocation("2006-01-02", due[:10], shanghaiLoc); err == nil {
			today := now.In(shanghaiLoc).Format("2006-01-02")
			if dueDate.Format("2006-01-02") < today {
				overdue = true
			}
		}
	}
	if overdue {
		return "📅 " + due + " ⚠️已逾期"
	}
	return "📅 " + due
}

func formatTodoItemLine(it TodoItem, now time.Time) string {
	status := "⬜"
	if it.Done {
		status = "✅"
	}
	var b strings.Builder
	fmt.Fprintf(&b, "%s #%d ", status, it.ID)
	if badge := todoPriorityBadge(it.Priority); badge != "" {
		b.WriteString(badge)
		b.WriteByte(' ')
	}
	b.WriteString(it.Title)
	var meta []string
	if dueStr := todoDueBadge(it.Due, it.Done, now); dueStr != "" {
		meta = append(meta, dueStr)
	}
	for _, tag := range it.Tags {
		meta = append(meta, "["+tag+"]")
	}
	if len(meta) > 0 {
		b.WriteString(" · ")
		b.WriteString(strings.Join(meta, " "))
	}
	return b.String()
}

func sortTodoItems(items []TodoItem, pendingFirst bool) []TodoItem {
	out := slices.Clone(items)
	slices.SortStableFunc(out, func(a, b TodoItem) int {
		if pendingFirst && a.Done != b.Done {
			if !a.Done {
				return -1
			}
			return 1
		}
		if a.Done && b.Done {
			return cmp.Compare(b.ID, a.ID)
		}
		if r := cmp.Compare(todoPriorityRank(a.Priority), todoPriorityRank(b.Priority)); r != 0 {
			return r
		}
		if (a.Due != "") != (b.Due != "") {
			if a.Due != "" {
				return -1
			}
			return 1
		}
		if a.Due != "" && b.Due != "" {
			if d := cmp.Compare(a.Due, b.Due); d != 0 {
				return d
			}
		}
		return cmp.Compare(a.ID, b.ID)
	})
	return out
}

func formatTodoBoard(board TodoBoard, filter string, groupMode bool, now time.Time) string {
	pendingCount, doneCount := board.Counts()
	title := "📋 待办清单"
	if groupMode {
		title = "📋 群待办清单"
	}
	if len(board.items) == 0 {
		return title + "（空）\n添加示例：/xtodo add 买牛奶 · /xtodo ai 帮我把周报和交水电费加进待办"
	}

	var filtered []TodoItem
	switch filter {
	case "done":
		for _, it := range sortTodoItems(board.items, false) {
			if it.Done {
				filtered = append(filtered, it)
			}
		}
	case "all":
		filtered = sortTodoItems(board.items, true)
	default:
		for _, it := range sortTodoItems(board.items, true) {
			if !it.Done {
				filtered = append(filtered, it)
			}
		}
	}

	if len(filtered) == 0 {
		switch filter {
		case "done":
			return fmt.Sprintf("%s（暂无已完成条目，当前 %d 条未完成）\n查看未完成：/xtodo", title, pendingCount)
		default:
			return fmt.Sprintf("%s（全部 %d 条已完成 🎉）\n查看全部：/xtodo all · 清理已完成：/xtodo clear", title, doneCount)
		}
	}

	lines := []string{fmt.Sprintf("%s（%d 未完成 / %d 已完成）", title, pendingCount, doneCount)}
	for _, it := range filtered {
		lines = append(lines, formatTodoItemLine(it, now))
	}
	lines = append(lines, "💡 常用：/xtodo done <编号> · /xtodo ai <指令> · /xtodo plan · /xtodo model")
	return strings.Join(lines, "\n")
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

func todoAgentSystemPrompt(extractMode, splitMode bool) string {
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

func todoAdvisorySystemPrompt(mode string) string {
	switch mode {
	case "plan":
		return "你是高效的时间管理与任务规划助手。请结合 <current-time> 与 <todo-list> 中的未完成事项，按紧急重要度、截止时间与依赖关系排出今日/近期执行顺序，给出每一步的简短行动建议，语言简洁清晰（中文）。"
	case "review":
		return "你是效率复盘教练。请结合 <current-time> 与 <todo-list> 中的已完成与未完成待办，总结当前推进亮点、识别逾期/堆积瓶颈，并给出 2~3 条可落地的下一步建议（中文）。"
	default:
		return "你是用户的智能待办清单助手。请严格基于 <current-time> 与 <todo-list> 中的真实任务条目，用简洁清晰的中文回答用户的问题。"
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
		start := strings.Index(search, "```")
		if start < 0 {
			break
		}
		rest := search[start+3:]
		if nl := strings.IndexByte(rest, '\n'); nl >= 0 {
			rest = rest[nl+1:]
		}
		end := strings.Index(rest, "```")
		if end < 0 {
			break
		}
		candidate := strings.TrimSpace(rest[:end])
		if strings.HasPrefix(candidate, "{") && json.Valid([]byte(candidate)) {
			return candidate, true
		}
		search = rest[end+3:]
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

func parseTodoWireAction(act todoAIWireAction) (TodoAction, string) {
	op := strings.ToLower(strings.TrimSpace(act.Op))
	switch op {
	case "add":
		prio, _ := parseTodoPriority(act.Priority)
		due := ""
		if act.Due != nil {
			due = *act.Due
		}
		return AddTodoAction{
			Title:    act.Title,
			Priority: prio,
			Due:      due,
			Tags:     act.Tags,
		}, ""
	case "done":
		return SetTodoDoneAction{ID: act.ID, Done: true}, ""
	case "undone":
		return SetTodoDoneAction{ID: act.ID, Done: false}, ""
	case "edit":
		var titleOpt Optional[string]
		if strings.TrimSpace(act.Title) != "" {
			titleOpt = Some(act.Title)
		}
		var prioOpt Optional[TodoPriority]
		if act.Priority != "" {
			if p, ok := parseTodoPriority(act.Priority); ok {
				prioOpt = Some(p)
			}
		}
		var dueOpt Optional[string]
		if act.Due != nil {
			dueOpt = Some(*act.Due)
		}
		var tagsOpt Optional[[]string]
		if act.Tags != nil {
			tagsOpt = Some(act.Tags)
		}
		return EditTodoAction{
			ID:       act.ID,
			Title:    titleOpt,
			Priority: prioOpt,
			Due:      dueOpt,
			Tags:     tagsOpt,
		}, ""
	case "remove", "delete", "rm":
		return RemoveTodoAction{ID: act.ID}, ""
	case "clear_done":
		return ClearDoneTodosAction{}, ""
	default:
		if op == "" {
			return nil, ""
		}
		return nil, fmt.Sprintf("忽略未知动作：%s", op)
	}
}

func parseTodoAIResponse(raw string) (todoAIResponse, bool) {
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
		act, warn := parseTodoWireAction(w)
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

func applyTodoActions(board *TodoBoard, actions []TodoAction, actor string, now time.Time) (logs, warnings []string, changed bool) {
	for _, rawAct := range actions {
		switch act := rawAct.(type) {
		case AddTodoAction:
			it, err := board.Add(act.Title, act.Priority, act.Due, act.Tags, actor, now)
			if err != nil {
				warnings = append(warnings, model.UserErrorMessage(err))
				continue
			}
			changed = true
			logs = append(logs, fmt.Sprintf("➕ #%d %s", it.ID, it.Title))

		case SetTodoDoneAction:
			it, ok := board.SetDone(act.ID, act.Done, now)
			if !ok {
				if act.Done {
					warnings = append(warnings, fmt.Sprintf("待办 #%d 不存在，跳过完成操作", act.ID))
				} else {
					warnings = append(warnings, fmt.Sprintf("待办 #%d 不存在，跳过恢复未完成操作", act.ID))
				}
				continue
			}
			changed = true
			icon := "✅"
			if !act.Done {
				icon = "↩️"
			}
			logs = append(logs, fmt.Sprintf("%s #%d %s", icon, it.ID, it.Title))

		case EditTodoAction:
			it, ok := board.Edit(act.ID, act.Title, act.Priority, act.Due, act.Tags)
			if !ok {
				warnings = append(warnings, fmt.Sprintf("待办 #%d 不存在，跳过编辑操作", act.ID))
				continue
			}
			changed = true
			logs = append(logs, fmt.Sprintf("✏️ #%d %s", it.ID, it.Title))

		case RemoveTodoAction:
			it, ok := board.Remove(act.ID)
			if !ok {
				warnings = append(warnings, fmt.Sprintf("待办 #%d 不存在，跳过删除操作", act.ID))
				continue
			}
			changed = true
			logs = append(logs, fmt.Sprintf("🗑️ #%d %s", it.ID, it.Title))

		case ClearDoneTodosAction:
			n := board.ClearDone()
			if n > 0 {
				changed = true
				logs = append(logs, fmt.Sprintf("🧹 清理了 %d 条已完成待办", n))
			}
		}
	}
	return logs, warnings, changed
}

func normalizeTodoModelSpec(raw string) (spec string, isDirect bool, err error) {
	cleaned := strings.TrimSpace(raw)
	cleaned = strings.TrimPrefix(cleaned, "/")
	if cleaned == "" {
		return "", false, model.ErrBadInput("模型名或别名不能为空\n示例：/xtodo model g · /xtodo model gemini/gemini-2.5-flash")
	}
	for _, r := range cleaned {
		if unicode.IsSpace(r) {
			return "", false, model.ErrBadInput("模型名或别名不能包含空格\n示例：/xtodo model gemini/gemini-2.5-flash")
		}
	}
	if strings.Contains(cleaned, "/") {
		for seg := range strings.SplitSeq(cleaned, "/") {
			if seg == "" {
				return "", false, model.ErrBadInput("模型路径格式无效：" + cleaned + "\n示例：/xtodo model gemini/gemini-2.5-flash")
			}
		}
		if utf8.RuneCountInString(cleaned) > 160 {
			return "", false, model.ErrBadInput("模型标识过长")
		}
		return cleaned, true, nil
	}
	return cleaned, false, nil
}
