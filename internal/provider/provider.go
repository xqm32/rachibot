// Package provider defines AI provider ports and model specification parsing.
package provider

import (
	"context"
	"strings"

	"github.com/xqm32/rachibot/internal/model"
)

// ModelSpec represents a parsed model routing specification from a command chain.
type ModelSpec struct {
	Raw      string
	Prefix   string // "gemini" | "opencode" | "agent" | "jev" | "openrouter"
	Model    string
	Provider string
	Variant  string
}

// ParseModelSpec parses a model specification such as:
//   - gemini/<model>[$variant]
//   - opencode/<provider>/<model>[$variant] (legacy /<variant> also supported)
//   - agent/<model>[@provider][$variant]
//   - jev/<model>
//   - <model>[@provider][$variant]
func ParseModelSpec(raw string) ModelSpec {
	switch {
	case strings.HasPrefix(raw, "gemini/"):
		m, v := splitVariant(strings.TrimPrefix(raw, "gemini/"))
		return ModelSpec{Raw: raw, Prefix: "gemini", Model: m, Variant: v}
	case strings.HasPrefix(raw, "opencode/"):
		rest, variant := splitVariant(strings.TrimPrefix(raw, "opencode/"))
		spec := ModelSpec{Raw: raw, Prefix: "opencode", Variant: variant}
		if variant != "" {
			if prov, mod, ok := strings.Cut(rest, "/"); ok {
				spec.Provider, spec.Model = prov, mod
			} else {
				spec.Provider = rest
			}
			return spec
		}
		parts := strings.SplitN(rest, "/", 4)
		if len(parts) >= 1 {
			spec.Provider = parts[0]
		}
		if len(parts) >= 2 {
			spec.Model = parts[1]
		}
		if len(parts) >= 3 {
			spec.Variant = parts[2]
		}
		return spec
	case strings.HasPrefix(raw, "agent/"):
		m, p, v := splitModelProviderVariant(strings.TrimPrefix(raw, "agent/"))
		return ModelSpec{Raw: raw, Prefix: "agent", Model: m, Provider: p, Variant: v}
	case strings.HasPrefix(raw, "jev/"):
		return ModelSpec{Raw: raw, Prefix: "jev", Model: strings.TrimPrefix(raw, "jev/")}
	default:
		m, p, v := splitModelProviderVariant(raw)
		return ModelSpec{Raw: raw, Prefix: "openrouter", Model: m, Provider: p, Variant: v}
	}
}

func splitVariant(s string) (modelName, variant string) {
	if modelName, variant, ok := strings.Cut(s, "$"); ok {
		return modelName, variant
	}
	return s, ""
}

func splitModelProviderVariant(s string) (modelName, provider, variant string) {
	base, variant := splitVariant(s)
	if modelName, provider, ok := strings.Cut(base, "@"); ok {
		return modelName, provider, variant
	}
	return base, "", variant
}

// ImageOptions configures native image generation parameters (e.g., Nano Banana / Gemini Image).
type ImageOptions struct {
	AspectRatio string
	ImageSize   string
	Background  string
	Task        string
	Search      bool
}

// IsGeminiImageModel reports whether model identifies a Gemini native image generation model
// (e.g., nano-banana-pro-preview, gemini-nano-banana-2.1, gemini-nano-banana-3, or *-image*).
func IsGeminiImageModel(model string) bool {
	m := strings.ToLower(strings.TrimSpace(model))
	return strings.Contains(m, "nano-banana") || strings.Contains(m, "-image")
}

// GenerateRequest carries normalized inputs to an AI provider adapter.
type GenerateRequest struct {
	Model        string
	Provider     string
	Variant      string
	AgentMode    bool
	User         string
	Instructions []string
	Messages     []model.Message
	Image        *ImageOptions
	// RawMsg and RawRef preserve the original text for agentic backends like OpenCode.
	RawMsg string
	RawRef string
}

// GenerateResult holds the normalized output returned by an AI provider adapter.
type GenerateResult struct {
	Text     string
	Images   []model.ImageFile
	Usage    map[string]any
	ModelID  string
	Messages []model.Message
}

// Provider generates completions for a GenerateRequest.
type Provider interface {
	Generate(ctx context.Context, req GenerateRequest) (GenerateResult, error)
}

// Decider evaluates structured YAML questions against a state string (OpenRouter Alpha Decisions).
type Decider interface {
	Decide(ctx context.Context, modelID, state, questionsYAML, user string) (GenerateResult, error)
}
