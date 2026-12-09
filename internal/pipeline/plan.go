package pipeline

import (
	"net/url"
	"strconv"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"github.com/xqm32/rachibot/internal/store"
)

const (
	maxContextLength = 42
	defaultContext   = 7
)

var roleEmoji = map[string]string{
	"system":    "⚙️",
	"user":      "🤔",
	"assistant": "🤖",
	"tool":      "🔧",
}

// ResolvedAIPlan is the immutable, lowered IR passed from the planning pass to evaluation.
type ResolvedAIPlan struct {
	QQ           string
	Group        string
	Target       provider.Target
	Instructions []string
	AllMessages  []model.Message
	TurnMessages []model.Message
	RawMsg       string
	RawRef       string
	WantMemo     bool
	ImageOpts    *provider.ImageOptions
}

func formatChain(chain []string) string {
	parts := make([]string, len(chain))
	for i, c := range chain {
		parts[i] = "/" + c
	}
	return strings.Join(parts, " -> ")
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

// parseContextLength parses raw within [0, 42], returning (length, hasInput).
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

// planInstructionTags computes deduplicated, insertion-ordered Redis instruction keys
// by combining request tags and enricher extra tags and subtracting consumed tags.
func planInstructionTags(tags *dsl.TagSet, extraTags, consumedTags []string) (activeTags, keys []string) {
	extraSet := dsl.NewTagSet()
	for _, tag := range extraTags {
		if tag != "" {
			extraSet.AddBare(tag)
		}
	}
	omit := make([]string, 0, 3+len(consumedTags))
	omit = append(omit, "", "memo", "context")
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
	if len(inv.ImageData) > 0 {
		userParts = append(userParts, model.InlineFilePart{
			Data:      inv.ImageData,
			MediaType: inv.ImageMIME,
		})
	} else if img := strings.TrimSpace(inv.Image); isSupportedImageURL(img) {
		userParts = append(userParts, model.FilePart{
			MediaType: "image",
			URL:       img,
		})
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

func isSupportedImageURL(raw string) bool {
	if raw == "" {
		return false
	}
	if len(raw) >= 5 && strings.EqualFold(raw[:5], "data:") {
		return strings.Contains(raw, ",")
	}
	u, err := url.Parse(raw)
	return err == nil && (u.Scheme == "http" || u.Scheme == "https") && u.Host != ""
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
			default:
				parts[j] = pt
			}
		}
		sanitized[i] = model.Message{Role: m.Role, Parts: parts}
	}
	return sanitized
}
