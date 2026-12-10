package command

import (
	"context"
	"fmt"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

var todoConsumedTags = []string{
	"group", "all", "done", "preview", "global",
	"p1", "p2", "p3", "high", "med", "low", "due",
}

var todoTriggers = []string{"todo", "td", "待办"}

func isTodoAISubcommand(subLower string) bool {
	switch subLower {
	case "ai", "plan", "规划", "split", "拆解", "review", "总结", "extract", "提取", "ask", "问":
		return true
	default:
		return false
	}
}

func stripTodoGroupPrefix(inv dsl.Invocation, rest string) (scope string, groupMode bool, effectiveRest string) {
	groupMode = inv.Tags != nil && inv.Tags.Has("group")
	effectiveRest = rest
	if first, tail := splitArg(rest); strings.EqualFold(first, "group") || first == "群" {
		groupMode = true
		effectiveRest = tail
	}
	if groupMode {
		return "group:" + groupScope(inv), true, effectiveRest
	}
	return watchOwner(inv), false, effectiveRest
}

func todoBoardButtons(ctx context.Context, board TodoBoard, groupMode bool) [][]model.ActionButton {
	prefix := "t:"
	if groupMode {
		prefix = "tg:"
	}
	var rows [][]model.ActionButton
	var curRow []model.ActionButton
	for _, it := range sortTodoItems(board.Items(), true) {
		if it.Done {
			continue
		}
		curRow = append(curRow, model.ActionButton{
			Label: fmt.Sprintf("✅ #%d %s", it.ID, model.TruncateRunes(it.Title, 12)),
			Data:  prefix + "d:" + strconv.Itoa(it.ID),
		})
		if len(curRow) == 2 {
			rows = append(rows, curRow)
			curRow = nil
		}
		if len(rows) == 2 {
			break
		}
	}
	if len(curRow) > 0 {
		rows = append(rows, curRow)
	}
	rows = append(rows, []model.ActionButton{{
		Label: i18n.T(ctx, i18n.KeyTodoBtnRefresh),
		Data:  prefix + "ls",
	}})
	return rows
}

func loadTodoBoard(ctx context.Context, kv store.KVReader, scope string) (TodoBoard, error) {
	if err := requireKVReader(ctx, kv); err != nil {
		return TodoBoard{}, err
	}
	board, ok, err := store.GetJSON[TodoBoard](ctx, kv, store.TodoKey(scope))
	if err != nil {
		return TodoBoard{}, fmt.Errorf("decode todo board: %w", err)
	}
	if !ok {
		return TodoBoard{nextID: 1}, nil
	}
	board.normalize()
	return board, nil
}

func updateTodoBoard(
	ctx context.Context,
	kv store.KVStore,
	scope string,
	mutate func(b *TodoBoard) (changed bool, err error),
) (TodoBoard, error) {
	if err := requireKVReader(ctx, kv); err != nil {
		return TodoBoard{}, err
	}
	var finalBoard TodoBoard
	err := store.UpdateJSON(ctx, kv, store.TodoKey(scope), 0, func(board TodoBoard, exists bool) (TodoBoard, store.ScalarOp, error) {
		if !exists {
			board = TodoBoard{nextID: 1}
		}
		board.normalize()
		changed, err := mutate(&board)
		if err != nil {
			return TodoBoard{}, store.OpKeep, err
		}
		board.normalize()
		finalBoard = board
		if !changed {
			return TodoBoard{}, store.OpKeep, nil
		}
		return board, store.OpWrite, nil
	})
	if err != nil {
		return TodoBoard{}, err
	}
	return finalBoard, nil
}

func extractTodoTagMeta(tags *dsl.TagSet) (prio TodoPriority, hasPrio bool, due string, hasDue bool) {
	for _, p := range []struct {
		tag  string
		prio TodoPriority
	}{
		{"p1", TodoPrioHigh},
		{"high", TodoPrioHigh},
		{"p2", TodoPrioMed},
		{"med", TodoPrioMed},
		{"p3", TodoPrioLow},
		{"low", TodoPrioLow},
	} {
		if tags.Has(p.tag) {
			prio = p.prio
			hasPrio = true
			break
		}
	}
	if v, ok := tags.First("due"); ok {
		due = strings.TrimSpace(v)
		hasDue = true
	}
	return prio, hasPrio, due, hasDue
}

// ---------- Stage 1 Short-Circuit Commands ----------

func parseTodoShortCmd(inv dsl.Invocation, rest string) (string, bool) {
	_, _, effectiveRest := stripTodoGroupPrefix(inv, rest)
	sub, _ := splitArg(effectiveRest)
	if isTodoAISubcommand(strings.ToLower(sub)) {
		return "", false
	}
	return rest, true
}

func handleTodoShort(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	loc := i18n.FromContext(ctx)
	scope, groupMode, effectiveRest := stripTodoGroupPrefix(inv, rest)
	sub, tail := splitArg(effectiveRest)
	subLower := strings.ToLower(sub)

	if subLower == "help" || subLower == "?" {
		return textResp(todoHelpText(loc)), nil
	}

	now := d.now()

	switch subLower {
	case "", "list", "ls":
		board, err := loadTodoBoard(ctx, d.KV, scope)
		if err != nil {
			return nil, err
		}
		filter := "pending"
		if inv.Tags.Has("all") {
			filter = "all"
		} else if inv.Tags.Has("done") {
			filter = "done"
		}
		return model.TextResponse{
			Text:    formatTodoBoardLocale(loc, board, filter, groupMode, now),
			Buttons: todoBoardButtons(ctx, board, groupMode),
		}, nil

	case "all":
		board, err := loadTodoBoard(ctx, d.KV, scope)
		if err != nil {
			return nil, err
		}
		return model.TextResponse{
			Text:    formatTodoBoardLocale(loc, board, "all", groupMode, now),
			Buttons: todoBoardButtons(ctx, board, groupMode),
		}, nil

	case "add", "a", "新增", "添加":
		title := firstNonEmptyArg(tail, inv.Ref)
		if title == "" {
			return nil, usageErrorCtx(ctx,
				"/x todo add <待办内容>（可选前缀 /x#p1#due:YYYY-MM-DD）", "/x todo add 交水电费 · /x#p1#due:2026-12-20 todo add 交房租",
				"/x todo add <title> (optional header /x#p1#due:YYYY-MM-DD)", "/x todo add buy milk · /x#p1#due:2026-12-20 todo add pay rent",
			)
		}
		prio, _, due, _ := extractTodoTagMeta(inv.Tags)
		var added TodoItem
		if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
			it, err := b.AddLocale(loc, title, prio, due, nil, watchOwner(inv), now)
			if err != nil {
				return false, err
			}
			added = it
			return true, nil
		}); err != nil {
			return nil, err
		}
		return textResp(i18n.ByLocale(loc, "➕ 已添加：", "➕ Added: ") + formatTodoItemLineLocale(loc, added, now)), nil

	case "done", "ok", "finish", "完成":
		if strings.TrimSpace(tail) == "" {
			board, err := loadTodoBoard(ctx, d.KV, scope)
			if err != nil {
				return nil, err
			}
			return textResp(formatTodoBoardLocale(loc, board, "done", groupMode, now)), nil
		}
		return handleTodoDoneToggle(ctx, d.KV, scope, tail, true, now)

	case "undone", "undo", "reopen", "未完成":
		return handleTodoDoneToggle(ctx, d.KV, scope, tail, false, now)

	case "rm", "del", "remove", "删除":
		ids, err := parseTodoIDsLocale(loc, tail)
		if err != nil {
			return nil, usageErrorCtx(ctx,
				"/x todo rm <编号...>", "/x todo rm 1 · /x todo rm 1 2",
				"/x todo rm <id...>", "/x todo rm 1 · /x todo rm 1 2",
			)
		}
		var removedLines, missing []string
		if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
			removedLines = removedLines[:0]
			missing = missing[:0]
			for _, id := range ids {
				it, ok := b.Remove(id)
				if !ok {
					missing = append(missing, "#"+strconv.Itoa(id))
					continue
				}
				removedLines = append(removedLines, fmt.Sprintf("🗑️ #%d %s", it.ID, it.Title))
			}
			if len(removedLines) == 0 {
				return false, model.ErrMissing(i18n.ByLocale(loc, "未找到对应待办：", "Todo not found: ") + strings.Join(missing, " "))
			}
			return true, nil
		}); err != nil {
			return nil, err
		}
		if len(missing) > 0 {
			removedLines = append(removedLines, i18n.ByLocale(loc, "⚠️ 未找到：", "⚠️ Not found: ")+strings.Join(missing, " "))
		}
		return textResp(strings.Join(removedLines, "\n")), nil

	case "edit", "修改":
		idStr, rawNewTitle := splitArg(tail)
		id, err := parseSingleTodoID(loc, idStr)
		if err != nil {
			return nil, usageErrorCtx(ctx,
				"/x todo edit <编号> <新内容>", "/x todo edit 1 买两盒牛奶",
				"/x todo edit <id> <new title>", "/x todo edit 1 Buy 2 cartons of milk",
			)
		}
		newTitle := strings.TrimSpace(rawNewTitle)
		prio, hasPrio, due, hasDue := extractTodoTagMeta(inv.Tags)
		if newTitle == "" && (rawNewTitle != "" || (!hasPrio && !hasDue)) {
			return nil, usageErrorCtx(ctx,
				"/x todo edit <编号> <新内容>", "/x todo edit 1 买两盒牛奶",
				"/x todo edit <id> <new title>", "/x todo edit 1 Buy 2 cartons of milk",
			)
		}
		var titlePtr *string
		if newTitle != "" {
			titlePtr = &newTitle
		}
		var prioPtr *TodoPriority
		if hasPrio {
			prioPtr = &prio
		}
		var duePtr *string
		if hasDue {
			duePtr = &due
		}
		var edited TodoItem
		if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
			it, ok := b.Edit(id, titlePtr, prioPtr, duePtr, nil)
			if !ok {
				return false, model.ErrMissing(fmt.Sprintf(i18n.ByLocale(loc, "未找到待办 #%d", "Todo #%d not found"), id))
			}
			edited = it
			return true, nil
		}); err != nil {
			return nil, err
		}
		return textResp(i18n.ByLocale(loc, "✏️ 已更新：", "✏️ Updated: ") + formatTodoItemLineLocale(loc, edited, now)), nil

	case "prio", "p", "优先级":
		idStr, rawPrio := splitArg(tail)
		id, err := parseSingleTodoID(loc, idStr)
		if err != nil || rawPrio == "" {
			return nil, usageErrorCtx(ctx,
				"/x todo prio <编号> <high|med|low|none>", "/x todo prio 1 high · /x todo prio 1 p1",
				"/x todo prio <id> <high|med|low|none>", "/x todo prio 1 high · /x todo prio 1 p1",
			)
		}
		prio, ok := parseTodoPriority(rawPrio)
		if !ok {
			return nil, model.ErrBadInput(i18n.ByLocale(loc,
				"不支持的优先级："+rawPrio+"（可选 high/p1、med/p2、low/p3、none）",
				"Unsupported priority: "+rawPrio+" (use high/p1, med/p2, low/p3, none)",
			))
		}
		var edited TodoItem
		if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
			it, found := b.Edit(id, nil, &prio, nil, nil)
			if !found {
				return false, model.ErrMissing(fmt.Sprintf(i18n.ByLocale(loc, "未找到待办 #%d", "Todo #%d not found"), id))
			}
			edited = it
			return true, nil
		}); err != nil {
			return nil, err
		}
		return textResp(i18n.ByLocale(loc, "✏️ 已更新优先级：", "✏️ Priority updated: ") + formatTodoItemLineLocale(loc, edited, now)), nil

	case "due", "截止":
		idStr, rawDue := splitArg(tail)
		id, err := parseSingleTodoID(loc, idStr)
		if err != nil || rawDue == "" {
			return nil, usageErrorCtx(ctx,
				"/x todo due <编号> <日期|clear>", "/x todo due 1 2026-12-20 · /x todo due 1 clear",
				"/x todo due <id> <date|clear>", "/x todo due 1 2026-12-20 · /x todo due 1 clear",
			)
		}
		dueVal := strings.TrimSpace(rawDue)
		if strings.EqualFold(dueVal, "clear") || strings.EqualFold(dueVal, "none") || dueVal == "无" {
			dueVal = ""
		}
		var edited TodoItem
		if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
			it, found := b.Edit(id, nil, nil, &dueVal, nil)
			if !found {
				return false, model.ErrMissing(fmt.Sprintf(i18n.ByLocale(loc, "未找到待办 #%d", "Todo #%d not found"), id))
			}
			edited = it
			return true, nil
		}); err != nil {
			return nil, err
		}
		return textResp(i18n.ByLocale(loc, "📅 已更新截止时间：", "📅 Due date updated: ") + formatTodoItemLineLocale(loc, edited, now)), nil

	case "clear", "清空":
		if strings.EqualFold(strings.TrimSpace(tail), "all") || inv.Tags.Has("all") {
			var removed int
			if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
				removed = b.ClearAll()
				return removed > 0, nil
			}); err != nil {
				return nil, err
			}
			return textResp(fmt.Sprintf(i18n.ByLocale(loc, "🧹 已清空全部 %d 条待办", "🧹 Cleared all %d todos"), removed)), nil
		}
		var removed int
		if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
			removed = b.ClearDone()
			return removed > 0, nil
		}); err != nil {
			return nil, err
		}
		if removed == 0 {
			return textResp(i18n.ByLocale(loc,
				"当前没有已完成的待办需要清理（如需清空全部请发 /x todo clear all）",
				"No completed todos to clear (send /x todo clear all to clear everything)",
			)), nil
		}
		return textResp(fmt.Sprintf(i18n.ByLocale(loc, "🧹 已清理 %d 条已完成待办", "🧹 Cleared %d completed todos"), removed)), nil

	default:
		return nil, usageErrorCtx(ctx,
			"/x todo [group] [add|done|undone|edit|prio|due|rm|clear|all|ai|plan|split|extract|review|ask]",
			"/x todo add 买牛奶 · /x todo group add 聚餐 · /x todo ai 整理本周待办",
			"/x todo [group] [add|done|undone|edit|prio|due|rm|clear|all|ai|plan|split|extract|review|ask]",
			"/x todo add buy milk · /x todo group add team lunch · /x todo ai plan this week",
		)
	}
}

func parseSingleTodoID(loc i18n.Locale, raw string) (int, error) {
	cleaned := strings.TrimPrefix(strings.TrimSpace(raw), "#")
	id, err := strconv.Atoi(cleaned)
	if err != nil || id <= 0 {
		return 0, model.ErrBadInput(i18n.ByLocale(loc, "无效编号", "Invalid todo ID"))
	}
	return id, nil
}

func handleTodoDoneToggle(
	ctx context.Context,
	kv store.KVStore,
	scope string,
	tail string,
	done bool,
	now time.Time,
) (model.Response, error) {
	loc := i18n.FromContext(ctx)
	ids, err := parseTodoIDsLocale(loc, tail)
	if err != nil {
		if done {
			return nil, usageErrorCtx(ctx,
				"/x todo done <编号...>", "/x todo done 1 · /x todo done 1 2",
				"/x todo done <id...>", "/x todo done 1 · /x todo done 1 2",
			)
		}
		return nil, usageErrorCtx(ctx,
			"/x todo undone <编号...>", "/x todo undone 1",
			"/x todo undone <id...>", "/x todo undone 1",
		)
	}
	icon := "✅"
	if !done {
		icon = "↩️"
	}
	var updated, missing []string
	if _, err := updateTodoBoard(ctx, kv, scope, func(b *TodoBoard) (bool, error) {
		updated = updated[:0]
		missing = missing[:0]
		for _, id := range ids {
			it, ok := b.SetDone(id, done, now)
			if !ok {
				missing = append(missing, "#"+strconv.Itoa(id))
				continue
			}
			updated = append(updated, fmt.Sprintf("%s #%d %s", icon, it.ID, it.Title))
		}
		if len(updated) == 0 {
			return false, model.ErrMissing(i18n.ByLocale(loc, "未找到对应待办：", "Todo not found: ") + strings.Join(missing, " "))
		}
		return true, nil
	}); err != nil {
		return nil, err
	}
	if len(missing) > 0 {
		updated = append(updated, i18n.ByLocale(loc, "⚠️ 未找到：", "⚠️ Not found: ")+strings.Join(missing, " "))
	}
	return textResp(strings.Join(updated, "\n")), nil
}

func todoHelpText(loc i18n.Locale) string {
	if loc == i18n.En {
		return strings.Join([]string{
			"📋 Todo List (triggers: /x todo · /x td; use todo group or /x#group todo for shared group board)",
			"• Basics: /x todo (pending), /x todo done (completed), /x todo all, /x todo add <title> (header tags: /x#p1#due:2026-12-20 todo add <title>; supports #p1/#p2/#p3)",
			"• Manage: /x todo done/undone/rm <id...>, /x todo edit <id> <title>, /x todo prio <id> <high|med|low|none>, /x todo due <id> <date|clear>, /x todo clear [all]",
			"• AI Assistant: /x todo ai <prompt>, /x todo extract <text/reply>, /x todo split <id>, /x todo plan, /x todo review, /x todo ask <question>",
			"• Model Config: /x set /todo <alias/model> (falls back to default / when unset; or target directly via /x/g todo ...)",
		}, "\n")
	}
	return strings.Join([]string{
		"📋 待办清单（触发词：/x todo · /x td · /x 待办；群待办可用 todo group 或 /x#group todo）",
		"• 基础操作：/x todo（看未完成）、/x todo done（看已完成）、/x todo all（看全部）、/x todo add <内容>（前缀标签：/x#p1#due:2026-12-20 todo add <内容>，支持 #p1/#p2/#p3）",
		"• 状态管理：/x todo done/undone/rm <编号...>、/x todo edit <编号> <新内容>、/x todo prio <编号> <high|med|low|none>、/x todo due <编号> <日期|clear>、/x todo clear [all]",
		"• AI 助手：/x todo ai <自然语言指令>、/x todo extract <文本或回复消息>、/x todo split <编号>、/x todo plan、/x todo review、/x todo ask <问题>",
		"• 模型设置：/x set /todo <别名或模型>（未设置时回退到默认 /，也可用 /x/g todo ... 临时指定）",
	}, "\n")
}
