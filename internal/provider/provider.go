// Package provider defines typed AI backend targets, ports, and request/result DTOs.
package provider

import (
	"context"
	"errors"
	"fmt"
	"io"
	"math"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/netguard"
)

// DefaultMaxMediaBytes is the default per-request/per-media byte cap (25 MiB).
const DefaultMaxMediaBytes int64 = 25 << 20

var (
	defaultProviderHTTPClient = sync.OnceValue(func() *http.Client {
		return &http.Client{Timeout: 10 * time.Minute}
	})
	defaultMediaHTTPClient = sync.OnceValue(func() *http.Client {
		return netguard.NewSafePublicHTTPClient(20 * time.Second)
	})
)

// ClassifyDownloadError maps transport and URL errors from untrusted attachment/image
// downloads into DomainErrors while preserving context cancellation and deadlines.
func ClassifyDownloadError(err error, invalidMsg, unavailableMsg string) error {
	if err == nil {
		return nil
	}
	if errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
		return err
	}
	if errors.Is(err, netguard.ErrSSRFBlocked) {
		return model.WrapDomainError(model.ErrInvalidInput, invalidMsg, err)
	}
	msg := strings.ToLower(err.Error())
	if strings.Contains(msg, "ssrf blocked") ||
		strings.Contains(msg, "invalid dial") ||
		strings.Contains(msg, "disallowed redirect") ||
		strings.Contains(msg, "unsupported protocol scheme") ||
		strings.Contains(msg, "missing protocol scheme") ||
		strings.Contains(msg, "no host in request url") ||
		strings.Contains(msg, "invalid url") {
		return model.WrapDomainError(model.ErrInvalidInput, invalidMsg, err)
	}
	return model.WrapDomainError(model.ErrUnavailable, unavailableMsg, err)
}

// DefaultHTTPClient returns a shared bounded HTTP client for provider adapters constructed without an explicit client.
func DefaultHTTPClient() *http.Client {
	return defaultProviderHTTPClient()
}

// FetchMedia loads a media payload from an RFC 2397 data URL or HTTP(S) URL using client
// (defaulting to an SSRF-safe public HTTP client when nil), enforcing maxBytes and normalizing MIME type.
func FetchMedia(ctx context.Context, client *http.Client, rawURL, fallbackMIME string, maxBytes int64) ([]byte, string, error) {
	if maxBytes <= 0 {
		maxBytes = DefaultMaxMediaBytes
	}
	if len(rawURL) >= 5 && strings.EqualFold(rawURL[:5], "data:") {
		limit := int(min(maxBytes, math.MaxInt))
		data, declaredMIME, err := model.DecodeDataURL(rawURL, limit)
		if err != nil {
			msg := i18n.Pick(ctx, "媒体数据格式无效", "Invalid media data URL")
			if strings.Contains(err.Error(), "exceeds") {
				msg = i18n.Pick(ctx, "媒体体积超过限制", "Media exceeds size limit")
			}
			return nil, "", model.WrapDomainError(model.ErrInvalidInput, msg, err)
		}
		return data, ResolveMIMEType(declaredMIME, fallbackMIME, data), nil
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, rawURL, nil)
	if err != nil {
		return nil, "", model.WrapDomainError(model.ErrInvalidInput, i18n.Pick(ctx, "媒体链接无效", "Media URL is invalid"), err)
	}
	if client == nil {
		client = defaultMediaHTTPClient()
	}
	resp, err := client.Do(req)
	if err != nil {
		return nil, "", ClassifyDownloadError(
			err,
			i18n.Pick(ctx, "媒体链接无效或被安全策略拦截", "Media URL is invalid or blocked"),
			i18n.Pick(ctx, "下载媒体失败", "Failed to download media"),
		)
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	if resp.StatusCode >= 400 {
		cause := fmt.Errorf("download %s: status %d", rawURL, resp.StatusCode)
		if resp.StatusCode == http.StatusNotFound || resp.StatusCode == http.StatusBadRequest {
			return nil, "", model.WrapDomainError(model.ErrInvalidInput, i18n.Pick(ctx, "媒体链接无效或已过期", "Media URL is invalid or expired"), cause)
		}
		return nil, "", model.WrapDomainError(model.ErrUnavailable, i18n.Pick(ctx, "下载媒体失败", "Failed to download media"), cause)
	}
	if resp.ContentLength > maxBytes {
		return nil, "", model.ErrBadInput(i18n.Pick(ctx, "媒体体积超过限制", "Media exceeds size limit"))
	}
	data, err := io.ReadAll(io.LimitReader(resp.Body, maxBytes+1))
	if err != nil {
		return nil, "", ClassifyDownloadError(
			err,
			i18n.Pick(ctx, "媒体链接无效或被安全策略拦截", "Media URL is invalid or blocked"),
			i18n.Pick(ctx, "读取媒体数据失败", "Failed to read media response"),
		)
	}
	if int64(len(data)) > maxBytes {
		return nil, "", model.ErrBadInput(i18n.Pick(ctx, "媒体体积超过限制", "Media exceeds size limit"))
	}
	return data, ResolveMIMEType(resp.Header.Get("Content-Type"), fallbackMIME, data), nil
}

// ResolveMIMEType selects a normalized MIME type from headerCT, fallback, or content sniffing.
func ResolveMIMEType(headerCT, fallback string, data []byte) string {
	if ct := model.NormalizeMIME(headerCT); isUsableMIME(ct, fallback) {
		return ct
	}
	if strings.Contains(fallback, "/") {
		if fb := model.NormalizeMIME(fallback); isUsableMIME(fb, fallback) {
			return fb
		}
	}
	return model.NormalizeMIME(http.DetectContentType(data))
}

func isUsableMIME(ct, fallback string) bool {
	if ct == "" || ct == "application/octet-stream" || ct == "binary/octet-stream" {
		return false
	}
	if strings.EqualFold(strings.TrimSpace(fallback), "image") && !strings.HasPrefix(ct, "image/") {
		return false
	}
	return true
}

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
func ParseTarget(raw string) (Target, error) {
	return ParseTargetLocale(raw, i18n.Zh)
}

// ParseTargetLocale parses a model specification using loc for validation error messages.
func ParseTargetLocale(raw string, loc i18n.Locale) (Target, error) {
	cleaned := strings.TrimPrefix(strings.TrimSpace(raw), "/")
	if cleaned == "" || strings.ContainsAny(cleaned, " \t\r\n") {
		return nil, model.ErrBadInput(i18n.ByLocale(loc,
			"模型配置无效，请检查 set 别名设置",
			"Invalid model target; check your set alias settings",
		))
	}
	if strings.HasSuffix(cleaned, "/") || strings.Contains(cleaned, "//") {
		return nil, model.ErrBadInput(i18n.ByLocale(loc,
			"模型路径格式无效：",
			"Invalid model path format: ",
		) + cleaned)
	}
	switch {
	case strings.HasPrefix(cleaned, "gemini/"):
		m, v := splitVariant(strings.TrimPrefix(cleaned, "gemini/"))
		if strings.TrimSpace(m) == "" {
			return nil, model.ErrBadInput(i18n.ByLocale(loc,
				"Gemini 模型名不能为空\n示例：gemini/gemini-2.5-pro",
				"Gemini model name cannot be empty\nExample: gemini/gemini-2.5-pro",
			))
		}
		return GeminiTarget{Raw: cleaned, Model: m, Variant: v}, nil
	case strings.HasPrefix(cleaned, "opencode/"):
		rest, variant := splitVariant(strings.TrimPrefix(cleaned, "opencode/"))
		t := OpenCodeTarget{Raw: cleaned, Variant: variant}
		if variant != "" {
			if prov, mod, ok := strings.Cut(rest, "/"); ok {
				t.Provider, t.Model = prov, mod
			} else {
				t.Provider = rest
			}
		} else {
			parts := strings.Split(rest, "/")
			switch {
			case len(parts) == 1:
				t.Provider = parts[0]
			case len(parts) == 2:
				t.Provider, t.Model = parts[0], parts[1]
			case len(parts) == 3 && isKnownReasoningVariant(parts[2]):
				t.Provider, t.Model, t.Variant = parts[0], parts[1], parts[2]
			default:
				t.Provider = parts[0]
				t.Model = strings.Join(parts[1:], "/")
			}
		}
		if strings.TrimSpace(t.Provider) == "" || strings.TrimSpace(t.Model) == "" {
			return nil, model.ErrBadInput(i18n.ByLocale(loc,
				"OpenCode 模型格式需为 opencode/<provider>/<model>",
				"OpenCode target must be opencode/<provider>/<model>",
			))
		}
		return t, nil
	case strings.HasPrefix(cleaned, "agent/"):
		m, p, v := splitModelProviderVariant(strings.TrimPrefix(cleaned, "agent/"))
		if strings.TrimSpace(m) == "" {
			return nil, model.ErrBadInput(i18n.ByLocale(loc,
				"Agent 模型名不能为空\n示例：agent/anthropic/claude-sonnet-4",
				"Agent model name cannot be empty\nExample: agent/anthropic/claude-sonnet-4",
			))
		}
		return OpenRouterTarget{Raw: cleaned, Model: m, Provider: p, Variant: v, AgentMode: true}, nil
	case strings.HasPrefix(cleaned, "jev/"):
		m := strings.TrimPrefix(cleaned, "jev/")
		if strings.TrimSpace(m) == "" {
			return nil, model.ErrBadInput(i18n.ByLocale(loc,
				"Jev 决策模型名不能为空\n示例：jev/openai/gpt-5",
				"Jev decision model name cannot be empty\nExample: jev/openai/gpt-5",
			))
		}
		return JevTarget{Raw: cleaned, Model: m}, nil
	default:
		m, p, v := splitModelProviderVariant(cleaned)
		if strings.TrimSpace(m) == "" {
			return nil, model.ErrBadInput(i18n.ByLocale(loc,
				"模型名不能为空",
				"Model name cannot be empty",
			))
		}
		return OpenRouterTarget{Raw: cleaned, Model: m, Provider: p, Variant: v}, nil
	}
}

func isKnownReasoningVariant(s string) bool {
	switch s {
	case "minimal", "low", "medium", "high", "xhigh", "none", "max":
		return true
	default:
		return false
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

// Usage holds normalized token consumption and optional credit cost returned by AI providers.
type Usage struct {
	InputTokens     int64
	OutputTokens    int64
	ReasoningTokens int64
	TotalTokens     int64
	Cost            *float64
}

// IsZero reports whether all Usage fields are zero/unset.
func (u Usage) IsZero() bool {
	return u.InputTokens == 0 && u.OutputTokens == 0 && u.ReasoningTokens == 0 && u.TotalTokens == 0 && u.Cost == nil
}

// Add returns the component-wise sum of u and other without sharing Cost pointers.
func (u Usage) Add(other Usage) Usage {
	if u.IsZero() {
		return other.clone()
	}
	if other.IsZero() {
		return u.clone()
	}
	out := Usage{
		InputTokens:     u.InputTokens + other.InputTokens,
		OutputTokens:    u.OutputTokens + other.OutputTokens,
		ReasoningTokens: u.ReasoningTokens + other.ReasoningTokens,
		TotalTokens:     u.effectiveTotal() + other.effectiveTotal(),
	}
	if u.Cost != nil || other.Cost != nil {
		var c float64
		if u.Cost != nil {
			c += *u.Cost
		}
		if other.Cost != nil {
			c += *other.Cost
		}
		out.Cost = &c
	}
	return out
}

func (u Usage) clone() Usage {
	if u.Cost != nil {
		c := *u.Cost
		u.Cost = &c
	}
	return u
}

func (u Usage) effectiveTotal() int64 {
	if u.TotalTokens > 0 {
		return u.TotalTokens
	}
	return u.InputTokens + u.OutputTokens
}

// ToMap converts Usage into a Redis-compatible map preserving historical rb:v2:usage: `last` JSON keys.
func (u Usage) ToMap() map[string]any {
	if u.IsZero() {
		return map[string]any{}
	}
	m := map[string]any{
		"prompt_tokens":     u.InputTokens,
		"completion_tokens": u.OutputTokens,
		"total_tokens":      u.effectiveTotal(),
	}
	if u.ReasoningTokens > 0 {
		m["reasoning_tokens"] = u.ReasoningTokens
	}
	if u.Cost != nil {
		m["cost"] = *u.Cost
	}
	return m
}

// GenerateResult holds the normalized output returned by an AI provider adapter.
type GenerateResult struct {
	Text     string
	Images   []model.ImageFile
	Usage    Usage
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
