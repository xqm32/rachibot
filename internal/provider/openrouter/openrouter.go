// Package openrouter implements OpenRouter chat, server-tool agent, and decision adapters.
package openrouter

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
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

const maxImageDownloadBytes = provider.DefaultMaxMediaBytes // 25 MiB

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
		return provider.GenerateResult{}, model.ErrServiceUnavailable("empty openrouter response")
	}

	result := resp.ChatResult
	if len(result.Choices) == 0 {
		return provider.GenerateResult{}, model.ErrServiceUnavailable("openrouter returned no choices")
	}

	choice := result.Choices[0]
	if choice.FinishReason != nil && *choice.FinishReason != "" {
		span.SetAttributes(attribute.StringSlice("gen_ai.response.finish_reasons", []string{string(*choice.FinishReason)}))
	}
	msg := choice.Message
	text := extractAssistantText(msg.Content)
	if text == "" {
		if refusal, ok := msg.Refusal.Get(); ok && refusal != nil {
			text = *refusal
		}
	}
	var images []model.ImageFile
	remainingBytes := maxImageDownloadBytes
	for _, img := range msg.Images {
		if remainingBytes <= 0 {
			return provider.GenerateResult{}, model.ErrBadInput(i18n.Pick(ctx, "生成图片总大小超过 25 MiB 限制", "Total generated image size exceeds 25 MiB limit"))
		}
		imgFile, err := p.resolveImageURLWithLimit(ctx, img.ImageURL.URL, remainingBytes)
		if err != nil {
			return provider.GenerateResult{}, err
		}
		remainingBytes -= int64(len(imgFile.Data))
		images = append(images, imgFile)
	}
	if text == "" && len(images) == 0 {
		return provider.GenerateResult{}, model.ErrServiceUnavailable("openrouter returned empty output")
	}

	var usage provider.Usage
	if result.Usage != nil {
		usage.InputTokens = result.Usage.PromptTokens
		usage.OutputTokens = result.Usage.CompletionTokens
		usage.TotalTokens = result.Usage.TotalTokens
		if details, ok := result.Usage.CompletionTokensDetails.Get(); ok && details != nil {
			if rt, ok := details.ReasoningTokens.Get(); ok && rt != nil {
				usage.ReasoningTokens = *rt
			}
		}
		if cost, ok := result.Usage.Cost.Get(); ok && cost != nil {
			c := *cost
			usage.Cost = &c
			span.SetAttributes(attribute.Float64("openrouter.cost", c))
		}
		span.SetAttributes(
			attribute.Int64("gen_ai.usage.input_tokens", usage.InputTokens),
			attribute.Int64("gen_ai.usage.output_tokens", usage.OutputTokens),
			attribute.Int64("gen_ai.usage.reasoning_tokens", usage.ReasoningTokens),
			attribute.Int64("gen_ai.usage.total_tokens", usage.TotalTokens),
		)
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
		return provider.GenerateResult{}, model.WrapDomainError(model.ErrInvalidInput, fmt.Sprintf("invalid questions yaml: %v", err), err)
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
		return provider.GenerateResult{}, model.ErrServiceUnavailable("empty decisions response")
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

	var costCopy *float64
	if resp.Usage.Cost != nil {
		c := *resp.Usage.Cost
		costCopy = &c
		span.SetAttributes(attribute.Float64("openrouter.cost", c))
	}
	usage := provider.Usage{
		InputTokens:  resp.Usage.InputTokens,
		OutputTokens: resp.Usage.OutputTokens,
		TotalTokens:  resp.Usage.InputTokens + resp.Usage.OutputTokens,
		Cost:         costCopy,
	}
	if !usage.IsZero() {
		span.SetAttributes(
			attribute.Int64("gen_ai.usage.input_tokens", usage.InputTokens),
			attribute.Int64("gen_ai.usage.output_tokens", usage.OutputTokens),
			attribute.Int64("gen_ai.usage.total_tokens", usage.TotalTokens),
		)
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
		return 0, 0, model.ErrServiceUnavailable("empty credits response")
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

func (p *Provider) resolveImageURL(ctx context.Context, raw string) (model.ImageFile, error) {
	return p.resolveImageURLWithLimit(ctx, raw, maxImageDownloadBytes)
}

func (p *Provider) resolveImageURLWithLimit(ctx context.Context, raw string, maxBytes int64) (img model.ImageFile, err error) {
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

	client := p.downloadClient
	if client == nil {
		client = p.httpClient
	}
	data, mediaType, err := provider.FetchMedia(ctx, client, raw, "image", maxBytes)
	if err != nil {
		return model.ImageFile{}, err
	}
	return model.ImageFile{MediaType: mediaType, Data: data}, nil
}

func normalizeError(err error) error {
	if err == nil {
		return nil
	}
	if errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
		return err
	}
	if de, ok := errors.AsType[*model.DomainError](err); ok && de != nil {
		return err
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
	if msg == "" {
		msg = "openrouter request failed"
	}
	return model.WrapDomainError(model.ErrUnavailable, msg, err)
}
