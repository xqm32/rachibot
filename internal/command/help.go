package command

import (
	"context"
	"slices"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

// DefaultHelpImageModel is the default Gemini Nano Banana 3 image model used for generating visual help cards.
const DefaultHelpImageModel = "gemini/gemini-nano-banana-3"

var (
	helpConsumedTags     = []string{"text", "raw", "image", "fresh", "refresh"}
	defaultHelpImageTags = dsl.NewTagSetBuilder().
				AddLabel("ratio", "3:4").
				AddLabel("size", "2K").
				Build()
)

const (
	helpImageSystemPrompt = `你是一名擅长消费级产品引导与信息可视化（如 Linear / Raycast / Notion 速查卡）的资深平面设计师。
请将附带的 <help_reference> 设计成一张**面向普通用户的「一看就懂、复制就能用」2D 扁平速查海报（Flat 2D UI Poster）**：铺满 100% 画布，绝对禁止 3D 透视倾斜、桌面摆拍阴影、反光玻璃或嘈杂底纹。

请把**“让第一次用的普通人 10 秒看懂怎么用”**和**“字迹大而锐利”**作为最高准则：
1. 版面层次与视觉焦点：
   - 柔和暖灰白画布 #F7F8FA，四周保留 4% 安全边距；纯白 #FFFFFF 圆角卡片（16px 圆角、1px 细边框 #E5E7EB、极轻弥散投影）。
   - **顶部通栏焦点区（「rachibot 使用指南 · 10 秒快速上手」）**：左上方主标题「rachibot 使用指南」，副标题「Telegram 群聊命令前加 /x，私聊可直接发送」；下方并排 3 枚高对比度「立即上手」示例胶囊：
     · 问 AI：「/g 你好」
     · 记上下文：「/g> 接着说」
     · 多模型 PK：「/g#vs:c 对比」
   - **主体双栏 4 张场景卡片**（仅提炼最常见、最实用的示例，**绝不堆砌冷门参数或开发术语**）：
     1. 「待办与群组互动」：todo add 买牛奶 · todo ai 整理本周任务 · vote 晚饭吃啥|火锅|烧烤 · quote add · memo 记一笔
     2. 「行情与日常工具」：$NVDA $600519 $btc（股价币价）· 100 usd（汇率）· 天气 上海 · jrrp · roll 2d6 · pick
     3. 「游戏与二次元」：hoyo（米哈游日历）· /7s 刻晴（七圣召唤）· 来点儿牌组 · free（喜加一）· steam · bv · bgm · lol
     4. 「开发者与效率工具」：gh · arxiv · tldr · calc · cron · cidr · jwt · compile · pkg
   - **底部极简收口条（「帮助的 4 种打开方式」）**：速查图 /help · 换一张 /help fresh · 文字版 /help text · 问 AI 用法 /x/g help <问题>
2. 配色、文案与可读性（零容错）：
   - 克制现代的 4 组柔和彩色小徽章标头（靛蓝 #4F46E5 · 翠绿 #059669 · 琥珀 #D97706 · 玫瑰 #E11D48），主文字统一深石板黑 #0F172A，辅助说明用中灰 #475569，避免花哨彩虹块干扰视线。
   - **每条功能都用「[浅灰等宽示例胶囊 #F1F5F9] + 2~6 字直白中文说明」排版**，中英文与数字之间保持清晰半角间距，使用标准中文标点；保证手机屏无需放大即锐利可读，留白 >= 25%，绝不塞入小字墙、粘连字体或错别字；命令符号（/ # > $）必须严格忠于原文。`

	helpTextSystemPrompt = `你是 rachibot 的贴心使用向导。请严格依据附带的 <reference> 文档，用清晰、通俗、中英文留白规范的中文回答用户问题：优先直接给出可复制粘贴的示例（例如 Telegram 群聊可发 /x/g 你好），再用一句话说明怎么用，避免堆砌生涩的底层术语；若文档未提及某功能，请如实说明。`
)

func parseHelpArgs(inv dsl.Invocation, rest string) (wantText, forceRaw, wantImage, forceFresh bool, focus string) {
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
		if inv.Tags.Has("fresh") || inv.Tags.Has("refresh") {
			forceFresh = true
		}
	}

	trimmed := strings.TrimSpace(rest)
	if trimmed == "" {
		return wantText, forceRaw, wantImage, forceFresh, ""
	}

	first, tail := splitFirstWord(trimmed)
	switch strings.ToLower(first) {
	case "raw":
		return true, true, wantImage, forceFresh, strings.TrimSpace(tail)
	case "text":
		return true, forceRaw, wantImage, forceFresh, strings.TrimSpace(tail)
	case "fresh", "refresh":
		return wantText, forceRaw, wantImage, true, strings.TrimSpace(tail)
	default:
		return wantText, forceRaw, wantImage, forceFresh, trimmed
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
	b.WriteString("请依据下方 <help_reference>，制作一张面向普通用户的「rachibot 使用指南」2D 扁平 Bento Grid 速查图：顶部突出「10 秒快速上手」，中间呈现四大高频场景卡片，底部收口「帮助的 4 种打开方式」；只挑最常用、复制就能用的示例并保证字体大而锐利、留白充足、一看就懂。")
	if focus != "" {
		b.WriteString("\n\n<user_focus>\n用户指定主题或风格偏好：「")
		b.WriteString(focus)
		b.WriteString("」。请在保持 2D 清晰排版与可读性的前提下优先呈现该主题或视觉风格。\n</user_focus>")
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
	wantText, forceRaw, wantImage, forceFresh, focus := parseHelpArgs(inv, rest)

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
			ConsumedTags:       slices.Clone(helpConsumedTags),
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

	var cachePolicy ImageCachePolicy
	if focus == "" {
		cachePolicy = ImageCachePolicy{
			Namespace: "help",
			Refresh:   forceFresh,
		}
	}

	empty := ""
	return ContinueOutcome{Delta: PromptDelta{
		MsgOverride:        &empty,
		RouteOverride:      route,
		ExtraTags:          defaultHelpImageTags,
		ConsumedTags:       slices.Clone(helpConsumedTags),
		InlineInstructions: instructions,
		Parts:              []model.Part{model.TextPart{Text: buildHelpImagePrompt(focus)}},
		ImageCache:         cachePolicy,
		SkipContext:        true,
	}}, nil
}
