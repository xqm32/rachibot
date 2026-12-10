package command

import (
	"context"
	_ "embed"
	"slices"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

//go:embed help_zh.md
var helpMarkdownZh string

//go:embed help_en.md
var helpMarkdownEn string

var helpConsumedTags = []string{"text", "raw"}

func helpMarkdownForLocale(loc i18n.Locale) string {
	if loc == i18n.En {
		return helpMarkdownEn
	}
	return helpMarkdownZh
}

func helpTextSystemPrompt(loc i18n.Locale) string {
	return i18n.ByLocale(loc,
		`你是 rachibot 的贴心使用向导。请严格依据附带的 <reference> 文档，用清晰、通俗、中英文留白规范的中文回答用户问题：优先直接给出可复制粘贴的 /x 示例（例如 /x/g 你好 或 /x todo add 买牛奶），再用一句话说明怎么用；使用简洁分点列表，不要输出 Markdown 表格或代码块围栏，避免堆砌底层术语；若文档未提及某功能，请如实说明。`,
		`You are a friendly guide for rachibot. Rely strictly on the attached <reference> manual and answer in clear, concise English: lead with a ready-to-copy /x example (e.g. /x/g hello or /x todo add buy milk), then explain it in one short sentence. Use clean bullet points without Markdown tables or heavy formatting. If a feature is not in the manual, say so honestly.`,
	)
}

func parseHelpArgs(inv dsl.Invocation, rest string) (forceRaw bool, question string) {
	if inv.Tags != nil && inv.Tags.Has("raw") {
		forceRaw = true
	}

	trimmed := strings.TrimSpace(rest)
	if trimmed == "" {
		return forceRaw, ""
	}

	first, tail := splitFirstWord(trimmed)
	switch strings.ToLower(first) {
	case "raw":
		return true, strings.TrimSpace(tail)
	case "text":
		return forceRaw, strings.TrimSpace(tail)
	default:
		return forceRaw, trimmed
	}
}

func splitFirstWord(s string) (first, rest string) {
	idx := strings.IndexAny(s, " \t\r\n")
	if idx < 0 {
		return s, ""
	}
	return s[:idx], s[idx:]
}

func getOptionalKV(ctx context.Context, kv store.KVStore, key store.ScalarKey) (string, error) {
	if kv == nil {
		return "", nil
	}
	val, ok, err := kv.Get(ctx, key)
	if err != nil {
		return "", err
	}
	if !ok {
		return "", nil
	}
	return val, nil
}

func enrichHelp(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (EnrichOutcome, error) {
	loc := i18n.FromContext(ctx)
	helpDoc := helpMarkdownForLocale(loc)
	forceRaw, question := parseHelpArgs(inv, rest)

	if question == "" && (inv.Name == "" || forceRaw) {
		return ShortCircuitOutcome{Response: textResp(helpDoc)}, nil
	}

	var kv store.KVStore
	if d != nil {
		kv = d.KV
	}

	var route string
	if inv.Name == "" {
		if helpAlias, err := getOptionalKV(ctx, kv, store.AliasKey("help")); err != nil {
			return nil, err
		} else if strings.TrimSpace(helpAlias) != "" {
			route = "help"
		}
	}
	textInstruction := helpTextSystemPrompt(loc)
	if custom, err := getOptionalKV(ctx, kv, store.TagKey("help")); err != nil {
		return nil, err
	} else if strings.TrimSpace(custom) != "" {
		textInstruction = custom
	}

	return ContinueOutcome{Delta: PromptDelta{
		MsgOverride:        &question,
		RouteOverride:      route,
		ConsumedTags:       slices.Clone(helpConsumedTags),
		InlineInstructions: []string{textInstruction},
		Parts:              []model.Part{model.TextPart{Text: "<reference>\n" + helpDoc + "\n</reference>"}},
		SkipContext:        true,
	}}, nil
}
