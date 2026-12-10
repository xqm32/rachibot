package pipeline

import (
	"fmt"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/command"
	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"github.com/xqm32/rachibot/internal/store"
)

const (
	maxContextLength = dsl.MaxContextLength
	defaultContext   = 7
)

var roleEmoji = map[model.Role]string{
	model.RoleSystem:    "⚙️",
	model.RoleUser:      "🤔",
	model.RoleAssistant: "🤖",
	model.RoleTool:      "🔧",
}

// ProviderCall is a sealed Sum Type representing a provider-specific lowered generation call.
// Mutually exclusive fields (Image options on Gemini, RuleYAML on Jev, RawMsg/RawRef on OpenCode)
// are only representable on their corresponding concrete variants.
type ProviderCall interface {
	isProviderCall()
	Backend() string
	ModelID() string
	RawSpec() string
	Target() provider.Target
}

// GeminiCall carries a validated Google Gemini request payload.
type GeminiCall struct {
	TargetVal    provider.GeminiTarget
	Instructions []string
	Messages     []model.Message
	Image        *provider.ImageOptions
}

func (GeminiCall) isProviderCall() {}

// Backend returns the backend identifier.
func (c GeminiCall) Backend() string { return c.TargetVal.Backend() }

// ModelID returns the resolved model identifier.
func (c GeminiCall) ModelID() string { return c.TargetVal.ModelID() }

// RawSpec returns the normalized target specification.
func (c GeminiCall) RawSpec() string { return c.TargetVal.RawSpec() }

// Target returns the underlying provider.Target.
func (c GeminiCall) Target() provider.Target { return c.TargetVal }

// OpenRouterCall carries a validated OpenRouter chat/agent request payload.
type OpenRouterCall struct {
	TargetVal    provider.OpenRouterTarget
	Instructions []string
	Messages     []model.Message
}

func (OpenRouterCall) isProviderCall() {}

// Backend returns the backend identifier.
func (c OpenRouterCall) Backend() string { return c.TargetVal.Backend() }

// ModelID returns the resolved model identifier.
func (c OpenRouterCall) ModelID() string { return c.TargetVal.ModelID() }

// RawSpec returns the normalized target specification.
func (c OpenRouterCall) RawSpec() string { return c.TargetVal.RawSpec() }

// Target returns the underlying provider.Target.
func (c OpenRouterCall) Target() provider.Target { return c.TargetVal }

// OpenCodeCall carries a validated OpenCode v2 request payload.
type OpenCodeCall struct {
	TargetVal provider.OpenCodeTarget
	RawMsg    string
	RawRef    string
}

func (OpenCodeCall) isProviderCall() {}

// Backend returns the backend identifier.
func (c OpenCodeCall) Backend() string { return c.TargetVal.Backend() }

// ModelID returns the resolved model identifier.
func (c OpenCodeCall) ModelID() string { return c.TargetVal.ModelID() }

// RawSpec returns the normalized target specification.
func (c OpenCodeCall) RawSpec() string { return c.TargetVal.RawSpec() }

// Target returns the underlying provider.Target.
func (c OpenCodeCall) Target() provider.Target { return c.TargetVal }

// JevCall carries a validated Alpha Decisions evaluation request with a non-empty YAML rule.
type JevCall struct {
	TargetVal provider.JevTarget
	State     string
	RuleYAML  string
}

func (JevCall) isProviderCall() {}

// Backend returns the backend identifier.
func (c JevCall) Backend() string { return c.TargetVal.Backend() }

// ModelID returns the resolved model identifier.
func (c JevCall) ModelID() string { return c.TargetVal.ModelID() }

// RawSpec returns the normalized target specification.
func (c JevCall) RawSpec() string { return c.TargetVal.RawSpec() }

// Target returns the underlying provider.Target.
func (c JevCall) Target() provider.Target { return c.TargetVal }

func buildProviderCall(
	target provider.Target,
	instructions []string,
	messages []model.Message,
	imageOpts *provider.ImageOptions,
	rawMsg, rawRef string,
) (ProviderCall, error) {
	switch t := target.(type) {
	case nil:
		return nil, model.ErrBadInput("不支持的模型目标格式")
	case provider.GeminiTarget:
		return GeminiCall{
			TargetVal:    t,
			Instructions: instructions,
			Messages:     messages,
			Image:        imageOpts,
		}, nil
	case provider.OpenCodeTarget:
		return OpenCodeCall{
			TargetVal: t,
			RawMsg:    rawMsg,
			RawRef:    rawRef,
		}, nil
	case provider.JevTarget:
		if len(instructions) == 0 || strings.TrimSpace(instructions[0]) == "" {
			return nil, model.ErrBadInput("该决策模型需要通过 #标签 指定 YAML 规则\n示例：/x/jev/openai/gpt-5#judge 待评估内容")
		}
		state := rawMsg
		if rawRef != "" {
			state = rawRef
		}
		return JevCall{
			TargetVal: t,
			State:     state,
			RuleYAML:  instructions[0],
		}, nil
	case provider.OpenRouterTarget:
		return OpenRouterCall{
			TargetVal:    t,
			Instructions: instructions,
			Messages:     messages,
		}, nil
	}
	return nil, model.ErrBadInput("不支持的模型目标格式")
}

// ResolvedAIPlan is the immutable, lowered IR passed from the planning pass to evaluation.
type ResolvedAIPlan struct {
	QQ           string
	Group        string
	Call         ProviderCall
	Mode         evalMode
	Instructions []string
	AllMessages  []model.Message
	TurnMessages []model.Message
	RawMsg       string
	RawRef       string
	WantMemo     bool
	SkipContext  bool
	FallbackText string
	PostProcess  command.PostProcessor
}

func (p ResolvedAIPlan) withSingleSubCall(
	target provider.Target,
	instructions []string,
	messages []model.Message,
	rawMsg, rawRef string,
) (ResolvedAIPlan, error) {
	call, err := buildProviderCall(target, instructions, messages, nil, rawMsg, rawRef)
	if err != nil {
		return ResolvedAIPlan{}, err
	}
	sub := p
	sub.Call = call
	sub.Mode = singleMode{}
	sub.Instructions = instructions
	sub.AllMessages = messages
	sub.RawMsg = rawMsg
	sub.RawRef = rawRef
	sub.SkipContext = false
	sub.FallbackText = ""
	sub.PostProcess = nil
	return sub, nil
}

type evalMode interface{ isEvalMode() }

type singleMode struct{}

func (singleMode) isEvalMode() {}

type versusMode struct {
	Opponents []provider.Target
	Judge     provider.Target
}

func (versusMode) isEvalMode() {}

type debateMode struct {
	Opponent provider.Target
	Rounds   int
	Judge    provider.Target
}

func (debateMode) isEvalMode() {}

type pipeMode struct {
	Stages []provider.Target
}

func (pipeMode) isEvalMode() {}

type versusEntry struct {
	Label   string
	Text    string
	Latency time.Duration
	Err     error
}

func formatContenderLabel(idx int, t provider.Target) string {
	badges := []string{"🅰️", "🅱️", "🅲", "🅳"}
	badge := "🤖"
	if idx >= 0 && idx < len(badges) {
		badge = badges[idx]
	}
	return fmt.Sprintf("%s %s (%s)", badge, t.RawSpec(), t.Backend())
}

func formatVersusResult(entries []versusEntry, judgeLabel, judgeVerdict string) string {
	blocks := make([]string, 0, len(entries)+1)
	for _, e := range entries {
		hdr := fmt.Sprintf("━━ %s · %.2fs ━━", e.Label, e.Latency.Seconds())
		body := strings.TrimSpace(e.Text)
		if e.Err != nil {
			body = "❌ " + model.UserErrorMessage(e.Err)
		}
		blocks = append(blocks, hdr+"\n"+body)
	}
	if judgeVerdict != "" {
		blocks = append(blocks, fmt.Sprintf("━━ ⚖️ 裁判 %s ━━\n%s", judgeLabel, strings.TrimSpace(judgeVerdict)))
	}
	return strings.Join(blocks, "\n\n")
}

type debateTurn struct {
	Round   int
	Side    string
	Model   string
	Text    string
	Latency time.Duration
}

func buildDebateTurnPrompt(topic, side string, round, totalRounds int, history []debateTurn) string {
	var b strings.Builder
	fmt.Fprintf(&b, "你正在参加一场结构化技术/观点辩论（第 %d/%d 轮，你的立场：%s）。请紧扣议题，给出有理有据、逻辑锋利且简洁的陈述；如有前序发言，请针对性反驳对方论点。\n\n",
		round, totalRounds, side)
	if strings.TrimSpace(topic) != "" {
		b.WriteString("<topic>\n")
		b.WriteString(topic)
		b.WriteString("\n</topic>\n\n")
	}
	if len(history) > 0 {
		b.WriteString("<transcript>\n")
		for _, t := range history {
			fmt.Fprintf(&b, "[第%d轮 · %s · %s]\n%s\n\n", t.Round, t.Side, t.Model, strings.TrimSpace(t.Text))
		}
		b.WriteString("</transcript>\n")
	}
	return b.String()
}

func buildDebateJudgePrompt(topic string, turns []debateTurn) string {
	var b strings.Builder
	b.WriteString("请作为客观中立的辩论裁判，综合全部轮次的攻防交锋，从论点穿透力、证据扎实度与逻辑严密性进行简明点评，并给出最终胜方。\n\n")
	if strings.TrimSpace(topic) != "" {
		b.WriteString("<topic>\n")
		b.WriteString(topic)
		b.WriteString("\n</topic>\n\n")
	}
	for _, t := range turns {
		fmt.Fprintf(&b, "<turn round=\"%d\" side=\"%s\" model=\"%s\">\n%s\n</turn>\n\n",
			t.Round, t.Side, t.Model, strings.TrimSpace(t.Text))
	}
	return b.String()
}

func formatDebateResult(turns []debateTurn, judgeLabel, judgeVerdict string) string {
	blocks := make([]string, 0, len(turns)+1)
	for _, t := range turns {
		icon := "🟦"
		if t.Side == "反方" {
			icon = "🟥"
		}
		hdr := fmt.Sprintf("━━ %s 第%d轮 · %s (%s) · %.2fs ━━", icon, t.Round, t.Side, t.Model, t.Latency.Seconds())
		blocks = append(blocks, hdr+"\n"+strings.TrimSpace(t.Text))
	}
	if judgeVerdict != "" {
		blocks = append(blocks, fmt.Sprintf("━━ ⚖️ 裁判 %s ━━\n%s", judgeLabel, strings.TrimSpace(judgeVerdict)))
	}
	return strings.Join(blocks, "\n\n")
}

func buildPipeStagePrompt(originalMsg, prevModel, prevOutput string, stageIdx, totalStages int) string {
	var b strings.Builder
	fmt.Fprintf(&b, "你处于多模型接力管道的第 %d/%d 阶段。请基于上一阶段模型（%s）的输出继续审查、深化、提炼或完成原始任务，直接输出高质量结果。\n\n",
		stageIdx, totalStages, prevModel)
	if strings.TrimSpace(originalMsg) != "" {
		b.WriteString("<original_task>\n")
		b.WriteString(originalMsg)
		b.WriteString("\n</original_task>\n\n")
	}
	b.WriteString("<previous_output>\n")
	b.WriteString(strings.TrimSpace(prevOutput))
	b.WriteString("\n</previous_output>\n")
	return b.String()
}

func formatPipeResult(stageLabels []string, totalLatency time.Duration, finalText string) string {
	hdr := fmt.Sprintf("━━ 🔗 %s · %.2fs ━━", strings.Join(stageLabels, " → "), totalLatency.Seconds())
	return hdr + "\n" + strings.TrimSpace(finalText)
}

func buildJudgePrompt(question string, entries []versusEntry) string {
	var b strings.Builder
	b.WriteString("请作为客观严谨的技术评审，对比以下多个模型对同一问题的回答质量，从准确性、完整性、简洁度与可执行性给出简明点评，并选出更优回答。\n\n")
	if strings.TrimSpace(question) != "" {
		b.WriteString("<question>\n")
		b.WriteString(question)
		b.WriteString("\n</question>\n\n")
	}
	for i, e := range entries {
		if e.Err != nil {
			continue
		}
		fmt.Fprintf(&b, "<candidate index=\"%d\" model=\"%s\">\n%s\n</candidate>\n\n", i+1, e.Label, e.Text)
	}
	return b.String()
}

func formatContextSummary(msgs []model.Message) string {
	var lines []string
	for _, m := range msgs {
		emoji := roleEmoji[m.Role]
		for _, part := range m.Parts {
			tp, ok := part.(model.TextPart)
			if !ok {
				continue
			}
			txt := model.TruncateRunes(strings.TrimSpace(tp.Text), 137)
			firstLine, _, _ := strings.Cut(txt, "\n")
			lines = append(lines, emoji+" "+strings.TrimSpace(firstLine))
		}
	}
	return strings.Join(lines, "\n")
}

func isGeminiImageCall(call ProviderCall) bool {
	gc, ok := call.(GeminiCall)
	return ok && provider.IsGeminiImageModel(gc.TargetVal.Model)
}

func extractImageOptions(target provider.Target, tags *dsl.TagSet, defaults command.ImageHint) (*provider.ImageOptions, []string) {
	gt, ok := target.(provider.GeminiTarget)
	if !ok || !provider.IsGeminiImageModel(gt.Model) {
		return nil, nil
	}
	var opts provider.ImageOptions
	var consumed []string
	if tags.HasBare("search") {
		opts.Search = true
		consumed = append(consumed, "search")
	}
	targets := []struct {
		keys []string
		dst  *string
	}{
		{keys: []string{"ratio", "aspect"}, dst: &opts.AspectRatio},
		{keys: []string{"size"}, dst: &opts.ImageSize},
		{keys: []string{"bg", "background"}, dst: &opts.Background},
		{keys: []string{"task"}, dst: &opts.Task},
	}
	for _, t := range targets {
		for _, k := range t.keys {
			raw, found := tags.First(k)
			if !found {
				continue
			}
			v := strings.TrimSpace(raw)
			if v == "" {
				continue
			}
			if *t.dst == "" {
				*t.dst = v
			}
		}
	}
	opts = opts.Merge(provider.ImageOptions{
		AspectRatio: defaults.AspectRatio,
		ImageSize:   defaults.ImageSize,
		Background:  defaults.Background,
		Task:        defaults.Task,
		Search:      defaults.Search,
	})
	if opts.IsZero() {
		return nil, consumed
	}
	return &opts, consumed
}

// parseContextLength parses persisted KV raw length within [0, 42], returning (length, hasInput).
func parseContextLength(raw string, fallback int) (int, bool) {
	if raw == "" {
		return fallback, false
	}
	parsed, err := strconv.Atoi(raw)
	if err != nil || parsed < 0 || parsed > maxContextLength {
		return fallback, true
	}
	return parsed, true
}

var reservedInstructionTags = []string{"", "memo", "context", "pipe", "debate", "vs", "rounds"}

// planInstructionTags computes deduplicated, insertion-ordered Redis instruction keys
// by combining request tags and enricher extra tags and subtracting reserved/consumed tags.
func planInstructionTags(tags *dsl.TagSet, extraTags, consumedTags []string) (activeTags []string, keys []store.ScalarKey) {
	extraSet := dsl.TagSetFromBare(extraTags...)
	omit := make([]string, 0, len(reservedInstructionTags)+len(consumedTags))
	omit = append(omit, reservedInstructionTags...)
	omit = append(omit, consumedTags...)

	merged := tags.Merge(extraSet).Without(omit...)
	for _, tag := range merged.BareKeys() {
		activeTags = append(activeTags, tag)
		keys = append(keys, store.TagKey(tag))
	}
	return activeTags, keys
}

func buildUserParts(inv dsl.Invocation, enrichedParts []model.Part, msg, ref string) []model.Part {
	userParts := make([]model.Part, 0, len(enrichedParts)+3)
	userParts = append(userParts, enrichedParts...)
	if inv.Attachment != nil {
		userParts = append(userParts, inv.Attachment)
	}
	if ref != "" {
		userParts = append(userParts, model.TextPart{
			Text: "<quote>\n" + ref + "\n</quote>",
		})
	}
	if msg != "" {
		userParts = append(userParts, model.TextPart{
			Text: msg,
		})
	}
	return userParts
}

const maxHistoryDataURLLen = 64 << 10 // 64 KiB

func sanitizeHistoryMessages(msgs []model.Message) []model.Message {
	sanitized := make([]model.Message, len(msgs))
	for i, m := range msgs {
		parts := make([]model.Part, len(m.Parts))
		for j, pt := range m.Parts {
			switch v := pt.(type) {
			case model.InlineFilePart:
				parts[j] = model.TextPart{Text: "[image omitted from history]"}
			case model.FilePart:
				if len(v.URL) > maxHistoryDataURLLen && len(v.URL) >= 5 && strings.EqualFold(v.URL[:5], "data:") {
					parts[j] = model.TextPart{Text: "[image omitted from history]"}
				} else {
					parts[j] = v
				}
			case model.TextPart:
				parts[j] = v
			}
		}
		sanitized[i] = model.Message{Role: m.Role, Parts: parts}
	}
	return sanitized
}
