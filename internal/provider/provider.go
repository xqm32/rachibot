// Package provider defines typed AI backend targets, ports, and request/result DTOs.
package provider

import (
	"context"
	"strings"

	"github.com/xqm32/rachibot/internal/model"
)

// Target is a sealed Sum Type representing a parsed AI backend routing target.
// Concrete variants are GeminiTarget, OpenRouterTarget, OpenCodeTarget, and JevTarget.
type Target interface {
	isTarget()
	Backend() string
	ModelID() string
	RawSpec() string
}

// GeminiTarget routes to Google AI Studio (Gemini Developer API).
type GeminiTarget struct {
	Raw     string
	Model   string
	Variant string
}

func (GeminiTarget) isTarget() {}

// Backend returns "gemini".
func (GeminiTarget) Backend() string { return "gemini" }

// ModelID returns the Gemini model identifier.
func (t GeminiTarget) ModelID() string { return t.Model }

// RawSpec returns the unparsed model specification.
func (t GeminiTarget) RawSpec() string { return t.Raw }

// OpenRouterTarget routes to OpenRouter chat completions (or server-tool agent mode).
type OpenRouterTarget struct {
	Raw       string
	Model     string
	Provider  string
	Variant   string
	AgentMode bool
}

func (OpenRouterTarget) isTarget() {}

// Backend returns "agent" when AgentMode is enabled, otherwise "openrouter".
func (t OpenRouterTarget) Backend() string {
	if t.AgentMode {
		return "agent"
	}
	return "openrouter"
}

// ModelID returns the OpenRouter model identifier.
func (t OpenRouterTarget) ModelID() string { return t.Model }

// RawSpec returns the unparsed model specification.
func (t OpenRouterTarget) RawSpec() string { return t.Raw }

// OpenCodeTarget routes to an OpenCode v2 HTTP server session.
type OpenCodeTarget struct {
	Raw      string
	Provider string
	Model    string
	Variant  string
}

func (OpenCodeTarget) isTarget() {}

// Backend returns "opencode".
func (OpenCodeTarget) Backend() string { return "opencode" }

// ModelID returns the OpenCode model identifier.
func (t OpenCodeTarget) ModelID() string { return t.Model }

// RawSpec returns the unparsed model specification.
func (t OpenCodeTarget) RawSpec() string { return t.Raw }

// JevTarget routes to OpenRouter Alpha Decisions.
type JevTarget struct {
	Raw   string
	Model string
}

func (JevTarget) isTarget() {}

// Backend returns "jev".
func (JevTarget) Backend() string { return "jev" }

// ModelID returns the underlying decision model identifier.
func (t JevTarget) ModelID() string { return t.Model }

// RawSpec returns the unparsed model specification.
func (t JevTarget) RawSpec() string { return t.Raw }

// ParseTarget parses a model specification into a typed Target variant:
//   - gemini/<model>[$variant]
//   - opencode/<provider>/<model>[$variant] (legacy /<variant> also supported)
//   - agent/<model>[@provider][$variant]
//   - jev/<model>
//   - <model>[@provider][$variant]
func ParseTarget(raw string) Target {
	switch {
	case strings.HasPrefix(raw, "gemini/"):
		m, v := splitVariant(strings.TrimPrefix(raw, "gemini/"))
		return GeminiTarget{Raw: raw, Model: m, Variant: v}
	case strings.HasPrefix(raw, "opencode/"):
		rest, variant := splitVariant(strings.TrimPrefix(raw, "opencode/"))
		t := OpenCodeTarget{Raw: raw, Variant: variant}
		if variant != "" {
			if prov, mod, ok := strings.Cut(rest, "/"); ok {
				t.Provider, t.Model = prov, mod
			} else {
				t.Provider = rest
			}
			return t
		}
		parts := strings.SplitN(rest, "/", 4)
		if len(parts) >= 1 {
			t.Provider = parts[0]
		}
		if len(parts) >= 2 {
			t.Model = parts[1]
		}
		if len(parts) >= 3 {
			t.Variant = parts[2]
		}
		return t
	case strings.HasPrefix(raw, "agent/"):
		m, p, v := splitModelProviderVariant(strings.TrimPrefix(raw, "agent/"))
		return OpenRouterTarget{Raw: raw, Model: m, Provider: p, Variant: v, AgentMode: true}
	case strings.HasPrefix(raw, "jev/"):
		return JevTarget{Raw: raw, Model: strings.TrimPrefix(raw, "jev/")}
	default:
		m, p, v := splitModelProviderVariant(raw)
		return OpenRouterTarget{Raw: raw, Model: m, Provider: p, Variant: v}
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

// IsZero reports whether all ImageOptions fields equal the identity element.
func (o ImageOptions) IsZero() bool {
	return o.AspectRatio == "" && o.ImageSize == "" && o.Background == "" && o.Task == "" && !o.Search
}

// Merge combines two ImageOptions values using a left-biased First monoid for strings and logical OR for Search.
func (o ImageOptions) Merge(other ImageOptions) ImageOptions {
	if o.AspectRatio == "" {
		o.AspectRatio = other.AspectRatio
	}
	if o.ImageSize == "" {
		o.ImageSize = other.ImageSize
	}
	if o.Background == "" {
		o.Background = other.Background
	}
	if o.Task == "" {
		o.Task = other.Task
	}
	o.Search = o.Search || other.Search
	return o
}

// IsGeminiImageModel reports whether model identifies a Gemini native image generation model
// (e.g., nano-banana-pro-preview, gemini-nano-banana-2.1, gemini-nano-banana-3, or *-image*).
func IsGeminiImageModel(model string) bool {
	m := strings.ToLower(strings.TrimSpace(model))
	return strings.Contains(m, "nano-banana") || strings.Contains(m, "-image")
}

// GeminiRequest carries typed inputs for the Gemini Developer API adapter.
type GeminiRequest struct {
	Target       GeminiTarget
	User         string
	Instructions []string
	Messages     []model.Message
	Image        *ImageOptions
}

// OpenRouterRequest carries typed inputs for the OpenRouter chat/agent adapter.
type OpenRouterRequest struct {
	Target       OpenRouterTarget
	User         string
	Instructions []string
	Messages     []model.Message
}

// OpenCodeRequest carries typed inputs for the OpenCode v2 session adapter.
type OpenCodeRequest struct {
	Target OpenCodeTarget
	User   string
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

// GeminiProvider generates completions via Google AI Studio.
type GeminiProvider interface {
	Generate(ctx context.Context, req GeminiRequest) (GenerateResult, error)
}

// OpenRouterProvider generates chat or server-tool completions via OpenRouter.
type OpenRouterProvider interface {
	Generate(ctx context.Context, req OpenRouterRequest) (GenerateResult, error)
}

// OpenCodeProvider executes agentic sessions against an OpenCode v2 server.
type OpenCodeProvider interface {
	Generate(ctx context.Context, req OpenCodeRequest) (GenerateResult, error)
}

// Decider evaluates structured YAML questions against a state string (OpenRouter Alpha Decisions).
type Decider interface {
	Decide(ctx context.Context, target JevTarget, state, questionsYAML, user string) (GenerateResult, error)
}
