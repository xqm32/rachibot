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

// DefaultHelpImageModel is the default Gemini Nano Banana 3 image model used for generating visual help cards.
const DefaultHelpImageModel = "gemini/gemini-nano-banana-3"

var (
	helpConsumedTags     = []string{"text", "raw", "image", "fresh", "refresh"}
	defaultHelpImageTags = dsl.NewTagSetBuilder().
				AddLabel("ratio", "3:4").
				AddLabel("size", "2K").
				Build()
)

func helpMarkdownForLocale(loc i18n.Locale) string {
	if loc == i18n.En {
		return helpMarkdownEn
	}
	return helpMarkdownZh
}

func helpImageSystemPrompt(loc i18n.Locale) string {
	return i18n.ByLocale(loc,
		`你是一名擅长消费级产品引导与信息可视化（如 Linear / Raycast / Notion 速查卡）的资深平面设计师。
请将附带的 <help_reference> 设计成一张**面向普通用户的「一看就懂、复制就能用」2D 扁平速查海报（Flat 2D UI Poster）**：铺满 100% 画布，绝对禁止 3D 透视倾斜、桌面摆拍阴影、反光玻璃或嘈杂底纹。

请把**“让第一次用的普通人 10 秒看懂怎么用”**和**“字迹大而锐利”**作为最高准则：
1. 版面层次与视觉焦点：
   - 柔和暖灰白画布 #F7F8FA，四周保留 4% 安全边距；纯白 #FFFFFF 圆角卡片（16px 圆角、1px 细边框 #E5E7EB、极轻弥散投影）。
   - **顶部通栏焦点区（「rachibot 使用指南 · 10 秒快速上手」）**：左上方主标题「rachibot 使用指南」，副标题「Telegram 群聊命令前加 /x，私聊与 QQ 可直接发送」；下方并排 3 枚高对比度「立即上手」示例胶囊：
     · 问 AI：「/g 你好」
     · 记上下文：「/g> 接着说」
     · 多模型 PK：「/g#vs:c 对比」
   - **主体双栏 4 张场景卡片**（仅提炼最常见、最实用的示例，**绝不堆砌冷门参数或开发术语**）：
     1. 「待办与群组互动」：todo add 买牛奶 · todo ai 整理任务 · vote 晚饭吃啥|火锅|烧烤 · quote add · memo 记一笔
     2. 「行情与日常工具」：$NVDA $600519 $btc · 100 usd to jpy · 天气 上海 · time · calc · pick · jrrp
     3. 「游戏与二次元」：hoyo · /7s 刻晴 · decks · free · steam · bgm · match lol
     4. 「资讯、学术与偏好」：news hn · gh golang/go · arxiv · wiki · lang en · enable context
   - **底部极简收口条（「帮助的 4 种打开方式」）**：速查图 /help · 换一张 /help fresh · 文字版 /help text · 问 AI 用法 /g help <问题>
2. 配色、文案与可读性（零容错）：
   - 克制现代的 4 组柔和彩色小徽章标头（靛蓝 #4F46E5 · 翠绿 #059669 · 琥珀 #D97706 · 玫瑰 #E11D48），主文字统一深石板黑 #0F172A，辅助说明用中灰 #475569，避免花哨彩虹块干扰视线。
   - **每条功能都用「[浅灰等宽示例胶囊 #F1F5F9] + 2~6 字直白中文说明」排版**，中英文与数字之间保持清晰半角间距，使用标准中文标点；保证手机屏无需放大即锐利可读，留白 >= 25%，绝不塞入小字墙、粘连字体或错别字；命令符号（/ # > $）必须严格忠于原文。`,
		`You are a senior product & information designer specializing in clean 2D cheat-sheet posters (inspired by Linear / Raycast / Notion quickcards).
Turn the attached <help_reference> into a crisp, copy-paste-ready **Flat 2D UI Poster** filling 100% of the canvas — strictly NO 3D perspective tilt, desk mockups, glossy reflections, or noisy textures.

Prioritize **"a first-time user understands it in 10 seconds"** and **"large, razor-sharp typography"**:
1. Layout & Visual Hierarchy:
   - Soft warm off-white canvas #F7F8FA with 4% safe margins; pure white #FFFFFF rounded cards (16px radius, 1px #E5E7EB border, subtle diffused shadow).
   - **Top Banner ("rachibot Quick Guide · 10-Second Start")**: title on top-left, subtitle "Telegram groups: prefix with /x · DMs & QQ: send directly", plus 3 high-contrast quick-start pills:
     · Ask AI: "/g hello"
     · With Memory: "/g> continue"
     · Multi-Model PK: "/g#vs:c compare"
   - **2x2 Main Cards** (curate only the highest-value, everyday commands in crisp English):
     1. "Todos & Group Collabs": todo add buy milk · todo ai plan week · vote Dinner|Ramen|Pizza · quote add · memo
     2. "Markets & Daily Utilities": $NVDA $btc · 100 usd to jpy · weather Tokyo · time · calc · pick · jrrp
     3. "Gaming & Anime": hoyo · /7s Keqing · decks · free · steam 730 · bgm · match lol
     4. "News, Research & Settings": news hn · gh golang/go · arxiv · wiki · lang en · enable context
   - **Bottom Strip ("4 Ways to Get Help")**: Poster help · Regenerate help fresh · Manual help text · Ask AI /g help <question>
2. Color & Legibility (Zero Tolerance):
   - Use 4 restrained accent pill badges (#4F46E5 indigo, #059669 emerald, #D97706 amber, #E11D48 rose), deep slate body text #0F172A, secondary labels #475569.
   - Pair every feature as "[light-gray monospace pill #F1F5F9] + short 2–5 word description", >=25% whitespace, mobile-readable without zooming, zero typos; command prefixes (/, #, >, $) must match verbatim.`,
	)
}

func helpTextSystemPrompt(loc i18n.Locale) string {
	return i18n.ByLocale(loc,
		`你是 rachibot 的贴心使用向导。请严格依据附带的 <reference> 文档，用清晰、通俗、中英文留白规范的中文回答用户问题：优先直接给出可复制粘贴的示例（例如 Telegram 群聊可发 /x/g 你好），再用一句话说明怎么用；使用简洁分点列表，不要输出 Markdown 表格或代码块围栏，避免堆砌底层术语；若文档未提及某功能，请如实说明。`,
		`You are a friendly guide for rachibot. Rely strictly on the attached <reference> manual and answer in clear, concise English: lead with a ready-to-copy example (noting that Telegram groups prefix commands with /x), then explain it in one short sentence. Use clean bullet points without Markdown tables or heavy formatting. If a feature is not in the manual, say so honestly.`,
	)
}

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

func buildHelpImagePrompt(loc i18n.Locale, focus string) string {
	var b strings.Builder
	b.WriteString(i18n.ByLocale(loc,
		"请依据下方 <help_reference>，制作一张面向普通用户的「rachibot 使用指南」2D 扁平 Bento Grid 速查图：顶部突出「10 秒快速上手」，中间呈现四大高频场景卡片，底部收口「帮助的 4 种打开方式」；只挑最常用、复制就能用的示例并保证字体大而锐利、留白充足、一看就懂。",
		"Design a clean Flat 2D Bento Grid quick-reference poster for rachibot in English based on <help_reference>: top 10-second start banner, four high-frequency scenario cards in the middle, and a minimal bottom strip; pick only everyday copy-paste examples with sharp typography and generous whitespace.",
	))
	if focus != "" {
		b.WriteString(i18n.ByLocale(loc,
			"\n\n<user_focus>\n用户指定主题或风格偏好：「",
			"\n\n<user_focus>\nUser topic or style focus: \"",
		))
		b.WriteString(focus)
		b.WriteString(i18n.ByLocale(loc,
			"」。请在保持 2D 清晰排版与可读性的前提下优先呈现该主题或视觉风格。\n</user_focus>",
			"\". Prioritize this topic or visual style while keeping clean 2D layout and legibility.\n</user_focus>",
		))
	}
	b.WriteString("\n\n<help_reference>\n")
	b.WriteString(helpMarkdownForLocale(loc))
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
	loc := i18n.FromContext(ctx)
	helpDoc := helpMarkdownForLocale(loc)
	wantText, forceRaw, wantImage, forceFresh, focus := parseHelpArgs(inv, rest)

	if (wantText && focus == "" && inv.Name == "") || (forceRaw && focus == "") {
		return ShortCircuitOutcome{Response: textResp(helpDoc)}, nil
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
		textInstruction := helpTextSystemPrompt(loc)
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
			Parts:              []model.Part{model.TextPart{Text: "<reference>\n" + helpDoc + "\n</reference>"}},
			SkipContext:        true,
		}}, nil
	}

	// Visual cheat-sheet mode (bare help by default, or explicit /model#image help).
	var route string
	instructions := []string{helpImageSystemPrompt(loc)}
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
		Parts:              []model.Part{model.TextPart{Text: buildHelpImagePrompt(loc, focus)}},
		ImageCache:         cachePolicy,
		SkipContext:        true,
	}}, nil
}
