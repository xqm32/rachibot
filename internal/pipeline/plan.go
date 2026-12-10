package pipeline

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/command"
	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/ui"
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
	loc i18n.Locale,
	target provider.Target,
	instructions []string,
	messages []model.Message,
	imageOpts *provider.ImageOptions,
	enrichedText, rawMsg, rawRef string,
) (ProviderCall, error) {
	switch t := target.(type) {
	case nil:
		return nil, model.ErrBadInput(i18n.ByLocale(loc, "不支持的模型目标格式", "Unsupported model target format"))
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
			RawMsg:    joinNonEmpty(enrichedText, rawMsg),
			RawRef:    rawRef,
		}, nil
	case provider.JevTarget:
		if len(instructions) == 0 || strings.TrimSpace(instructions[0]) == "" {
			return nil, model.ErrBadInput(i18n.ByLocale(loc,
				"该决策模型需要通过 #标签 指定 YAML 规则\n示例：/x/jev/openai/gpt-5#judge 待评估内容",
				"This decision model requires a #tag pointing to a YAML rule\nExample: /x/jev/openai/gpt-5#judge content",
			))
		}
		return JevCall{
			TargetVal: t,
			State:     buildJevState(enrichedText, rawRef, rawMsg),
			RuleYAML:  instructions[0],
		}, nil
	case provider.OpenRouterTarget:
		return OpenRouterCall{
			TargetVal:    t,
			Instructions: instructions,
			Messages:     messages,
		}, nil
	}
	return nil, model.ErrBadInput(i18n.ByLocale(loc, "不支持的模型目标格式", "Unsupported model target format"))
}

// ResolvedAIPlan is the immutable, lowered IR passed from the planning pass to evaluation.
type ResolvedAIPlan struct {
	QQ                string
	Group             string
	Call              ProviderCall
	Mode              evalMode
	Instructions      []string
	AllMessages       []model.Message
	TurnMessages      []model.Message
	RawMsg            string
	RawRef            string
	JudgeQuestion     string
	WantMemo          bool
	SkipContext       bool
	ImageCacheKey     string
	ImageCacheRefresh bool
	PostProcess       command.PostProcessor
}

func (p ResolvedAIPlan) withSingleCall(call ProviderCall) ResolvedAIPlan {
	sub := p
	sub.Call = call
	sub.Mode = singleMode{}
	sub.SkipContext = false
	sub.ImageCacheKey = ""
	sub.ImageCacheRefresh = false
	sub.PostProcess = nil
	return sub
}

type evalMode interface{ isEvalMode() }

type singleMode struct{}

func (singleMode) isEvalMode() {}

type versusMode struct {
	Opponents []ProviderCall
	Judge     provider.Target
}

func (versusMode) isEvalMode() {}

type versusEntry struct {
	Label   string
	Text    string
	Usage   map[string]any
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

func formatVersusResult(loc i18n.Locale, entries []versusEntry, judgeLabel, judgeVerdict string) string {
	blocks := make([]string, 0, len(entries)+1)
	for _, e := range entries {
		hdr := fmt.Sprintf("▸ %s · %.2fs", e.Label, e.Latency.Seconds())
		body := strings.TrimSpace(e.Text)
		if e.Err != nil {
			body = "❌ " + model.UserErrorMessage(e.Err)
		}
		blocks = append(blocks, hdr+"\n"+body)
	}
	if judgeVerdict != "" {
		blocks = append(blocks, fmt.Sprintf(
			i18n.ByLocaleKey(loc, i18n.KeyVersusJudgeTitle),
			judgeLabel,
			strings.TrimSpace(judgeVerdict),
		))
	}
	return strings.Join(blocks, "\n\n"+ui.Divider+"\n\n")
}

func aggregateVersusUsage(entries []versusEntry, judgeUsage map[string]any) map[string]any {
	var totalIn, totalOut, totalReason int64
	for _, e := range entries {
		if e.Err != nil {
			continue
		}
		inTok, outTok, reasonTok := extractGenAITokens(e.Usage)
		totalIn += inTok
		totalOut += outTok
		totalReason += reasonTok
	}
	if len(judgeUsage) > 0 {
		inTok, outTok, reasonTok := extractGenAITokens(judgeUsage)
		totalIn += inTok
		totalOut += outTok
		totalReason += reasonTok
	}
	if totalIn+totalOut+totalReason == 0 {
		return nil
	}
	usage := map[string]any{
		"prompt_tokens":     totalIn,
		"completion_tokens": totalOut,
		"total_tokens":      totalIn + totalOut,
	}
	if totalReason > 0 {
		usage["thoughtsTokenCount"] = totalReason
	}
	return usage
}

func extractGenAITokens(usage map[string]any) (inputTokens, outputTokens, reasoningTokens int64) {
	if len(usage) == 0 {
		return 0, 0, 0
	}
	inputTokens = firstUsageInt64(usage, "promptTokenCount", "prompt_tokens")
	outputTokens = firstUsageInt64(usage, "candidatesTokenCount", "completion_tokens")
	reasoningTokens = firstUsageInt64(usage, "thoughtsTokenCount")
	return inputTokens, outputTokens, reasoningTokens
}

func firstUsageInt64(usage map[string]any, keys ...string) int64 {
	for _, k := range keys {
		raw, ok := usage[k]
		if !ok || raw == nil {
			continue
		}
		switch v := raw.(type) {
		case int:
			return int64(v)
		case int32:
			return int64(v)
		case int64:
			return v
		case float64:
			return int64(v)
		}
	}
	return 0
}

func extractTextParts(parts []model.Part) string {
	var out []string
	for _, pt := range parts {
		if tp, ok := pt.(model.TextPart); ok {
			if trimmed := strings.TrimSpace(tp.Text); trimmed != "" {
				out = append(out, trimmed)
			}
		}
	}
	return strings.Join(out, "\n\n")
}

func joinNonEmpty(sections ...string) string {
	out := make([]string, 0, len(sections))
	for _, s := range sections {
		if strings.TrimSpace(s) != "" {
			out = append(out, s)
		}
	}
	return strings.Join(out, "\n\n")
}

func buildJudgeQuestion(enrichedText, rawRef, rawMsg string) string {
	var quoted string
	if rawRef != "" {
		quoted = "<quote>\n" + rawRef + "\n</quote>"
	}
	return joinNonEmpty(enrichedText, quoted, rawMsg)
}

func buildJevState(enrichedText, rawRef, rawMsg string) string {
	if enrichedText == "" && rawRef == "" {
		return rawMsg
	}
	if enrichedText == "" && rawMsg == "" {
		return rawRef
	}
	return buildJudgeQuestion(enrichedText, rawRef, rawMsg)
}

func buildJudgePrompt(loc i18n.Locale, question string, entries []versusEntry) string {
	var b strings.Builder
	b.WriteString(i18n.ByLocale(
		loc,
		"请作为客观严谨的技术评审，对比以下多个模型对同一问题的回答质量，从准确性、完整性、简洁度与可执行性给出简明点评，并选出更优回答。\n\n",
		"As an objective, rigorous technical reviewer, compare the following model responses to the same prompt across accuracy, completeness, conciseness, and actionability, then declare the stronger answer.\n\n",
	))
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

func extractImageOptions(target provider.Target, tags *dsl.TagSet) (*provider.ImageOptions, []string) {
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

var reservedInstructionTags = []string{"", "memo", "context", "vs", "zh", "en"}

// planInstructionTags computes deduplicated, insertion-ordered Redis instruction keys
// by subtracting reserved and enricher-consumed tags from the effective tag set.
func planInstructionTags(tags *dsl.TagSet, consumedTags []string) (activeTags []string, keys []store.ScalarKey) {
	omit := make([]string, 0, len(reservedInstructionTags)+len(consumedTags))
	omit = append(omit, reservedInstructionTags...)
	omit = append(omit, consumedTags...)

	filtered := tags.Without(omit...)
	for _, tag := range filtered.BareKeys() {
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

func sanitizeHistoryMessages(msgs []model.Message) []model.Message {
	sanitized := make([]model.Message, len(msgs))
	for i, m := range msgs {
		parts := make([]model.Part, len(m.Parts))
		for j, pt := range m.Parts {
			switch pt.(type) {
			case model.InlineFilePart, model.FilePart:
				parts[j] = model.TextPart{Text: "[attachment omitted from history]"}
			case model.TextPart, nil:
				parts[j] = pt
			}
		}
		sanitized[i] = model.Message{Role: m.Role, Parts: parts}
	}
	return sanitized
}

func computeImageCacheKey(namespace string, call ProviderCall) string {
	if namespace == "" {
		return ""
	}
	gc, ok := call.(GeminiCall)
	if !ok || !provider.IsGeminiImageModel(gc.TargetVal.Model) {
		return ""
	}
	h := sha256.New()
	writeField := func(s string) {
		_, _ = fmt.Fprintf(h, "%d:%s\n", len(s), s)
	}
	writeField("v1")
	writeField(namespace)
	writeField(gc.TargetVal.Raw)
	writeField(gc.TargetVal.Model)
	writeField(gc.TargetVal.Variant)
	if gc.Image != nil {
		writeField("img:1")
		writeField(gc.Image.AspectRatio)
		writeField(gc.Image.ImageSize)
		writeField(gc.Image.Background)
		writeField(gc.Image.Task)
		if gc.Image.Search {
			writeField("search:1")
		} else {
			writeField("search:0")
		}
	} else {
		writeField("img:0")
	}
	_, _ = fmt.Fprintf(h, "inst:%d\n", len(gc.Instructions))
	for _, inst := range gc.Instructions {
		writeField(inst)
	}
	_, _ = fmt.Fprintf(h, "msgs:%d\n", len(gc.Messages))
	for _, m := range gc.Messages {
		writeField(string(m.Role))
		_, _ = fmt.Fprintf(h, "parts:%d\n", len(m.Parts))
		for _, pt := range m.Parts {
			switch p := pt.(type) {
			case nil:
				writeField("nil")
			case model.TextPart:
				writeField("text")
				writeField(p.Text)
			case model.FilePart:
				writeField("file")
				writeField(p.MediaType)
				writeField(p.URL)
			case model.InlineFilePart:
				writeField("inline")
				writeField(p.MediaType)
				_, _ = fmt.Fprintf(h, "%d:", len(p.Data))
				_, _ = h.Write(p.Data)
				_, _ = h.Write([]byte{'\n'})
			}
		}
	}
	sum := h.Sum(nil)
	return fmt.Sprintf("cache/%s/%s", namespace, hex.EncodeToString(sum[:16]))
}
