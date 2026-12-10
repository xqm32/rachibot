// Package gemini implements the Google AI Studio (Gemini) provider adapter.
package gemini

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
	"sync"

	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
	"google.golang.org/genai"
)

var geminiTracer = otel.Tracer("rachibot/provider/gemini")

const maxDownloadBytes = 25 << 20 // 25 MiB

// Provider implements provider.Provider using the official google.golang.org/genai SDK.
type Provider struct {
	apiKey         string
	apiVersion     string
	httpClient     *http.Client
	downloadClient *http.Client

	mu     sync.Mutex
	client *genai.Client
}

// NewProvider constructs a Gemini Developer API provider.
func NewProvider(apiKey string, httpClient *http.Client) *Provider {
	if httpClient == nil {
		httpClient = provider.DefaultHTTPClient()
	}
	return &Provider{
		apiKey:         apiKey,
		apiVersion:     "v1beta",
		httpClient:     httpClient,
		downloadClient: httpClient,
	}
}

// WithAPIVersion overrides the Gemini Developer API version (default "v1beta").
func (p *Provider) WithAPIVersion(v string) *Provider {
	if trimmed := strings.TrimSpace(v); trimmed != "" {
		p.apiVersion = trimmed
	}
	return p
}

// WithDownloadHTTPClient configures a separate HTTP client (e.g., SSRF-safe public client)
// for fetching user-supplied file/image URLs while keeping httpClient for Gemini API calls.
func (p *Provider) WithDownloadHTTPClient(c *http.Client) *Provider {
	if c != nil {
		p.downloadClient = c
	}
	return p
}

func (p *Provider) getClient(ctx context.Context) (*genai.Client, error) {
	if p.apiKey == "" {
		return nil, model.ErrServiceUnavailable("GOOGLE_GENERATIVE_AI_API_KEY is not set")
	}
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.client != nil {
		return p.client, nil
	}
	clientCfg := &genai.ClientConfig{
		APIKey:      p.apiKey,
		Backend:     genai.BackendGeminiAPI,
		HTTPClient:  p.httpClient,
		HTTPOptions: genai.HTTPOptions{APIVersion: p.apiVersion},
	}
	client, err := genai.NewClient(ctx, clientCfg)
	if err != nil {
		return nil, fmt.Errorf("create gemini client: %w", err)
	}
	p.client = client
	return p.client, nil
}

// Generate sends a generation request to the Gemini Developer API.
func (p *Provider) Generate(ctx context.Context, req provider.GeminiRequest) (out provider.GenerateResult, err error) {
	ctx, span := geminiTracer.Start(ctx, "gen_ai.generate_content gemini",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("gen_ai.provider.name", "gcp.gemini"),
			attribute.String("gen_ai.operation.name", "generate_content"),
			attribute.String("gen_ai.request.model", req.Target.Model),
			attribute.String("rachibot.variant", req.Target.Variant),
			attribute.Bool("rachibot.gemini.image_model", provider.IsGeminiImageModel(req.Target.Model)),
			attribute.String("rachibot.gemini.api_version", p.apiVersion),
			attribute.Int("rachibot.message_count", len(req.Messages)),
		),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	client, err := p.getClient(ctx)
	if err != nil {
		return provider.GenerateResult{}, err
	}

	cfg := buildGenerateConfig(req)

	contents, err := p.buildContents(ctx, req.Messages)
	if err != nil {
		return provider.GenerateResult{}, err
	}

	resp, err := client.Models.GenerateContent(ctx, req.Target.Model, contents, cfg)
	if err != nil {
		return provider.GenerateResult{}, normalizeGeminiError(err)
	}

	if len(resp.Candidates) == 0 && resp.PromptFeedback != nil && resp.PromptFeedback.BlockReason != "" {
		return provider.GenerateResult{}, model.ErrBadInput(fmt.Sprintf("gemini prompt blocked: %s", resp.PromptFeedback.BlockReason))
	}

	text, images := extractCandidateOutput(resp, provider.IsGeminiImageModel(req.Target.Model))

	if len(resp.Candidates) > 0 && resp.Candidates[0] != nil && resp.Candidates[0].FinishReason != "" {
		span.SetAttributes(attribute.StringSlice("gen_ai.response.finish_reasons", []string{string(resp.Candidates[0].FinishReason)}))
	}
	if text == "" && len(images) == 0 && len(resp.Candidates) > 0 && resp.Candidates[0] != nil {
		if fr := resp.Candidates[0].FinishReason; fr != "" && fr != genai.FinishReasonStop {
			return provider.GenerateResult{}, fmt.Errorf("gemini generation stopped: %s", fr)
		}
	}
	usage := map[string]any{}
	if resp.UsageMetadata != nil {
		usage["promptTokenCount"] = resp.UsageMetadata.PromptTokenCount
		usage["candidatesTokenCount"] = resp.UsageMetadata.CandidatesTokenCount
		usage["thoughtsTokenCount"] = resp.UsageMetadata.ThoughtsTokenCount
		usage["totalTokenCount"] = resp.UsageMetadata.TotalTokenCount
		span.SetAttributes(
			attribute.Int64("gen_ai.usage.input_tokens", int64(resp.UsageMetadata.PromptTokenCount)),
			attribute.Int64("gen_ai.usage.output_tokens", int64(resp.UsageMetadata.CandidatesTokenCount)),
			attribute.Int64("gen_ai.usage.reasoning_tokens", int64(resp.UsageMetadata.ThoughtsTokenCount)),
			attribute.Int64("gen_ai.usage.total_tokens", int64(resp.UsageMetadata.TotalTokenCount)),
		)
	}

	modelID := req.Target.Model
	if resp.ModelVersion != "" {
		modelID = resp.ModelVersion
	}
	span.SetAttributes(
		attribute.String("gen_ai.response.model", modelID),
		attribute.Int("rachibot.image_count", len(images)),
	)

	var outMsgs []model.Message
	if text != "" {
		outMsgs = append(outMsgs, model.Message{
			Role:  model.RoleAssistant,
			Parts: []model.Part{model.TextPart{Text: text}},
		})
	}

	return provider.GenerateResult{
		Text:     text,
		Images:   images,
		Usage:    usage,
		ModelID:  modelID,
		Messages: outMsgs,
	}, nil
}

func extractCandidateOutput(resp *genai.GenerateContentResponse, isImageModel bool) (string, []model.ImageFile) {
	if resp == nil || len(resp.Candidates) == 0 || resp.Candidates[0] == nil || resp.Candidates[0].Content == nil {
		return "", nil
	}
	var textBuilder strings.Builder
	var inlineImages []model.ImageFile
	for _, part := range resp.Candidates[0].Content.Parts {
		if part == nil || part.Thought {
			continue
		}
		if part.Text != "" {
			textBuilder.WriteString(part.Text)
		}
		if part.InlineData != nil && len(part.InlineData.Data) > 0 {
			ct := model.NormalizeMIME(part.InlineData.MIMEType)
			if strings.HasPrefix(ct, "image/") {
				inlineImages = append(inlineImages, model.ImageFile{
					MediaType: ct,
					Data:      part.InlineData.Data,
				})
			}
		}
	}
	text := textBuilder.String()
	if !isImageModel && strings.TrimSpace(text) != "" {
		return text, nil
	}
	return text, inlineImages
}

func (p *Provider) buildContents(ctx context.Context, msgs []model.Message) ([]*genai.Content, error) {
	contents := make([]*genai.Content, 0, len(msgs))
	for _, m := range msgs {
		role := "user"
		if m.Role == model.RoleAssistant {
			role = "model"
		}
		parts := make([]*genai.Part, 0, len(m.Parts))
		for _, part := range m.Parts {
			switch pt := part.(type) {
			case model.TextPart:
				if pt.Text != "" {
					parts = append(parts, genai.NewPartFromText(pt.Text))
				}
			case model.FilePart:
				if pt.URL == "" {
					continue
				}
				data, mimeType, err := p.loadFile(ctx, pt.URL, pt.MediaType)
				if err != nil {
					return nil, err
				}
				parts = append(parts, genai.NewPartFromBytes(data, mimeType))
			case model.InlineFilePart:
				if len(pt.Data) == 0 {
					continue
				}
				mimeType := resolveMIMEType("", pt.MediaType, pt.Data)
				parts = append(parts, genai.NewPartFromBytes(pt.Data, mimeType))
			}
		}
		if len(parts) > 0 {
			contents = append(contents, &genai.Content{
				Role:  role,
				Parts: parts,
			})
		}
	}
	return contents, nil
}

func (p *Provider) loadFile(ctx context.Context, targetURL, fallbackMIME string) (data []byte, mimeType string, err error) {
	source := "http"
	if len(targetURL) >= 5 && strings.EqualFold(targetURL[:5], "data:") {
		source = "data_url"
	}
	ctx, span := geminiTracer.Start(ctx, "gemini.load_file",
		trace.WithAttributes(attribute.String("file.source", source)),
	)
	defer func() {
		if err == nil {
			span.SetAttributes(
				attribute.String("file.mime_type", mimeType),
				attribute.Int("file.bytes", len(data)),
			)
		}
		telemetry.EndSpan(span, err)
	}()

	if source == "data_url" {
		return decodeDataURL(targetURL, fallbackMIME)
	}
	return p.downloadURL(ctx, targetURL, fallbackMIME)
}

func decodeDataURL(rawURL, fallbackMIME string) ([]byte, string, error) {
	data, declaredMIME, err := model.DecodeDataURL(rawURL, maxDownloadBytes)
	if err != nil {
		return nil, "", err
	}
	return data, resolveMIMEType(declaredMIME, fallbackMIME, data), nil
}

func (p *Provider) downloadURL(ctx context.Context, targetURL, fallbackMIME string) ([]byte, string, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, targetURL, nil)
	if err != nil {
		return nil, "", model.WrapDomainError(model.ErrInvalidInput, i18n.Pick(ctx, "附件链接无效", "Attachment URL is invalid"), err)
	}
	client := p.downloadClient
	if client == nil {
		client = p.httpClient
	}
	resp, err := client.Do(req)
	if err != nil {
		return nil, "", provider.ClassifyDownloadError(
			err,
			i18n.Pick(ctx, "附件链接无效或被安全策略拦截", "Attachment URL is invalid or blocked"),
			i18n.Pick(ctx, "下载附件失败", "Failed to download attachment"),
		)
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	if resp.StatusCode >= 400 {
		cause := fmt.Errorf("download %s: status %d", targetURL, resp.StatusCode)
		if resp.StatusCode == http.StatusNotFound || resp.StatusCode == http.StatusBadRequest {
			return nil, "", model.WrapDomainError(model.ErrInvalidInput, i18n.Pick(ctx, "附件链接无效或已过期", "Attachment URL is invalid or expired"), cause)
		}
		return nil, "", model.WrapDomainError(model.ErrUnavailable, i18n.Pick(ctx, "下载附件失败", "Failed to download attachment"), cause)
	}
	data, err := io.ReadAll(io.LimitReader(resp.Body, maxDownloadBytes+1))
	if err != nil {
		return nil, "", err
	}
	if int64(len(data)) > maxDownloadBytes {
		return nil, "", model.ErrBadInput(i18n.Pick(ctx, "附件体积超过 25 MiB 限制", "Attachment exceeds 25 MiB limit"))
	}

	mimeType := resolveMIMEType(resp.Header.Get("Content-Type"), fallbackMIME, data)
	return data, mimeType, nil
}

func resolveMIMEType(headerCT, fallback string, data []byte) string {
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

func parseThinkingLevel(variant string) (genai.ThinkingLevel, bool) {
	switch strings.ToLower(strings.TrimSpace(variant)) {
	case "minimal":
		return genai.ThinkingLevelMinimal, true
	case "low":
		return genai.ThinkingLevelLow, true
	case "medium":
		return genai.ThinkingLevelMedium, true
	case "high":
		return genai.ThinkingLevelHigh, true
	case "xhigh":
		return genai.ThinkingLevelXhigh, true
	default:
		return "", false
	}
}

func buildGenerateConfig(req provider.GeminiRequest) *genai.GenerateContentConfig {
	cfg := &genai.GenerateContentConfig{}
	if provider.IsGeminiImageModel(req.Target.Model) {
		cfg.ResponseModalities = []string{string(genai.ModalityText), string(genai.ModalityImage)}
		cfg.ImageConfig = buildImageConfig(req.Image)
		// Image generation models reject CodeExecution/URLContext (400 INVALID_ARGUMENT)
		// and specialized tasks reject grounding; enable GoogleSearch only when opted in via #search.
		if req.Image != nil && req.Image.Search && supportsImageSearchGrounding(req.Target.Model) && (cfg.ImageConfig == nil || cfg.ImageConfig.Task == "") {
			cfg.Tools = []*genai.Tool{
				{GoogleSearch: &genai.GoogleSearch{}},
			}
		}
	} else {
		cfg.Tools = []*genai.Tool{
			{GoogleSearch: &genai.GoogleSearch{}},
			{URLContext: &genai.URLContext{}},
			{CodeExecution: &genai.ToolCodeExecution{}},
		}
	}

	if len(req.Instructions) > 0 {
		instParts := make([]*genai.Part, 0, len(req.Instructions))
		for _, inst := range req.Instructions {
			if inst != "" {
				instParts = append(instParts, genai.NewPartFromText(inst))
			}
		}
		if len(instParts) > 0 {
			cfg.SystemInstruction = &genai.Content{Parts: instParts}
		}
	}
	if level, ok := parseThinkingLevel(req.Target.Variant); ok {
		cfg.ThinkingConfig = &genai.ThinkingConfig{
			ThinkingLevel: level,
		}
	}
	return cfg
}

func supportsImageSearchGrounding(model string) bool {
	m := strings.ToLower(strings.TrimSpace(model))
	if strings.HasPrefix(m, "gemini-2.5") {
		return false
	}
	return strings.Contains(m, "nano-banana") || strings.Contains(m, "gemini-3")
}

func buildImageConfig(opts *provider.ImageOptions) *genai.ImageConfig {
	if opts == nil {
		return nil
	}
	var ic genai.ImageConfig
	hasAny := false
	if ar := strings.TrimSpace(opts.AspectRatio); ar != "" {
		ic.AspectRatio = ar
		hasAny = true
	}
	if sz := normalizeImageSize(opts.ImageSize); sz != "" {
		ic.ImageSize = sz
		hasAny = true
	}
	if bg := parseImageBackground(opts.Background); bg != "" {
		ic.Background = bg
		hasAny = true
	}
	if task := parseImageTask(opts.Task); task != "" {
		ic.Task = task
		hasAny = true
	}
	if !hasAny {
		return nil
	}
	return &ic
}

func normalizeImageSize(raw string) string {
	trimmed := strings.TrimSpace(raw)
	switch strings.ToUpper(trimmed) {
	case "1K", "2K", "4K", "8K":
		return strings.ToUpper(trimmed)
	default:
		return trimmed
	}
}

func parseImageBackground(raw string) genai.Background {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "transparent":
		return genai.BackgroundTransparent
	case "opaque":
		return genai.BackgroundOpaque
	case "auto":
		return genai.BackgroundAuto
	default:
		return ""
	}
}

func parseImageTask(raw string) genai.ImageTask {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "upscale":
		return genai.ImageTaskUpscale
	case "svg", "svg_layering":
		return genai.ImageTaskSvgLayering
	default:
		return ""
	}
}

func normalizeGeminiError(err error) error {
	if err == nil {
		return nil
	}
	var code int
	var msg, status string
	switch apiErr, ok := errors.AsType[genai.APIError](err); {
	case ok:
		code, msg, status = apiErr.Code, apiErr.Message, apiErr.Status
	default:
		if ptrErr, ok := errors.AsType[*genai.APIError](err); ok && ptrErr != nil {
			code, msg, status = ptrErr.Code, ptrErr.Message, ptrErr.Status
		}
	}
	if code != 0 || msg != "" || status != "" {
		clean := model.ExtractErrorMessage(msg)
		if clean == "" {
			clean = status
		}
		if clean == "" {
			clean = fmt.Sprintf("gemini error (%d)", code)
		}
		return model.WrapDomainError(model.DomainKindForStatus(code), clean, err)
	}
	if clean := model.ExtractErrorMessage(err.Error()); clean != err.Error() {
		return model.WrapDomainError(model.ErrUnavailable, clean, err)
	}
	return err
}
