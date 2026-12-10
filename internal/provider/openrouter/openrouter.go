// Package openrouter implements OpenRouter chat, server-tool agent, and decision adapters.
package openrouter

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"path"
	"strings"

	openrouter "github.com/OpenRouterTeam/go-sdk"
	"github.com/OpenRouterTeam/go-sdk/models/components"
	"github.com/OpenRouterTeam/go-sdk/models/sdkerrors"
	"github.com/OpenRouterTeam/go-sdk/optionalnullable"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
	"go.yaml.in/yaml/v3"
)

var openrouterTracer = otel.Tracer("rachibot/provider/openrouter")

const maxImageDownloadBytes = 25 << 20 // 25 MiB

// Provider implements provider.Provider and provider.Decider using the official OpenRouter Go SDK.
type Provider struct {
	apiKey         string
	client         *openrouter.OpenRouter
	httpClient     *http.Client
	downloadClient *http.Client
}

// NewProvider constructs an OpenRouter provider.
func NewProvider(apiKey string, httpClient *http.Client) *Provider {
	if httpClient == nil {
		httpClient = provider.DefaultHTTPClient()
	}
	var client *openrouter.OpenRouter
	if apiKey != "" {
		client = openrouter.New(
			openrouter.WithSecurity(apiKey),
			openrouter.WithClient(httpClient),
		)
	}
	return &Provider{
		apiKey:     apiKey,
		client:     client,
		httpClient: httpClient,
	}
}

// WithDownloadHTTPClient configures a separate HTTP client (e.g., SSRF-safe public client)
// for fetching model-returned external image URLs while keeping httpClient for OpenRouter API calls.
func (p *Provider) WithDownloadHTTPClient(c *http.Client) *Provider {
	if c != nil {
		p.downloadClient = c
	}
	return p
}

func (p *Provider) ensureClient() (*openrouter.OpenRouter, error) {
	if p.client == nil {
		return nil, model.ErrServiceUnavailable("OPENROUTER_API_KEY is not set")
	}
	return p.client, nil
}

// Generate sends a chat completion (or agent server-tools completion) via OpenRouter.
func (p *Provider) Generate(ctx context.Context, req provider.OpenRouterRequest) (out provider.GenerateResult, err error) {
	ctx, span := openrouterTracer.Start(ctx, "gen_ai.chat openrouter",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("gen_ai.provider.name", "openrouter"),
			attribute.String("gen_ai.operation.name", "chat"),
			attribute.String("gen_ai.request.model", req.Target.Model),
			attribute.Bool("rachibot.agent_mode", req.Target.AgentMode),
			attribute.String("rachibot.provider_only", req.Target.Provider),
			attribute.String("rachibot.variant", req.Target.Variant),
			attribute.Int("rachibot.message_count", len(req.Messages)),
		),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	client, err := p.ensureClient()
	if err != nil {
		return provider.GenerateResult{}, err
	}

	chatMsgs := make([]components.ChatMessages, 0, len(req.Instructions)+len(req.Messages))
	for _, inst := range req.Instructions {
		if inst == "" {
			continue
		}
		chatMsgs = append(chatMsgs, components.CreateChatMessagesSystem(components.ChatSystemMessage{
			Role:    components.ChatSystemMessageRoleSystem,
			Content: components.CreateChatSystemMessageContentStr(inst),
		}))
	}
	for _, m := range req.Messages {
		chatMsgs = append(chatMsgs, toSDKMessage(m))
	}

	chatReq := components.ChatRequest{
		Model:    &req.Target.Model,
		Messages: chatMsgs,
	}
	if req.User != "" {
		u := req.User
		chatReq.User = &u
	}
	if req.Target.Provider != "" {
		only := []components.ProviderPreferencesOnly{
			components.CreateProviderPreferencesOnlyStr(req.Target.Provider),
		}
		chatReq.Provider = optionalnullable.From(&components.ProviderPreferences{
			Only: optionalnullable.From(&only),
		})
	}
	if req.Target.Variant != "" {
		effort := components.ChatRequestEffort(req.Target.Variant)
		chatReq.Reasoning = &components.ChatRequestReasoning{
			Effort: optionalnullable.From(&effort),
		}
	}
	if req.Target.AgentMode {
		chatReq.Tools = []components.ChatFunctionTool{
			components.CreateChatFunctionToolOpenRouterWebSearchServerTool(components.OpenRouterWebSearchServerTool{
				Type: components.OpenRouterWebSearchServerToolTypeOpenrouterWebSearch,
			}),
			components.CreateChatFunctionToolWebFetchServerTool(components.WebFetchServerTool{
				Type: components.WebFetchServerToolTypeOpenrouterWebFetch,
			}),
			components.CreateChatFunctionToolDatetimeServerTool(components.DatetimeServerTool{
				Type: components.DatetimeServerToolTypeOpenrouterDatetime,
			}),
		}
	}

	resp, err := client.Chat.Send(ctx, chatReq, nil)
	if err != nil {
		return provider.GenerateResult{}, normalizeError(err)
	}
	if resp == nil || resp.ChatResult == nil {
		return provider.GenerateResult{}, errors.New("empty openrouter response")
	}

	result := resp.ChatResult
	var text string
	var images []model.ImageFile
	if len(result.Choices) > 0 {
		if result.Choices[0].FinishReason != nil && *result.Choices[0].FinishReason != "" {
			span.SetAttributes(attribute.StringSlice("gen_ai.response.finish_reasons", []string{string(*result.Choices[0].FinishReason)}))
		}
		msg := result.Choices[0].Message
		text = extractAssistantText(msg.Content)
		if text == "" {
			if refusal, ok := msg.Refusal.Get(); ok && refusal != nil {
				text = *refusal
			}
		}
		for _, img := range msg.Images {
			imgFile, err := p.resolveImageURL(ctx, img.ImageURL.URL)
			if err != nil {
				return provider.GenerateResult{}, err
			}
			images = append(images, imgFile)
		}
	}

	usage := map[string]any{}
	if result.Usage != nil {
		usage["prompt_tokens"] = result.Usage.PromptTokens
		usage["completion_tokens"] = result.Usage.CompletionTokens
		usage["total_tokens"] = result.Usage.TotalTokens
		span.SetAttributes(
			attribute.Int64("gen_ai.usage.input_tokens", result.Usage.PromptTokens),
			attribute.Int64("gen_ai.usage.output_tokens", result.Usage.CompletionTokens),
			attribute.Int64("gen_ai.usage.total_tokens", result.Usage.TotalTokens),
		)
		if cost, ok := result.Usage.Cost.Get(); ok && cost != nil {
			usage["cost"] = *cost
			span.SetAttributes(attribute.Float64("openrouter.cost", *cost))
		}
	}
	if result.Model != "" {
		span.SetAttributes(attribute.String("gen_ai.response.model", result.Model))
	}
	span.SetAttributes(attribute.Int("rachibot.image_count", len(images)))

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
		ModelID:  result.Model,
		Messages: outMsgs,
	}, nil
}

// Decide evaluates structured YAML questions using OpenRouter Alpha Decisions.
func (p *Provider) Decide(ctx context.Context, target provider.JevTarget, state, questionsYAML, user string) (out provider.GenerateResult, err error) {
	ctx, span := openrouterTracer.Start(ctx, "gen_ai.decide openrouter",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("gen_ai.provider.name", "openrouter"),
			attribute.String("gen_ai.operation.name", "decide"),
			attribute.String("gen_ai.request.model", target.Model),
		),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	client, err := p.ensureClient()
	if err != nil {
		return provider.GenerateResult{}, err
	}

	var rawQuestions any
	if err := yaml.Unmarshal([]byte(questionsYAML), &rawQuestions); err != nil {
		return provider.GenerateResult{}, model.ErrBadInput(fmt.Sprintf("invalid questions yaml: %v", err))
	}
	qJSON, err := json.Marshal(rawQuestions)
	if err != nil {
		return provider.GenerateResult{}, err
	}
	var questions map[string]components.Questions
	if err := json.Unmarshal(qJSON, &questions); err != nil {
		return provider.GenerateResult{}, model.ErrBadInput(fmt.Sprintf("invalid questions schema: %v", err))
	}

	req := components.DecisionsRequest{
		Model:     target.Model,
		State:     components.CreateStateStr(state),
		Questions: questions,
	}
	if user != "" {
		u := user
		req.User = &u
	}

	resp, err := client.Alpha.Decisions.Create(ctx, req)
	if err != nil {
		return provider.GenerateResult{}, normalizeError(err)
	}
	if resp == nil {
		return provider.GenerateResult{}, errors.New("empty decisions response")
	}

	ansJSON, err := json.Marshal(resp.Answers)
	if err != nil {
		return provider.GenerateResult{}, err
	}
	var ansAny any
	if err := json.Unmarshal(ansJSON, &ansAny); err != nil {
		return provider.GenerateResult{}, err
	}
	var yamlBuf bytes.Buffer
	enc := yaml.NewEncoder(&yamlBuf)
	enc.SetIndent(2)
	if err := enc.Encode(ansAny); err != nil {
		return provider.GenerateResult{}, err
	}
	if err := enc.Close(); err != nil {
		return provider.GenerateResult{}, err
	}

	usageJSON, _ := json.Marshal(resp.Usage)
	usage := map[string]any{}
	if len(usageJSON) > 0 {
		_ = json.Unmarshal(usageJSON, &usage)
	}

	if resp.Model != "" {
		span.SetAttributes(attribute.String("gen_ai.response.model", resp.Model))
	}

	return provider.GenerateResult{
		Text:    yamlBuf.String(),
		Usage:   usage,
		ModelID: resp.Model,
	}, nil
}

// ListModels fetches OpenRouter's model catalog as normalized model.CatalogEntry entries.
func (p *Provider) ListModels(ctx context.Context) (entries []model.CatalogEntry, err error) {
	ctx, span := openrouterTracer.Start(ctx, "openrouter.list_models", trace.WithSpanKind(trace.SpanKindClient))
	defer func() {
		if err == nil {
			span.SetAttributes(attribute.Int("openrouter.model_count", len(entries)))
		}
		telemetry.EndSpan(span, err)
	}()

	client, err := p.ensureClient()
	if err != nil {
		return nil, err
	}
	res, err := client.Models.List(ctx, nil)
	if err != nil {
		return nil, normalizeError(err)
	}
	if res == nil {
		return nil, nil
	}
	out := make([]model.CatalogEntry, len(res.Result.Data))
	for i, m := range res.Result.Data {
		out[i] = model.CatalogEntry{
			ID:              m.ID,
			PromptPrice:     m.Pricing.Prompt,
			CompletionPrice: m.Pricing.Completion,
			Raw:             m,
		}
	}
	return out, nil
}

// GetCredits fetches remaining OpenRouter credits.
func (p *Provider) GetCredits(ctx context.Context) (totalCredits, totalUsage float64, err error) {
	ctx, span := openrouterTracer.Start(ctx, "openrouter.get_credits", trace.WithSpanKind(trace.SpanKindClient))
	defer func() { telemetry.EndSpan(span, err) }()

	client, err := p.ensureClient()
	if err != nil {
		return 0, 0, err
	}
	res, err := client.Credits.GetCredits(ctx)
	if err != nil {
		return 0, 0, normalizeError(err)
	}
	if res == nil {
		return 0, 0, errors.New("empty credits response")
	}
	return res.Data.TotalCredits, res.Data.TotalUsage, nil
}

func toSDKMessage(m model.Message) components.ChatMessages {
	if m.Role == model.RoleAssistant {
		var sb strings.Builder
		for _, part := range m.Parts {
			if tp, ok := part.(model.TextPart); ok {
				sb.WriteString(tp.Text)
			}
		}
		c := components.CreateChatAssistantMessageContentStr(sb.String())
		return components.CreateChatMessagesAssistant(components.ChatAssistantMessage{
			Role:    components.ChatAssistantMessageRoleAssistant,
			Content: optionalnullable.From(&c),
		})
	}

	items := make([]components.ChatContentItems, 0, len(m.Parts))
	for _, part := range m.Parts {
		switch pt := part.(type) {
		case model.TextPart:
			if pt.Text == "" {
				continue
			}
			items = append(items, components.CreateChatContentItemsText(components.ChatContentText{
				Type: components.ChatContentTextTypeText,
				Text: pt.Text,
			}))
		case model.FilePart:
			if pt.URL == "" {
				continue
			}
			if model.NormalizeMIME(pt.MediaType) == "application/pdf" {
				dataURL := pt.URL
				name := filenameFromURL(pt.URL, "document.pdf")
				items = append(items, components.CreateChatContentItemsFile(components.ChatContentFile{
					Type: components.ChatContentFileTypeFile,
					File: components.ChatContentFileFile{
						FileData: &dataURL,
						Filename: &name,
					},
				}))
			} else {
				items = append(items, components.CreateChatContentItemsImageURL(components.ChatContentImage{
					Type: components.ChatContentImageTypeImageURL,
					ImageURL: components.ChatContentImageImageURL{
						URL: pt.URL,
					},
				}))
			}
		case model.InlineFilePart:
			if len(pt.Data) == 0 {
				continue
			}
			mediaType := model.NormalizeMIME(pt.MediaType)
			if mediaType == "" {
				mediaType = http.DetectContentType(pt.Data)
			}
			dataURL := "data:" + mediaType + ";base64," + base64.StdEncoding.EncodeToString(pt.Data)
			if mediaType == "application/pdf" {
				name := "document.pdf"
				items = append(items, components.CreateChatContentItemsFile(components.ChatContentFile{
					Type: components.ChatContentFileTypeFile,
					File: components.ChatContentFileFile{
						FileData: &dataURL,
						Filename: &name,
					},
				}))
			} else {
				items = append(items, components.CreateChatContentItemsImageURL(components.ChatContentImage{
					Type: components.ChatContentImageTypeImageURL,
					ImageURL: components.ChatContentImageImageURL{
						URL: dataURL,
					},
				}))
			}
		}
	}
	return components.CreateChatMessagesUser(components.ChatUserMessage{
		Role:    components.ChatUserMessageRoleUser,
		Content: components.CreateChatUserMessageContentArrayOfChatContentItems(items),
	})
}

func filenameFromURL(rawURL, fallback string) string {
	u, err := url.Parse(rawURL)
	if err != nil {
		return fallback
	}
	base := path.Base(u.Path)
	if base == "" || base == "." || base == "/" {
		return fallback
	}
	return base
}

func extractAssistantText(opt optionalnullable.OptionalNullable[components.ChatAssistantMessageContent]) string {
	c, ok := opt.Get()
	if !ok || c == nil {
		return ""
	}
	if c.Str != nil {
		return *c.Str
	}
	var sb strings.Builder
	for _, item := range c.ArrayOfChatContentItems {
		if item.ChatContentText != nil {
			sb.WriteString(item.ChatContentText.Text)
		}
	}
	return sb.String()
}

func (p *Provider) resolveImageURL(ctx context.Context, raw string) (img model.ImageFile, err error) {
	source := "http"
	if len(raw) >= 5 && strings.EqualFold(raw[:5], "data:") {
		source = "data_url"
	}
	ctx, span := openrouterTracer.Start(ctx, "openrouter.resolve_image",
		trace.WithAttributes(attribute.String("file.source", source)),
	)
	defer func() {
		if err == nil {
			span.SetAttributes(
				attribute.String("file.mime_type", img.MediaType),
				attribute.Int("file.bytes", len(img.Data)),
			)
		}
		telemetry.EndSpan(span, err)
	}()

	if source == "data_url" {
		data, declaredMIME, err := model.DecodeDataURL(raw, maxImageDownloadBytes)
		if err != nil {
			return model.ImageFile{}, err
		}
		mediaType := model.NormalizeMIME(declaredMIME)
		if mediaType == "" {
			mediaType = "image/png"
		}
		return model.ImageFile{MediaType: mediaType, Data: data}, nil
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, raw, nil)
	if err != nil {
		return model.ImageFile{}, model.WrapDomainError(model.ErrInvalidInput, i18n.Pick(ctx, "生成图片链接无效", "Generated image URL is invalid"), err)
	}
	client := p.downloadClient
	if client == nil {
		client = p.httpClient
	}
	resp, err := client.Do(req)
	if err != nil {
		return model.ImageFile{}, provider.ClassifyDownloadError(
			err,
			i18n.Pick(ctx, "生成图片链接无效或被安全策略拦截", "Generated image URL is invalid or blocked"),
			i18n.Pick(ctx, "拉取生成图片失败", "Failed to fetch generated image"),
		)
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	if resp.StatusCode >= 400 {
		cause := fmt.Errorf("fetch image %s: status %d", raw, resp.StatusCode)
		if resp.StatusCode == http.StatusNotFound || resp.StatusCode == http.StatusBadRequest {
			return model.ImageFile{}, model.WrapDomainError(model.ErrInvalidInput, i18n.Pick(ctx, "生成图片链接无效或已过期", "Generated image URL is invalid or expired"), cause)
		}
		return model.ImageFile{}, model.WrapDomainError(model.ErrUnavailable, i18n.Pick(ctx, "拉取生成图片失败", "Failed to fetch generated image"), cause)
	}
	data, err := io.ReadAll(io.LimitReader(resp.Body, maxImageDownloadBytes+1))
	if err != nil {
		return model.ImageFile{}, err
	}
	if int64(len(data)) > maxImageDownloadBytes {
		return model.ImageFile{}, model.ErrBadInput(i18n.Pick(ctx, "生成图片体积超过 25 MiB 限制", "Generated image exceeds 25 MiB limit"))
	}
	mediaType := "image/png"
	if ct := model.NormalizeMIME(resp.Header.Get("Content-Type")); ct != "" {
		mediaType = ct
	}
	return model.ImageFile{MediaType: mediaType, Data: data}, nil
}

func normalizeError(err error) error {
	if err == nil {
		return nil
	}
	if apiErr, ok := errors.AsType[*sdkerrors.APIError](err); ok {
		msg := model.ExtractErrorMessage(apiErr.Body)
		if msg == "" || msg == "upstream request failed" {
			if m := model.ExtractErrorMessage(apiErr.Message); m != "" {
				msg = m
			}
		}
		if msg == "" {
			msg = fmt.Sprintf("openrouter error (%d)", apiErr.StatusCode)
		}
		return model.WrapDomainError(model.DomainKindForStatus(apiErr.StatusCode), msg, err)
	}
	msg := model.ExtractErrorMessage(err.Error())
	if msg != err.Error() {
		return model.WrapDomainError(model.ErrUnavailable, msg, err)
	}
	return err
}
