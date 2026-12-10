package command

import (
	"context"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel/attribute"
)

var todoConsumedTags = []string{
	"group", "all", "done", "preview", "global",
	"p1", "p2", "p3", "high", "med", "low", "due",
}

func matchTodoTrigger(msg string) (string, bool) {
	for _, prefix := range []string{"todo", "td", "待办"} {
		if rest, ok := matchWord(msg, prefix); ok {
			return rest, true
		}
	}
	return "", false
}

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

func todoTypedKey(scope string) store.TypedScalar[TodoBoard] {
	return store.NewJSONScalar[TodoBoard](store.TodoKey(scope))
}

func loadTodoBoard(ctx context.Context, kv store.KVReader, scope string) (TodoBoard, error) {
	if kv == nil {
		return TodoBoard{}, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
	}
	board, ok, err := store.GetTyped(ctx, kv, todoTypedKey(scope))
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
	if kv == nil {
		return TodoBoard{}, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
	}
	var finalBoard TodoBoard
	err := store.UpdateTyped(ctx, kv, todoTypedKey(scope), 0, func(board TodoBoard, exists bool) (TodoBoard, store.ScalarOp, error) {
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

func resolveTodoModel(ctx context.Context, kv store.KVReader) (route string, ok bool, err error) {
	if kv == nil {
		return "", false, nil
	}
	keys := []store.ScalarKey{
		store.AliasKey("todo"),
		store.AliasKey(""),
	}
	vals, found, err := kv.MGet(ctx, keys...)
	if err != nil {
		return "", false, err
	}
	for i, keyRoute := range []string{"todo", ""} {
		if i < len(found) && found[i] && strings.TrimSpace(vals[i]) != "" {
			return keyRoute, true, nil
		}
	}
	return "", false, nil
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

func parseTodoShortCmd(inv dsl.Invocation) (string, bool) {
	rest, ok := matchTodoTrigger(inv.Msg)
	if !ok {
		return "", false
	}
	_, _, effectiveRest := stripTodoGroupPrefix(inv, rest)
	sub, _ := splitArg(effectiveRest)
	if isTodoAISubcommand(strings.ToLower(sub)) {
		return "", false
	}
	return rest, true
}

func handleTodoShort(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if d == nil || d.KV == nil {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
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
				"/x todo add <待办内容>（支持 #p1/#p2/#p3 #due:YYYY-MM-DD）", "/x todo add 交水电费 · /x#p1#due:2026-12-20 todo add 交房租",
				"/x todo add <title> (supports #p1/#p2/#p3 #due:YYYY-MM-DD)", "/x todo add buy milk · /x#p1#due:2026-12-20 todo add pay rent",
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
		idStr, newTitle := splitArg(tail)
		id, err := parseSingleTodoID(loc, idStr)
		if err != nil {
			return nil, usageErrorCtx(ctx,
				"/x todo edit <编号> <新内容>", "/x todo edit 1 买两盒牛奶",
				"/x todo edit <id> <new title>", "/x todo edit 1 Buy 2 cartons of milk",
			)
		}
		prio, hasPrio, due, hasDue := extractTodoTagMeta(inv.Tags)
		if newTitle == "" && !hasPrio && !hasDue {
			return nil, usageErrorCtx(ctx,
				"/x todo edit <编号> <新内容>", "/x todo edit 1 买两盒牛奶",
				"/x todo edit <id> <new title>", "/x todo edit 1 Buy 2 cartons of milk",
			)
		}
		var titleOpt Optional[string]
		if newTitle != "" {
			titleOpt = Some(newTitle)
		}
		var prioOpt Optional[TodoPriority]
		if hasPrio {
			prioOpt = Some(prio)
		}
		var dueOpt Optional[string]
		if hasDue {
			dueOpt = Some(due)
		}
		var edited TodoItem
		if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
			it, ok := b.Edit(id, titleOpt, prioOpt, dueOpt, None[[]string]())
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
			it, found := b.Edit(id, None[string](), Some(prio), None[string](), None[[]string]())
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
			it, found := b.Edit(id, None[string](), None[TodoPriority](), Some(dueVal), None[[]string]())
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
			"📋 Todo List (triggers: /x todo · /x td; add group or #group for shared group board)",
			"• Basics: /x todo (pending), /x todo done (completed), /x todo all, /x todo add <title> (#p1/#p2/#p3 #due:YYYY-MM-DD)",
			"• Manage: /x todo done/undone/rm <id...>, /x todo edit <id> <title>, /x todo prio <id> <high|med|low|none>, /x todo due <id> <date|clear>, /x todo clear [all]",
			"• AI Assistant: /x todo ai <prompt>, /x todo extract <text/reply>, /x todo split <id>, /x todo plan, /x todo review, /x todo ask <question>",
			"• Model Config: /x set /todo <alias/model> (falls back to default / when unset; or target directly via /x/g todo ...)",
		}, "\n")
	}
	return strings.Join([]string{
		"📋 待办清单（触发词：/x todo · /x td · /x 待办，群待办可加 group 或 #group）",
		"• 基础操作：/x todo（看未完成）、/x todo done（看已完成）、/x todo all（看全部）、/x todo add <内容>（支持 #p1/#p2/#p3 #due:YYYY-MM-DD）",
		"• 状态管理：/x todo done/undone/rm <编号...>、/x todo edit <编号> <新内容>、/x todo prio <编号> <high|med|low|none>、/x todo due <编号> <日期|clear>、/x todo clear [all]",
		"• AI 助手：/x todo ai <自然语言指令>、/x todo extract <文本或回复消息>、/x todo split <编号>、/x todo plan、/x todo review、/x todo ask <问题>",
		"• 模型设置：/x set /todo <别名或模型>（未设置时回退到默认 /，也可用 /x/g todo ... 临时指定）",
	}, "\n")
}

// ---------- Stage 2 AI Enricher & Post-Processor ----------

type todoIntent interface {
	isTodoIntent()
}

type todoAdviseIntent struct {
	subCmd     string
	userPrompt string
}

func (todoAdviseIntent) isTodoIntent() {}

type todoMutateIntent struct {
	subCmd      string
	userPrompt  string
	mode        TodoMode
	splitID     int
	extractMode bool
	splitMode   bool
}

func (todoMutateIntent) isTodoIntent() {}

func parseTodoIntent(loc i18n.Locale, inv dsl.Invocation, rest string) (todoIntent, error) {
	sub, tail := splitArg(rest)
	subLower := strings.ToLower(sub)
	mode := TodoModeApply
	if inv.Tags.Has("preview") {
		mode = TodoModePreview
	}

	switch subLower {
	case "ai":
		userPrompt := combineTodoUserInput(tail, inv.Ref)
		if userPrompt == "" && inv.Attachment == nil {
			return nil, usageErrorLocale(loc,
				i18n.ByLocale(loc, "/x todo ai <自然语言指令>（或回复一条消息）", "/x todo ai <instruction> (or reply to a message)"),
				i18n.ByLocale(loc, "/x todo ai 帮我加个明天下午3点开会的高优待办，顺便把1号标完成", "/x todo ai add high-prio meeting tomorrow 3pm and mark #1 done"),
			)
		}
		return todoMutateIntent{subCmd: "ai", userPrompt: userPrompt, mode: mode}, nil
	case "extract", "提取":
		userPrompt := combineTodoUserInput(tail, inv.Ref)
		if userPrompt == "" && inv.Attachment == nil {
			return nil, usageErrorLocale(loc,
				i18n.ByLocale(loc, "/x todo extract <文本内容>（或回复消息/带图）", "/x todo extract <text> (or reply / image)"),
				i18n.ByLocale(loc, "/x todo extract 今晚记得交报告，周末去买菜", "/x todo extract submit report tonight and buy groceries"),
			)
		}
		return todoMutateIntent{subCmd: "extract", userPrompt: userPrompt, mode: mode, extractMode: true}, nil
	case "split", "拆解":
		idStr, extraHint := splitArg(tail)
		id, err := parseSingleTodoID(loc, idStr)
		if err != nil {
			return nil, usageErrorLocale(loc,
				i18n.ByLocale(loc, "/x todo split <待办编号> [补充说明]", "/x todo split <id> [extra notes]"),
				"/x todo split 1",
			)
		}
		userPrompt := fmt.Sprintf(i18n.ByLocale(loc,
			"请把待办 #%d 拆解为 3~6 个具体可执行的子步骤并用 add 动作添加到清单。",
			"Break todo #%d down into 3-6 actionable subtasks using add actions.",
		), id)
		if extraHint != "" {
			userPrompt += i18n.ByLocale(loc, "\n补充要求：", "\nAdditional notes: ") + extraHint
		}
		return todoMutateIntent{subCmd: "split", userPrompt: userPrompt, mode: mode, splitID: id, splitMode: true}, nil
	case "plan", "规划":
		userPrompt := i18n.ByLocale(loc,
			"请基于我当前的未完成待办清单，为我制定清晰可执行的今日/近期行动计划。",
			"Build a clear, actionable schedule for today/upcoming days from my pending todos.",
		)
		if tail != "" {
			userPrompt += i18n.ByLocale(loc, "\n补充要求：", "\nAdditional notes: ") + tail
		}
		return todoAdviseIntent{subCmd: "plan", userPrompt: userPrompt}, nil
	case "review", "总结":
		userPrompt := i18n.ByLocale(loc,
			"请帮我复盘目前的待办完成情况、识别潜在卡点，并给出改进建议。",
			"Review my completed and pending todos, identify blockers, and suggest concrete improvements.",
		)
		if tail != "" {
			userPrompt += i18n.ByLocale(loc, "\n补充要求：", "\nAdditional notes: ") + tail
		}
		return todoAdviseIntent{subCmd: "review", userPrompt: userPrompt}, nil
	case "ask", "问":
		userPrompt := combineTodoUserInput(tail, inv.Ref)
		if userPrompt == "" {
			return nil, usageErrorLocale(loc,
				i18n.ByLocale(loc, "/x todo ask <问题>", "/x todo ask <question>"),
				i18n.ByLocale(loc, "/x todo ask 我这周最紧急的任务是什么？", "/x todo ask What is most urgent this week?"),
			)
		}
		return todoAdviseIntent{subCmd: "ask", userPrompt: userPrompt}, nil
	default:
		// Reached when invoked with an explicit model prefix (e.g., /x/claude todo ...)
		if strings.TrimSpace(rest) == "" && strings.TrimSpace(inv.Ref) == "" && inv.Attachment == nil {
			return todoAdviseIntent{
				subCmd: "plan",
				userPrompt: i18n.ByLocale(loc,
					"请基于我当前的未完成待办清单，为我制定清晰可执行的今日/近期行动计划。",
					"Build a clear, actionable schedule for today/upcoming days from my pending todos.",
				),
			}, nil
		}
		return todoMutateIntent{
			subCmd:     "ai",
			userPrompt: combineTodoUserInput(rest, inv.Ref),
			mode:       mode,
		}, nil
	}
}

type todoPostProcessor struct {
	kv        store.KVStore
	scope     string
	groupMode bool
	mode      TodoMode
	actor     string
	clock     func() time.Time
}

func (p todoPostProcessor) Apply(ctx context.Context, rawText, modelLabel string) (string, error) {
	ctx, span := commandTracer.Start(ctx, "command.todo_post_process")
	span.SetAttributes(
		attribute.Int("rachibot.todo_mode", int(p.mode)),
		attribute.Bool("rachibot.todo_group", p.groupMode),
	)
	now := time.Now()
	if p.clock != nil {
		now = p.clock()
	}
	out, err := ApplyTodoAIResponse(ctx, p.kv, p.scope, p.groupMode, p.mode, p.actor, rawText, modelLabel, now)
	telemetry.EndSpan(span, err)
	return out, err
}

func enrichTodo(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (EnrichOutcome, error) {
	if d == nil || d.KV == nil {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
	}

	loc := i18n.FromContext(ctx)
	scope, groupMode, effectiveRest := stripTodoGroupPrefix(inv, rest)
	intent, err := parseTodoIntent(loc, inv, effectiveRest)
	if err != nil {
		return nil, err
	}

	board, err := loadTodoBoard(ctx, d.KV, scope)
	if err != nil {
		return nil, err
	}

	var (
		todoMode   TodoMode
		userPrompt string
		sysPrompt  string
	)
	switch it := intent.(type) {
	case todoAdviseIntent:
		todoMode = TodoModeAdvise
		userPrompt = it.userPrompt
		if it.subCmd == "plan" {
			pending, _ := board.Counts()
			if pending == 0 {
				return ShortCircuitOutcome{
					Response: textResp(i18n.ByLocale(loc,
						"当前没有未完成的待办，无需规划。\n💡 可用 /x todo add <内容> 或 /x todo ai <描述> 添加",
						"No pending todos to plan.\n💡 Add one with /x todo add <title> or /x todo ai <prompt>",
					)),
				}, nil
			}
		}
		if it.subCmd == "review" && board.Len() == 0 {
			return ShortCircuitOutcome{
				Response: textResp(i18n.ByLocale(loc,
					"待办清单为空，暂时没有可复盘的内容。\n💡 可用 /x todo add <内容> 或 /x todo ai <描述> 添加",
					"Your todo list is empty; nothing to review yet.\n💡 Add one with /x todo add <title> or /x todo ai <prompt>",
				)),
			}, nil
		}
		sysPrompt = todoAdvisorySystemPrompt(loc, it.subCmd)
	case todoMutateIntent:
		todoMode = it.mode
		userPrompt = it.userPrompt
		if it.splitMode {
			if _, found := board.Find(it.splitID); !found {
				return nil, model.ErrMissing(fmt.Sprintf(i18n.ByLocale(loc,
					"未找到待办 #%d，请先发 /x todo 查看编号",
					"Todo #%d not found; check IDs with /x todo",
				), it.splitID))
			}
		}
		sysPrompt = todoAgentSystemPrompt(loc, it.extractMode, it.splitMode)
	}

	var routeOverride string
	if inv.Name == "" {
		route, ok, err := resolveTodoModel(ctx, d.KV)
		if err != nil {
			return nil, err
		}
		if !ok {
			exampleCmd := "/x/g todo"
			if trimmed := strings.TrimSpace(rest); trimmed != "" {
				exampleCmd += " " + trimmed
			}
			return nil, model.ErrBadInput(i18n.ByLocale(loc,
				"尚未配置待办 AI 默认模型，请先用 /x set /todo <别名或模型> 设置（或直接指定模型，如 "+exampleCmd+"）",
				"No default todo AI model configured; set one with /x set /todo <alias/model> or target directly (e.g. "+exampleCmd+")",
			))
		}
		routeOverride = route
	}

	boardContext := formatTodoBoardForPrompt(board, groupMode, d.now())
	return ContinueOutcome{Delta: PromptDelta{
		Parts:              []model.Part{model.TextPart{Text: boardContext}},
		InlineInstructions: []string{sysPrompt},
		ConsumedTags:       slices.Clone(todoConsumedTags),
		RouteOverride:      routeOverride,
		MsgOverride:        &userPrompt,
		PostProcess: todoPostProcessor{
			kv:        d.KV,
			scope:     scope,
			groupMode: groupMode,
			mode:      todoMode,
			actor:     inv.QQ,
			clock:     d.Clock,
		},
	}}, nil
}

func combineTodoUserInput(primary, ref string) string {
	p := strings.TrimSpace(primary)
	r := strings.TrimSpace(ref)
	if p != "" && r != "" {
		return p + "\n\n<referenced_text>\n" + r + "\n</referenced_text>"
	}
	if p != "" {
		return p
	}
	return r
}

// ApplyTodoAIResponse parses structured AI actions according to mode, persists mutations
// directly against the live board under atomic CAS when mode == TodoModeApply, and formats
// a concise user-facing summary.
func ApplyTodoAIResponse(
	ctx context.Context,
	kv store.KVStore,
	scope string,
	groupMode bool,
	mode TodoMode,
	actor string,
	rawText string,
	modelLabel string,
	now time.Time,
) (string, error) {
	loc := i18n.FromContext(ctx)
	modelFooter := ""
	if strings.TrimSpace(modelLabel) != "" {
		modelFooter = i18n.ByLocale(loc, "🤖 模型：", "🤖 Model: ") + strings.TrimSpace(modelLabel)
	}

	if mode == TodoModeAdvise {
		out := strings.TrimSpace(rawText)
		if modelFooter != "" {
			if out != "" {
				out += "\n\n"
			}
			out += modelFooter
		}
		return out, nil
	}

	parsed, ok := parseTodoAIResponse(rawText)
	if !ok {
		out := strings.TrimSpace(rawText)
		if modelFooter != "" {
			if out != "" {
				out += "\n\n"
			}
			out += modelFooter
		}
		return out, nil
	}

	if kv == nil {
		return "", model.ErrServiceUnavailable(i18n.ByLocale(loc, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
	}
	var (
		board          TodoBoard
		logs           []string
		actionWarnings []string
		err            error
	)
	if mode == TodoModePreview {
		board, err = loadTodoBoard(ctx, kv, scope)
		if err != nil {
			return "", err
		}
		logs, actionWarnings, _ = applyTodoActionsLocale(loc, &board, parsed.Actions, actor, now)
	} else {
		board, err = updateTodoBoard(ctx, kv, scope, func(b *TodoBoard) (bool, error) {
			var changed bool
			logs, actionWarnings, changed = applyTodoActionsLocale(loc, b, parsed.Actions, actor, now)
			return changed, nil
		})
		if err != nil {
			return "", err
		}
	}

	var sections []string
	if reply := strings.TrimSpace(parsed.Reply); reply != "" {
		sections = append(sections, reply)
	}
	if len(logs) > 0 {
		hdr := i18n.ByLocale(loc, "📝 清单变更：", "📝 Changes:")
		if mode == TodoModePreview {
			hdr = i18n.ByLocale(loc, "👀 预览变更（未保存）：", "👀 Preview (not saved):")
		}
		sections = append(sections, hdr+"\n"+strings.Join(logs, "\n"))
	}
	allWarnings := make([]string, 0, len(parsed.Warnings)+len(actionWarnings))
	allWarnings = append(allWarnings, parsed.Warnings...)
	allWarnings = append(allWarnings, actionWarnings...)
	if len(allWarnings) > 0 {
		warnLines := make([]string, len(allWarnings))
		for i, w := range allWarnings {
			warnLines[i] = "⚠️ " + w
		}
		sections = append(sections, strings.Join(warnLines, "\n"))
	}

	pending, done := board.Counts()
	listLabel := i18n.ByLocale(loc, "📋 当前待办", "📋 Todo List")
	if groupMode {
		listLabel = i18n.ByLocale(loc, "📋 群待办", "📋 Group Todo List")
	}
	footer := fmt.Sprintf(i18n.ByLocale(loc, "%s：%d 未完成 / %d 已完成", "%s: %d pending / %d done"), listLabel, pending, done)
	if modelFooter != "" {
		footer += " · " + modelFooter
	}
	sections = append(sections, footer)
	return strings.Join(sections, "\n\n"), nil
}
