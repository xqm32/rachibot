package command

import (
	"context"
	"encoding/json"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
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

func todoScope(inv dsl.Invocation) (scope string, groupMode bool) {
	if inv.Tags.Has("group") {
		return "group:" + groupScope(inv), true
	}
	return watchOwner(inv), false
}

func todoTypedKey(scope string) store.TypedScalar[TodoBoard] {
	return store.NewJSONScalar[TodoBoard](store.TodoKey(scope))
}

func loadTodoBoard(ctx context.Context, kv store.KVReader, scope string) (TodoBoard, error) {
	if kv == nil {
		return TodoBoard{}, model.ErrServiceUnavailable("未配置存储服务（Redis/KV）")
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
		return TodoBoard{}, model.ErrServiceUnavailable("未配置存储服务（Redis/KV）")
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

func resolveAliasChainKV(ctx context.Context, kv store.KVStore, start string) (string, []string, error) {
	if kv == nil {
		return "", nil, model.ErrServiceUnavailable("未配置存储服务（Redis/KV）")
	}
	cur := strings.TrimPrefix(strings.TrimSpace(start), "/")
	return store.ResolveAliasChain(ctx, kv, []string{cur}, maxTodoModelHops)
}

func resolveTodoModel(ctx context.Context, kv store.KVStore, inv dsl.Invocation) (route, source string, ok bool, err error) {
	if kv == nil {
		return "", "", false, nil
	}
	type modelCandidate struct {
		key          store.ScalarKey
		source       string
		fixedRoute   string
		useStoredVal bool
	}
	candidates := make([]modelCandidate, 0, 4)
	if inv.Tags.Has("group") {
		candidates = append(candidates, modelCandidate{
			key:          store.TodoModelKey("group:" + groupScope(inv)),
			source:       "群组默认",
			useStoredVal: true,
		})
	}
	candidates = append(candidates,
		modelCandidate{
			key:          store.TodoModelKey(watchOwner(inv)),
			source:       "个人默认",
			useStoredVal: true,
		},
		modelCandidate{
			key:        store.AliasKey("todo"),
			source:     "全局 /todo",
			fixedRoute: "todo",
		},
		modelCandidate{
			key:        store.AliasKey(""),
			source:     "机器人默认 /",
			fixedRoute: "",
		},
	)
	keys := make([]store.ScalarKey, len(candidates))
	for i, c := range candidates {
		keys[i] = c.key
	}
	vals, found, err := kv.MGet(ctx, keys...)
	if err != nil {
		return "", "", false, err
	}
	for i, c := range candidates {
		if i >= len(found) || !found[i] {
			continue
		}
		if c.useStoredVal {
			val := strings.TrimPrefix(strings.TrimSpace(vals[i]), "/")
			if val == "" {
				continue
			}
			return val, c.source, true, nil
		}
		return c.fixedRoute, c.source, true, nil
	}
	return "", "", false, nil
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
	sub, _ := splitArg(rest)
	if isTodoAISubcommand(strings.ToLower(sub)) {
		return "", false
	}
	return rest, true
}

func handleTodoShort(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if d == nil || d.KV == nil {
		return nil, model.ErrServiceUnavailable("未配置存储服务（Redis/KV）")
	}
	sub, tail := splitArg(rest)
	subLower := strings.ToLower(sub)

	if subLower == "model" || subLower == "m" || subLower == "模型" {
		return handleTodoModel(ctx, d, inv, tail)
	}
	if subLower == "help" || subLower == "?" {
		return textResp(todoHelpText()), nil
	}

	scope, groupMode := todoScope(inv)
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
		return textResp(formatTodoBoard(board, filter, groupMode, now)), nil

	case "all":
		board, err := loadTodoBoard(ctx, d.KV, scope)
		if err != nil {
			return nil, err
		}
		return textResp(formatTodoBoard(board, "all", groupMode, now)), nil

	case "add", "a", "新增", "添加":
		title := firstNonEmptyArg(tail, inv.Ref)
		if title == "" {
			return nil, usageError("/xtodo add <待办内容>（支持 #p1/#p2/#p3 #due:YYYY-MM-DD）", "/xtodo add 交水电费 · /x#p1#due:2026-12-20 todo add 交房租")
		}
		prio, _, due, _ := extractTodoTagMeta(inv.Tags)
		var added TodoItem
		if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
			it, err := b.Add(title, prio, due, nil, watchOwner(inv), now)
			if err != nil {
				return false, err
			}
			added = it
			return true, nil
		}); err != nil {
			return nil, err
		}
		return textResp("➕ 已添加：" + formatTodoItemLine(added, now)), nil

	case "done", "ok", "finish", "完成":
		return handleTodoDoneToggle(ctx, d.KV, scope, tail, true, now)

	case "undone", "undo", "reopen", "未完成":
		return handleTodoDoneToggle(ctx, d.KV, scope, tail, false, now)

	case "rm", "del", "remove", "删除":
		ids, err := parseTodoIDs(tail)
		if err != nil {
			return nil, usageError("/xtodo rm <编号...>", "/xtodo rm 1 · /xtodo rm 1 2")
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
				return false, model.ErrMissing("未找到对应待办：" + strings.Join(missing, " "))
			}
			return true, nil
		}); err != nil {
			return nil, err
		}
		if len(missing) > 0 {
			removedLines = append(removedLines, "⚠️ 未找到："+strings.Join(missing, " "))
		}
		return textResp(strings.Join(removedLines, "\n")), nil

	case "edit", "修改":
		idStr, newTitle := splitArg(tail)
		id, err := parseSingleTodoID(idStr)
		if err != nil {
			return nil, usageError("/xtodo edit <编号> <新内容>", "/xtodo edit 1 买两盒全脂牛奶")
		}
		prio, hasPrio, due, hasDue := extractTodoTagMeta(inv.Tags)
		if newTitle == "" && !hasPrio && !hasDue {
			return nil, usageError("/xtodo edit <编号> <新内容>", "/xtodo edit 1 买两盒全脂牛奶")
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
				return false, model.ErrMissing(fmt.Sprintf("未找到待办 #%d", id))
			}
			edited = it
			return true, nil
		}); err != nil {
			return nil, err
		}
		return textResp("✏️ 已更新：" + formatTodoItemLine(edited, now)), nil

	case "prio", "p", "优先级":
		idStr, rawPrio := splitArg(tail)
		id, err := parseSingleTodoID(idStr)
		if err != nil || rawPrio == "" {
			return nil, usageError("/xtodo prio <编号> <high|med|low|none>", "/xtodo prio 1 high · /xtodo prio 1 p1")
		}
		prio, ok := parseTodoPriority(rawPrio)
		if !ok {
			return nil, model.ErrBadInput("不支持的优先级：" + rawPrio + "（可选 high/p1、med/p2、low/p3、none）")
		}
		var edited TodoItem
		if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
			it, found := b.Edit(id, None[string](), Some(prio), None[string](), None[[]string]())
			if !found {
				return false, model.ErrMissing(fmt.Sprintf("未找到待办 #%d", id))
			}
			edited = it
			return true, nil
		}); err != nil {
			return nil, err
		}
		return textResp("✏️ 已更新优先级：" + formatTodoItemLine(edited, now)), nil

	case "due", "截止":
		idStr, rawDue := splitArg(tail)
		id, err := parseSingleTodoID(idStr)
		if err != nil || rawDue == "" {
			return nil, usageError("/xtodo due <编号> <日期|clear>", "/xtodo due 1 2026-12-20 · /xtodo due 1 clear")
		}
		dueVal := strings.TrimSpace(rawDue)
		if strings.EqualFold(dueVal, "clear") || strings.EqualFold(dueVal, "none") || dueVal == "无" {
			dueVal = ""
		}
		var edited TodoItem
		if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
			it, found := b.Edit(id, None[string](), None[TodoPriority](), Some(dueVal), None[[]string]())
			if !found {
				return false, model.ErrMissing(fmt.Sprintf("未找到待办 #%d", id))
			}
			edited = it
			return true, nil
		}); err != nil {
			return nil, err
		}
		return textResp("📅 已更新截止时间：" + formatTodoItemLine(edited, now)), nil

	case "clear", "清空":
		if strings.EqualFold(strings.TrimSpace(tail), "all") || inv.Tags.Has("all") {
			var removed int
			if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
				removed = b.ClearAll()
				return removed > 0, nil
			}); err != nil {
				return nil, err
			}
			return textResp(fmt.Sprintf("🧹 已清空全部 %d 条待办", removed)), nil
		}
		var removed int
		if _, err := updateTodoBoard(ctx, d.KV, scope, func(b *TodoBoard) (bool, error) {
			removed = b.ClearDone()
			return removed > 0, nil
		}); err != nil {
			return nil, err
		}
		if removed == 0 {
			return textResp("当前没有已完成的待办需要清理（如需清空全部请发 /xtodo clear all）"), nil
		}
		return textResp(fmt.Sprintf("🧹 已清理 %d 条已完成待办", removed)), nil

	default:
		return nil, usageError(
			"/xtodo [add|done|undone|edit|prio|due|rm|clear|all|ai|plan|split|extract|review|ask|model]",
			"/xtodo add 买牛奶 · /xtodo ai 帮我整理本周待办 · /xtodo model g",
		)
	}
}

func parseSingleTodoID(raw string) (int, error) {
	cleaned := strings.TrimPrefix(strings.TrimSpace(raw), "#")
	id, err := strconv.Atoi(cleaned)
	if err != nil || id <= 0 {
		return 0, model.ErrBadInput("无效编号")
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
	ids, err := parseTodoIDs(tail)
	if err != nil {
		if done {
			return nil, usageError("/xtodo done <编号...>", "/xtodo done 1 · /xtodo done 1 2")
		}
		return nil, usageError("/xtodo undone <编号...>", "/xtodo undone 1")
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
			return false, model.ErrMissing("未找到对应待办：" + strings.Join(missing, " "))
		}
		return true, nil
	}); err != nil {
		return nil, err
	}
	if len(missing) > 0 {
		updated = append(updated, "⚠️ 未找到："+strings.Join(missing, " "))
	}
	return textResp(strings.Join(updated, "\n")), nil
}

func handleTodoModel(ctx context.Context, d *Deps, inv dsl.Invocation, tail string) (model.Response, error) {
	arg, extra := splitArg(tail)
	if extra != "" {
		return nil, usageError("/xtodo model <别名或provider/model>", "/xtodo model g · /xtodo model gemini/gemini-2.5-flash")
	}
	scope, groupMode := todoScope(inv)
	isGlobal := inv.Tags.Has("global")

	if arg == "" {
		route, source, ok, err := resolveTodoModel(ctx, d.KV, inv)
		if err != nil {
			return nil, err
		}
		var b strings.Builder
		if !ok {
			b.WriteString("🤖 当前未配置待办 AI 默认模型（尚未生效任何默认路由）")
		} else {
			displayRoute := "/" + route
			if route == "" {
				displayRoute = "/"
			}
			fmt.Fprintf(&b, "🤖 当前待办 AI 默认模型：%s（来源：%s）", displayRoute, source)
			if resolved, chain, cErr := resolveAliasChainKV(ctx, d.KV, route); cErr == nil && len(chain) > 1 {
				fmt.Fprintf(&b, "\n🔗 解析链路：%s（目标：%s）", store.FormatAliasChain(chain), resolved)
			}
		}
		b.WriteString("\n\n设置示例：")
		b.WriteString("\n• /xtodo model g — 使用别名 /g 作为个人默认")
		b.WriteString("\n• /xtodo model gemini/gemini-2.5-flash — 直接指定模型")
		b.WriteString("\n• /x#group todo model claude — 设置当前群待办默认模型")
		b.WriteString("\n• /x#global todo model g — 设置全局 /todo 默认模型")
		b.WriteString("\n• /xtodo model reset — 恢复上一级默认（还可用 /x<模型> todo ... 临时覆盖）")
		return textResp(b.String()), nil
	}

	argLower := strings.ToLower(arg)
	if argLower == "reset" || argLower == "clear" || argLower == "default" || argLower == "off" {
		targetName := "个人"
		targetKey := store.TodoModelKey(scope)
		if isGlobal {
			targetName = "全局 /todo"
			targetKey = store.AliasKey("todo")
		} else if groupMode {
			targetName = "群组"
		}
		if _, err := d.KV.Del(ctx, targetKey); err != nil {
			return nil, err
		}
		route, source, ok, err := resolveTodoModel(ctx, d.KV, inv)
		if err != nil {
			return nil, err
		}
		if !ok {
			return textResp(fmt.Sprintf("已清除%s待办默认模型，当前无回退默认模型", targetName)), nil
		}
		displayRoute := "/" + route
		if route == "" {
			displayRoute = "/"
		}
		return textResp(fmt.Sprintf("已清除%s待办默认模型，当前回退至：%s（%s）", targetName, displayRoute, source)), nil
	}

	spec, isDirect, err := normalizeTodoModelSpec(arg)
	if err != nil {
		return nil, err
	}
	var resolved string
	var chain []string
	if isDirect {
		resolved = spec
		chain = []string{spec}
	} else {
		resolved, chain, err = resolveAliasChainKV(ctx, d.KV, spec)
		if err != nil {
			return nil, err
		}
	}

	if isGlobal {
		if err := d.KV.Set(ctx, store.AliasKey("todo"), spec); err != nil {
			return nil, err
		}
		histJSON, err := json.Marshal(historyEntry{
			Value:     spec,
			UpdatedAt: d.now().UTC(),
			UpdatedBy: inv.QQ,
		})
		if err == nil {
			_ = d.KV.AppendCappedList(ctx, store.KeyHistory("/todo"), 42, 0, string(histJSON))
		}
		return textResp(fmt.Sprintf("✅ 已设置全局待办默认模型（/todo）：%s\n🔗 解析链路：%s（目标：%s）", spec, store.FormatAliasChain(chain), resolved)), nil
	}

	if err := d.KV.Set(ctx, store.TodoModelKey(scope), spec); err != nil {
		return nil, err
	}
	scopeLabel := "个人"
	if groupMode {
		scopeLabel = "群组"
	}
	if len(chain) > 1 {
		return textResp(fmt.Sprintf("✅ 已设置%s待办 AI 默认模型：/%s\n🔗 解析链路：%s（目标：%s）", scopeLabel, spec, store.FormatAliasChain(chain), resolved)), nil
	}
	return textResp(fmt.Sprintf("✅ 已设置%s待办 AI 默认模型：%s", scopeLabel, spec)), nil
}

func todoHelpText() string {
	return strings.Join([]string{
		"📋 待办清单（触发词：/xtodo · /xtd · /x待办）",
		"• 基础操作：/xtodo（看未完成）、/xtodo all（看全部）、/xtodo add <内容>（支持 #p1/#p2/#p3 #due:YYYY-MM-DD）",
		"• 状态管理：/xtodo done <编号...>、/xtodo undone <编号...>、/xtodo edit <编号> <新内容>、/xtodo prio <编号> <high|med|low|none>、/xtodo due <编号> <日期|clear>、/xtodo rm <编号...>、/xtodo clear [all]",
		"• AI 助手：/xtodo ai <自然语言指令>、/xtodo extract <文本或回复消息>、/xtodo split <编号>、/xtodo plan、/xtodo review、/xtodo ask <问题>",
		"• 模型设置：/xtodo model [别名或provider/model | reset]",
		"• 常用标签：#group（群待办）、#preview（AI 只预览不落盘）、#global（配合 model 设全局 /todo）、/x<模型> todo ...（临时指定模型）",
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

func parseTodoIntent(inv dsl.Invocation, rest string) (todoIntent, error) {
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
			return nil, usageError("/xtodo ai <自然语言指令>（或回复一条消息）", "/xtodo ai 帮我加个明天下午3点开会的高优待办，顺便把1号标完成")
		}
		return todoMutateIntent{subCmd: "ai", userPrompt: userPrompt, mode: mode}, nil
	case "extract", "提取":
		userPrompt := combineTodoUserInput(tail, inv.Ref)
		if userPrompt == "" && inv.Attachment == nil {
			return nil, usageError("/xtodo extract <文本内容>（或回复消息/带图）", "/xtodo extract 今晚记得交报告，周末去买菜")
		}
		return todoMutateIntent{subCmd: "extract", userPrompt: userPrompt, mode: mode, extractMode: true}, nil
	case "split", "拆解":
		idStr, extraHint := splitArg(tail)
		id, err := parseSingleTodoID(idStr)
		if err != nil {
			return nil, usageError("/xtodo split <待办编号> [补充说明]", "/xtodo split 1")
		}
		userPrompt := fmt.Sprintf("请把待办 #%d 拆解为 3~6 个具体可执行的子步骤并用 add 动作添加到清单。", id)
		if extraHint != "" {
			userPrompt += "\n补充要求：" + extraHint
		}
		return todoMutateIntent{subCmd: "split", userPrompt: userPrompt, mode: mode, splitID: id, splitMode: true}, nil
	case "plan", "规划":
		userPrompt := "请基于我当前的未完成待办清单，为我制定清晰可执行的今日/近期行动计划。"
		if tail != "" {
			userPrompt += "\n补充要求：" + tail
		}
		return todoAdviseIntent{subCmd: "plan", userPrompt: userPrompt}, nil
	case "review", "总结":
		userPrompt := "请帮我复盘目前的待办完成情况、识别潜在卡点，并给出改进建议。"
		if tail != "" {
			userPrompt += "\n补充要求：" + tail
		}
		return todoAdviseIntent{subCmd: "review", userPrompt: userPrompt}, nil
	case "ask", "问":
		userPrompt := combineTodoUserInput(tail, inv.Ref)
		if userPrompt == "" {
			return nil, usageError("/xtodo ask <问题>", "/xtodo ask 我这周最紧急的任务是什么？")
		}
		return todoAdviseIntent{subCmd: "ask", userPrompt: userPrompt}, nil
	default:
		// Reached when invoked with an explicit model prefix (e.g., /x/claude todo ...)
		if strings.TrimSpace(rest) == "" && strings.TrimSpace(inv.Ref) == "" && inv.Attachment == nil {
			return todoAdviseIntent{
				subCmd:     "plan",
				userPrompt: "请基于我当前的未完成待办清单，为我制定清晰可执行的今日/近期行动计划。",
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
	baseBoard *TodoBoard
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
	out, err := applyTodoAIResponseWithBase(ctx, p.kv, p.scope, p.groupMode, p.mode, p.baseBoard, p.actor, rawText, modelLabel, now)
	telemetry.EndSpan(span, err)
	return out, err
}

func enrichTodo(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (EnrichOutcome, error) {
	if d == nil || d.KV == nil {
		return nil, model.ErrServiceUnavailable("未配置存储服务（Redis/KV）")
	}

	intent, err := parseTodoIntent(inv, rest)
	if err != nil {
		return nil, err
	}

	scope, groupMode := todoScope(inv)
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
					Response: textResp("当前没有未完成的待办，无需规划。\n可用 /xtodo add <内容> 或 /xtodo ai <描述> 添加"),
				}, nil
			}
		}
		if it.subCmd == "review" && board.Len() == 0 {
			return ShortCircuitOutcome{
				Response: textResp("待办清单为空，暂时没有可复盘的内容。\n可用 /xtodo add <内容> 或 /xtodo ai <描述> 添加"),
			}, nil
		}
		sysPrompt = todoAdvisorySystemPrompt(it.subCmd)
	case todoMutateIntent:
		todoMode = it.mode
		userPrompt = it.userPrompt
		if it.splitMode {
			if _, found := board.Find(it.splitID); !found {
				return nil, model.ErrMissing(fmt.Sprintf("未找到待办 #%d，请先发 /xtodo 查看编号", it.splitID))
			}
		}
		sysPrompt = todoAgentSystemPrompt(it.extractMode, it.splitMode)
	}

	var routeOverride string
	if inv.Name == "" {
		route, _, ok, err := resolveTodoModel(ctx, d.KV, inv)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, model.ErrBadInput(
				"尚未配置待办 AI 默认模型，请先用 /xtodo model <别名或模型> 设置\n示例：/xtodo model g · /xtodo model gemini/gemini-2.5-flash\n（也可临时指定模型，例如：/x/g todo " + strings.TrimSpace(rest) + "）",
			)
		}
		routeOverride = route
	}

	baseSnapshot := board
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
			baseBoard: &baseSnapshot,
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
// to KV when mode == TodoModeApply, and formats a concise user-facing summary.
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
	return applyTodoAIResponseWithBase(ctx, kv, scope, groupMode, mode, nil, actor, rawText, modelLabel, now)
}

func applyTodoAIResponseWithBase(
	ctx context.Context,
	kv store.KVStore,
	scope string,
	groupMode bool,
	mode TodoMode,
	baseBoard *TodoBoard,
	actor string,
	rawText string,
	modelLabel string,
	now time.Time,
) (string, error) {
	modelFooter := ""
	if strings.TrimSpace(modelLabel) != "" {
		modelFooter = "🤖 模型：" + strings.TrimSpace(modelLabel)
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
		return "", model.ErrServiceUnavailable("未配置存储服务（Redis/KV）")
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
		logs, actionWarnings, _ = applyTodoActions(&board, parsed.Actions, actor, now)
	} else {
		board, err = updateTodoBoard(ctx, kv, scope, func(b *TodoBoard) (bool, error) {
			if baseBoard != nil && !todoBoardsEqual(*baseBoard, *b) {
				local := TodoBoard{nextID: baseBoard.NextID(), items: baseBoard.Items()}
				var changed bool
				logs, actionWarnings, changed = applyTodoActions(&local, parsed.Actions, actor, now)
				if !changed {
					return false, nil
				}
				*b = MergeTodoBoards(*baseBoard, local, *b)
				return true, nil
			}
			var changed bool
			logs, actionWarnings, changed = applyTodoActions(b, parsed.Actions, actor, now)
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
		hdr := "📝 清单变更："
		if mode == TodoModePreview {
			hdr = "👀 预览变更（未保存）："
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
	listLabel := "📋 当前待办"
	if groupMode {
		listLabel = "📋 群待办"
	}
	footer := fmt.Sprintf("%s：%d 未完成 / %d 已完成", listLabel, pending, done)
	if modelFooter != "" {
		footer += " · " + modelFooter
	}
	sections = append(sections, footer)
	return strings.Join(sections, "\n\n"), nil
}
