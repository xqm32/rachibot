package pipeline

import (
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

// ResolvedAIPlan is the immutable, lowered IR passed from the planning pass to evaluation.
type ResolvedAIPlan struct {
	QQ             string
	Group          string
	Target         provider.Target
	ImageOpts      *provider.ImageOptions
	JevRuleYAML    string
	Versus         []provider.Target
	Judge          provider.Target
	EffectiveTags  *dsl.TagSet
	Instructions   []string
	AllMessages    []model.Message
	TurnMessages   []model.Message
	EnrichedText   string
	RawMsg         string
	RawRef         string
	JudgeQuestion  string
	WantMemo       bool
	SkipContext    bool
	ExplicitLen    int
	HasExplicitLen bool
	PostProcess    command.PostProcessor
}

func validateTarget(loc i18n.Locale, target provider.Target, instructions []string) (string, error) {
	switch t := target.(type) {
	case nil:
		return "", model.ErrBadInput(i18n.ByLocale(loc, "不支持的模型目标格式", "Unsupported model target format"))
	case provider.GeminiTarget, provider.OpenRouterTarget, provider.OpenCodeTarget:
		_ = t
		return "", nil
	case provider.JevTarget:
		if len(instructions) == 0 || strings.TrimSpace(instructions[0]) == "" {
			return "", model.ErrBadInput(i18n.ByLocale(loc,
				"该决策模型需要通过 #标签 指定 YAML 规则\n示例：/x/jev/openai/gpt-5#judge 待评估内容",
				"This decision model requires a #tag pointing to a YAML rule\nExample: /x/jev/openai/gpt-5#judge content",
			))
		}
		return instructions[0], nil
	}
	return "", model.ErrBadInput(i18n.ByLocale(loc, "不支持的模型目标格式", "Unsupported model target format"))
}

type versusEntry struct {
	Label   string
	Text    string
	Images  []model.ImageFile
	Usage   provider.Usage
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
		} else if body == "" && len(e.Images) > 0 {
			body = fmt.Sprintf(i18n.ByLocale(loc, "[生成 %d 张图片]", "[generated %d image(s)]"), len(e.Images))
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

func aggregateVersusUsage(entries []versusEntry, judgeUsage provider.Usage) provider.Usage {
	var total provider.Usage
	for _, e := range entries {
		if e.Err != nil {
			continue
		}
		total = total.Add(e.Usage)
	}
	return total.Add(judgeUsage)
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
		return fallback, false
	}
	return parsed, true
}

var reservedInstructionTags = []string{"", "memo", "context", "vs", "zh", "en", "raw"}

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

func nonEmptyMessages(msgs []model.Message) []model.Message {
	var out []model.Message
	for _, m := range msgs {
		hasContent := false
		for _, pt := range m.Parts {
			switch v := pt.(type) {
			case nil:
			case model.TextPart:
				if strings.TrimSpace(v.Text) != "" {
					hasContent = true
				}
			case model.FilePart:
				if v.URL != "" {
					hasContent = true
				}
			case model.InlineFilePart:
				if len(v.Data) > 0 {
					hasContent = true
				}
			}
			if hasContent {
				break
			}
		}
		if hasContent {
			out = append(out, m)
		}
	}
	return out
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
