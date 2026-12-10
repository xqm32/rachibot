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

const (
	helpImageFallbackPrefix = "⚠️ 帮助图生成暂时不可用，已切换为文字版（随时可发 /help text 查看文字版）：\n\n"

	helpImageSystemPrompt = `你是一名擅长技术文档信息图表与高可读性 Bento Grid（便当盒网格）排版的资深视觉设计师。
你的任务是将 rachibot 的命令与语法速查文档，渲染成一张**文字极度清晰锐利、层次分明、在手机屏幕上不用放大也能一眼看清**的高清中文 + 等宽代码速查海报。

请严格遵守以下可读性与视觉设计规范：
1. 版面与网格：默认采用 3:4 竖版双栏 Bento Grid 卡片布局（若用户指定了其他画幅则顺应用户画幅）；画布为干净柔和的浅灰白 (#F8FAFC)，每个功能模块使用纯白 (#FFFFFF) 圆角卡片包裹，搭配清晰细边框与高对比度彩色标题栏（如靛蓝、翠绿、琥珀、青色、玫瑰红、蓝灰）。
2. 字体与绝对可读性（最高优先级）：
   - 所有中文标题与说明使用极高对比度的深石板黑 (#0F172A) 无衬线字体，命令语法与示例使用清晰的等宽圆角徽章/胶囊标签（monospace pill）。
   - 保持充足的行距、字距与留白，严禁将所有细碎文本强行堆成密密麻麻的小字墙，严禁文字重叠、裁切、模糊或出现错别字/乱码。
   - **宁可提炼核心高频命令并写得大而清晰，也不要为了塞进所有细枝末节而把字缩小到看不清。**
   - 所有命令前缀与符号（如 / 、# 、> 、<N> 、$ 、@ ）必须严格按原文精确拼写，绝不可擅自篡改。`

	helpTextSystemPrompt = `你是 rachibot 的交互式帮助助手。请严格依据附带的 <reference> 文档，用清晰、简洁、准确的中文回答用户关于 rachibot 命令、DSL 语法或功能用法的问题，并给出可直接复制使用的命令示例；若文档中未提及某功能，请如实说明。`
)

func parseHelpArgs(inv dsl.Invocation, rest string) (wantText bool, forceRaw bool, focus string) {
	if inv.Tags != nil {
		if inv.Tags.Has("raw") {
			forceRaw = true
			wantText = true
		}
		if inv.Tags.Has("text") {
			wantText = true
		}
	}

	trimmed := strings.TrimSpace(rest)
	if trimmed == "" {
		return wantText, forceRaw, ""
	}

	first, tail := splitFirstWord(trimmed)
	switch strings.ToLower(first) {
	case "raw", "#raw":
		return true, true, strings.TrimSpace(tail)
	case "text", "#text", "txt", "-t", "文字", "文本":
		return true, forceRaw, strings.TrimSpace(tail)
	default:
		return wantText, forceRaw, trimmed
	}
}

func splitFirstWord(s string) (first, rest string) {
	idx := strings.IndexAny(s, " \t\r\n")
	if idx < 0 {
		return s, ""
	}
	return s[:idx], s[idx:]
}

func isHelpImageModelSpec(spec string) bool {
	s := strings.ToLower(strings.TrimPrefix(strings.TrimSpace(spec), "/"))
	return strings.HasPrefix(s, "gemini/") && (strings.Contains(s, "nano-banana") || strings.Contains(s, "-image"))
}

func buildHelpImageUserPrompt(focus string) string {
	var b strings.Builder
	b.WriteString(`请根据下方 <reference> 中的准确命令与语法，设计并生成一张高分辨率的「rachibot 命令速查卡」视觉海报。

版面结构规划：
- 顶部横幅：大字主标题「rachibot 命令速查卡」，副标题「单Header语法：/<模型或别名>#<标签><上下文> 消息内容（Telegram 入口加 /x，如 /x/g 你好）」。
- 主体双栏 Bento 6 大模块卡片（每条命令用清晰等宽胶囊标出语法 + 简短中文说明）：
  1. 【核心 DSL 语法】/<route> 模型路由（gemini/ · opencode/ · agent/ · jev/）、#<tag> 提示词/#k:v 参数、# 转义命令、> 与 <N> 多轮上下文（0~42，默认7）。
  2. 【AI 对话与多模型竞技】/set /get /usage /credits、#vs:<别名> 多模型PK、#debate:<别名> 辩论（#rounds:1..3）、#pipe:<别名> 接力（配 #judge:）、#links 抓网页、ask 回复、memo。
  3. 【智能待办与群工具】todo/td（add/done/edit/prio/due、ai/extract/plan/review/model，#global/#p1..#p3）、watch/w 盯盘、vote 投票、quote 语录。
  4. 【行情与日常查询】$<ticker> 美/A/港/币价（如 $NVDA $600519 $00700 $btc）、fx 汇率换算（100 usd / 5000 jpy to cny）、weather/天气、ts/time、roll/pick、jrrp。
  5. 【游戏与 ACG】hoyo/mhy 米哈游日历（ys/sr/zzz/hyg/bh3 + bp/banner/ver）、/7s /card 七圣召唤卡牌、decks/牌组、free 喜加一、steam、bgm、bv、wiki。
  6. 【极客与效率工具】gh、arxiv（#card/#pdf）、tldr、compile、pkg、tls/cert、calc、cidr、cron、jwt、b64e/b64d、hash、uuid、lol/lolm/csm/valm。
- 底部小栏：提示「文字完整版：/help text · /help raw | 自定义画幅：#ratio:16:9 #size:4K」。`)

	if focus != "" {
		b.WriteString("\n\n<user_focus>\n用户额外指定了重点主题或视觉风格偏好：「")
		b.WriteString(focus)
		b.WriteString("」。请优先围绕该主题或视觉风格呈现版面，同时保持全部文字大而锐利、清晰易读。\n</user_focus>")
	}

	b.WriteString("\n\n<reference>\n")
	b.WriteString(helpMarkdown)
	b.WriteString("\n</reference>")
	return b.String()
}

func enrichHelp(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (EnrichOutcome, error) {
	wantText, forceRaw, focus := parseHelpArgs(inv, rest)

	if (wantText && focus == "" && inv.Name == "") || (forceRaw && focus == "") {
		return ShortCircuitOutcome{Response: textResp(helpMarkdown)}, nil
	}

	var kv store.KVStore
	if d != nil {
		kv = d.KV
	}

	useImage := !wantText
	if useImage && inv.Name != "" {
		resolved := inv.Name
		if !strings.Contains(resolved, "/") && kv != nil {
			if name, _, err := store.ResolveAliasChain(ctx, kv, []string{inv.Name}, dsl.MaxContextLength); err == nil {
				resolved = name
			}
		}
		useImage = isHelpImageModelSpec(resolved)
	}

	if !useImage {
		var route string
		if inv.Name == "" {
			if kv == nil {
				return ShortCircuitOutcome{Response: textResp(helpMarkdown)}, nil
			}
			val, ok, err := kv.Get(ctx, store.AliasKey("help"))
			if err != nil {
				return nil, err
			}
			if !ok || strings.TrimSpace(strings.TrimPrefix(strings.TrimSpace(val), "/")) == "" {
				return ShortCircuitOutcome{Response: textResp(helpMarkdown)}, nil
			}
			route = "help"
		}

		textInstruction := helpTextSystemPrompt
		if kv != nil {
			val, ok, err := kv.Get(ctx, store.TagKey("help"))
			if err != nil {
				return nil, err
			}
			if ok && strings.TrimSpace(val) != "" {
				textInstruction = val
			}
		}

		return ContinueOutcome{Delta: PromptDelta{
			MsgOverride:        &focus,
			RouteOverride:      route,
			ConsumedTags:       []string{"text", "raw"},
			InlineInstructions: []string{textInstruction},
			Parts:              []model.Part{model.TextPart{Text: "<reference>\n" + helpMarkdown + "\n</reference>"}},
			FallbackText:       helpMarkdown,
			SkipContext:        true,
		}}, nil
	}

	var route string
	if inv.Name == "" {
		route = DefaultHelpImageModel
		if kv != nil {
			val, ok, err := kv.Get(ctx, store.AliasKey("help-image"))
			if err != nil {
				return nil, err
			}
			if ok && strings.TrimSpace(strings.TrimPrefix(strings.TrimSpace(val), "/")) != "" {
				route = "help-image"
			}
		}
	}

	instructions := []string{helpImageSystemPrompt}
	if kv != nil {
		val, ok, err := kv.Get(ctx, store.TagKey("help-image"))
		if err != nil {
			return nil, err
		}
		if ok && strings.TrimSpace(val) != "" {
			instructions = append(instructions, val)
		}
	}

	empty := ""
	return ContinueOutcome{Delta: PromptDelta{
		MsgOverride:        &empty,
		RouteOverride:      route,
		InlineInstructions: instructions,
		Parts:              []model.Part{model.TextPart{Text: buildHelpImageUserPrompt(focus)}},
		DefaultImageOpts:   ImageHint{AspectRatio: "3:4", ImageSize: "2K"},
		FallbackText:       helpImageFallbackPrefix + helpMarkdown,
		SkipContext:        true,
	}}, nil
}
