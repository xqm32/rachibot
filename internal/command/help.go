package command

import (
	"context"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

// DefaultHelpImageModel is the default Gemini Nano Banana 3 image model used for generating visual help cards.
const DefaultHelpImageModel = "gemini/gemini-nano-banana-3"

var defaultHelpImageTags = dsl.NewTagSetBuilder().
	AddLabel("ratio", "3:4").
	AddLabel("size", "2K").
	Build()

const (
	helpImageSystemPrompt = `你是一名擅长技术文档信息图表与高可读性 Bento Grid（便当盒网格）排版的资深视觉设计师。
请将附带的 <help_reference> 文档渲染成一张**文字极度清晰锐利、层次分明、手机端不用放大即可一眼看清**的高清中文 + 等宽代码速查海报：
1. 版面结构：采用 2 栏 Bento Grid 卡片网格，严格按 <help_reference> 的六大板块分卡排版，顶部配醒目标题「rachibot 命令速查卡」与单 Header 语法副标题，底部配模式切换提示。
2. 配色与质感：浅灰白画布 (#F8FAFC)、纯白圆角卡片 (#FFFFFF) 与柔和边框、深石板黑主文字 (#0F172A)、每张卡片使用鲜明高对比度色标标题栏（靛蓝/翠绿/琥珀/青色/玫瑰/蓝灰），所有命令与语法标签用等宽胶囊（monospace pill）高亮。
3. 绝对可读性：保证充足字号、行距与留白，**宁可提炼高频命令并保证字迹大而清晰，也绝不要堆砌密密麻麻的小字墙或导致字符粘连、模糊、错字**；命令前缀与符号（/ # > <N> $ @）必须严格与原文一致。`

	helpTextSystemPrompt = `你是 rachibot 的交互式帮助助手。请严格依据附带的 <reference> 文档，用清晰、简洁、准确的中文回答用户关于 rachibot 命令、DSL 语法或功能用法的问题，并给出可直接复制使用的命令示例；若文档中未提及某功能，请如实说明。`
)

func parseHelpArgs(inv dsl.Invocation, rest string) (wantText, forceRaw, wantImage bool, focus string) {
	if inv.Tags != nil {
		if inv.Tags.Has("raw") {
			forceRaw = true
			wantText = true
		}
		if inv.Tags.Has("text") {
			wantText = true
		}
		if inv.Tags.Has("image") {
			wantImage = true
		}
	}

	trimmed := strings.TrimSpace(rest)
	if trimmed == "" {
		return wantText, forceRaw, wantImage, ""
	}

	first, tail := splitFirstWord(trimmed)
	switch strings.ToLower(first) {
	case "raw":
		return true, true, wantImage, strings.TrimSpace(tail)
	case "text":
		return true, forceRaw, wantImage, strings.TrimSpace(tail)
	default:
		return wantText, forceRaw, wantImage, trimmed
	}
}

func splitFirstWord(s string) (first, rest string) {
	idx := strings.IndexAny(s, " \t\r\n")
	if idx < 0 {
		return s, ""
	}
	return s[:idx], s[idx:]
}

func buildHelpImagePrompt(focus string) string {
	var b strings.Builder
	b.WriteString("请根据以下 <help_reference> 文档生成「rachibot 命令速查卡」信息图。")
	if focus != "" {
		b.WriteString("\n\n<user_focus>\n用户指定主题或风格偏好：「")
		b.WriteString(focus)
		b.WriteString("」。请优先突出相关命令或呈现该风格，同时确保全部中英文及命令符号大而锐利、清晰易读。\n</user_focus>")
	}
	b.WriteString("\n\n<help_reference>\n")
	b.WriteString(helpMarkdown)
	b.WriteString("\n</help_reference>")
	return b.String()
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
	wantText, forceRaw, wantImage, focus := parseHelpArgs(inv, rest)

	if (wantText && focus == "" && inv.Name == "") || (forceRaw && focus == "") {
		return ShortCircuitOutcome{Response: textResp(helpMarkdown)}, nil
	}

	var kv store.KVStore
	if d != nil {
		kv = d.KV
	}

	// Text Q&A mode when text was explicitly requested or the user routed to an explicit model without #image.
	if wantText || (inv.Name != "" && !wantImage) {
		var route string
		if inv.Name == "" {
			route = "help"
		}
		textInstruction := helpTextSystemPrompt
		if custom, err := getOptionalKV(ctx, kv, store.TagKey("help")); err != nil {
			return nil, err
		} else if strings.TrimSpace(custom) != "" {
			textInstruction = custom
		}
		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride:        &focus,
			RouteOverride:      route,
			ConsumedTags:       []string{"text", "raw"},
			InlineInstructions: []string{textInstruction},
			Parts:              []model.Part{model.TextPart{Text: "<reference>\n" + helpMarkdown + "\n</reference>"}},
			SkipContext:        true,
		}}, nil
	}

	// Visual cheat-sheet mode (bare help by default, or explicit /model#image help).
	var route string
	instructions := []string{helpImageSystemPrompt}
	if inv.Name == "" {
		route = DefaultHelpImageModel
		if kv != nil {
			vals, found, err := kv.MGet(ctx, store.AliasKey("help-image"), store.TagKey("help-image"))
			if err != nil {
				return nil, err
			}
			if found[0] && strings.TrimSpace(strings.TrimPrefix(strings.TrimSpace(vals[0]), "/")) != "" {
				route = "help-image"
			}
			if found[1] && strings.TrimSpace(vals[1]) != "" {
				instructions = append(instructions, vals[1])
			}
		}
	} else {
		if custom, err := getOptionalKV(ctx, kv, store.TagKey("help-image")); err != nil {
			return nil, err
		} else if strings.TrimSpace(custom) != "" {
			instructions = append(instructions, custom)
		}
	}

	empty := ""
	return ContinueOutcome{Delta: PromptDelta{
		MsgOverride:        &empty,
		RouteOverride:      route,
		ExtraTags:          defaultHelpImageTags,
		ConsumedTags:       []string{"image"},
		InlineInstructions: instructions,
		Parts:              []model.Part{model.TextPart{Text: buildHelpImagePrompt(focus)}},
		SkipContext:        true,
	}}, nil
}
