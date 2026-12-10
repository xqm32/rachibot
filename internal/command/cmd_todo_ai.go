package command

import (
	"context"
	"fmt"
	"slices"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel/attribute"
)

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
	if err := requireKV(ctx, d); err != nil {
		return nil, err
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

	parsed, ok := parseTodoAIResponse(loc, rawText)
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

	if err := requireKVReader(ctx, kv); err != nil {
		return "", err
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
