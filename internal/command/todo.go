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

	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

const (
	maxTodoItems    = 100
	maxTodoTitleLen = 200
)

// TodoPriority represents the urgency level of a todo item.
type TodoPriority string

// Priority levels ordered from highest urgency to lowest.
const (
	TodoPrioHigh TodoPriority = "high"
	TodoPrioMed  TodoPriority = "med"
	TodoPrioLow  TodoPriority = "low"
)

// TodoMode specifies how an AI todo request evaluates and persists changes.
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

// UnmarshalJSON decodes TodoBoard from JSON and enforces its monotonic ID and item invariants.
func (b *TodoBoard) UnmarshalJSON(data []byte) error {
	var wire todoBoardWire
	if err := json.Unmarshal(data, &wire); err != nil {
		return err
	}
	b.nextID = wire.NextID
	b.items = wire.Items
	b.repairLoadedItems()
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

func (b *TodoBoard) repairLoadedItems() {
	if len(b.items) == 0 {
		return
	}
	seen := make(map[int]struct{}, len(b.items))
	repaired := make([]TodoItem, 0, len(b.items))
	for _, it := range b.items {
		if it.ID <= 0 {
			continue
		}
		if _, dup := seen[it.ID]; dup {
			continue
		}
		seen[it.ID] = struct{}{}
		if it.Done && it.DoneAt == nil {
			ts := it.CreatedAt.UTC()
			if ts.IsZero() {
				ts = time.Unix(0, 0).UTC()
			}
			it.DoneAt = &ts
		} else if !it.Done && it.DoneAt != nil {
			it.DoneAt = nil
		}
		repaired = append(repaired, it)
	}
	b.items = repaired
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
	return b.AddLocale(i18n.Zh, title, prio, due, tags, by, now)
}

// AddLocale appends a new pending item with error messages formatted in loc.
func (b *TodoBoard) AddLocale(loc i18n.Locale, title string, prio TodoPriority, due string, tags []string, by string, now time.Time) (TodoItem, error) {
	b.normalize()
	cleaned := normalizeTodoTitle(title)
	if cleaned == "" {
		return TodoItem{}, model.ErrBadInput(i18n.ByLocale(loc, "待办内容不能为空", "Todo title cannot be empty"))
	}
	if len(b.items) >= maxTodoItems {
		return TodoItem{}, model.ErrBadInput(fmt.Sprintf(
			i18n.ByLocale(loc, "待办列表已达上限（最多 %d 条），请先清理已完成条目：/x todo clear", "Todo list is full (max %d items); run /x todo clear first"),
			maxTodoItems,
		))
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

// SetDone updates the completion state of the item matching id idempotently,
// preserving existing DoneAt when the item is already in the target state.
func (b *TodoBoard) SetDone(id int, done bool, now time.Time) (TodoItem, bool) {
	for i := range b.items {
		if b.items[i].ID != id {
			continue
		}
		if b.items[i].Done == done {
			if done && b.items[i].DoneAt == nil {
				ts := now.UTC()
				b.items[i].DoneAt = &ts
			} else if !done {
				b.items[i].DoneAt = nil
			}
			return b.items[i], true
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
	title *string,
	prio *TodoPriority,
	due *string,
	tags *[]string,
) (TodoItem, bool) {
	for i := range b.items {
		if b.items[i].ID != id {
			continue
		}
		if title != nil {
			if cleaned := normalizeTodoTitle(*title); cleaned != "" {
				b.items[i].Title = cleaned
			}
		}
		if prio != nil {
			b.items[i].Priority = *prio
		}
		if due != nil {
			b.items[i].Due = normalizeTodoDue(*due)
		}
		if tags != nil {
			b.items[i].Tags = cleanTodoTags(*tags)
		}
		return b.items[i], true
	}
	return TodoItem{}, false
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

func parseTodoIDsLocale(loc i18n.Locale, raw string) ([]int, error) {
	fields := strings.FieldsFunc(raw, func(r rune) bool {
		return unicode.IsSpace(r) || r == ',' || r == '，' || r == '、'
	})
	if len(fields) == 0 {
		return nil, model.ErrBadInput(i18n.ByLocale(loc, "请提供待办编号", "Please specify todo ID(s)"))
	}
	seen := make(map[int]struct{}, len(fields))
	ids := make([]int, 0, len(fields))
	for _, f := range fields {
		cleaned := strings.TrimPrefix(strings.TrimSpace(f), "#")
		id, err := strconv.Atoi(cleaned)
		if err != nil || id <= 0 {
			return nil, model.ErrBadInput(fmt.Sprintf(
				i18n.ByLocale(loc, "无效的待办编号：%s（需为正整数，如 1 或 1 2）", "Invalid todo ID: %s (expected positive integer, e.g. 1 or 1 2)"),
				f,
			))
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

func todoDueBadge(loc i18n.Locale, due string, done bool, now time.Time) string {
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
		return "📅 " + due + i18n.ByLocale(loc, " ⚠️已逾期", " ⚠️Overdue")
	}
	return "📅 " + due
}

func formatTodoItemLineLocale(loc i18n.Locale, it TodoItem, now time.Time) string {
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
	if dueStr := todoDueBadge(loc, it.Due, it.Done, now); dueStr != "" {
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
	return formatTodoBoardLocale(i18n.Zh, board, filter, groupMode, now)
}

func formatTodoBoardLocale(loc i18n.Locale, board TodoBoard, filter string, groupMode bool, now time.Time) string {
	pendingCount, doneCount := board.Counts()
	title := i18n.ByLocale(loc, "📋 待办清单", "📋 Todo List")
	if groupMode {
		title = i18n.ByLocale(loc, "📋 群待办清单", "📋 Group Todo List")
	}
	if len(board.items) == 0 {
		return title + i18n.ByLocale(loc,
			"（空）\n💡 添加示例：/x todo add 买牛奶 · /x todo ai 帮我加周报和交水电费",
			" (empty)\n💡 Example: /x todo add buy milk · /x todo ai plan this week",
		)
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
			return fmt.Sprintf(i18n.ByLocale(loc,
				"%s（暂无已完成条目，当前 %d 条未完成）\n💡 查看未完成：/x todo",
				"%s (no completed items; %d pending)\n💡 View pending: /x todo",
			), title, pendingCount)
		default:
			return fmt.Sprintf(i18n.ByLocale(loc,
				"%s（全部 %d 条已完成 🎉）\n💡 查看全部：/x todo all · 清理已完成：/x todo clear",
				"%s (all %d completed 🎉)\n💡 View all: /x todo all · Clear done: /x todo clear",
			), title, doneCount)
		}
	}

	lines := []string{fmt.Sprintf(i18n.ByLocale(loc,
		"%s（%d 未完成 / %d 已完成）",
		"%s (%d pending / %d done)",
	), title, pendingCount, doneCount)}
	for _, it := range filtered {
		lines = append(lines, formatTodoItemLineLocale(loc, it, now))
	}
	lines = append(lines, i18n.ByLocale(loc,
		"\n💡 常用：/x todo done <编号> · /x todo ai <指令> · /x todo plan",
		"\n💡 Quick: /x todo done <id> · /x todo ai <prompt> · /x todo plan",
	))
	return strings.Join(lines, "\n")
}
