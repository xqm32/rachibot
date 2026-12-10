package pipeline

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"maps"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/bg"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
	"golang.org/x/sync/errgroup"
)

func (p *Pipeline) respond(genCtx, bgCtx context.Context, handoff *raceHandoff, plan ResolvedAIPlan) (model.Response, string, error) {
	if len(plan.Versus) > 0 && plan.PostProcess != nil {
		return nil, "", model.ErrBadInput(i18n.Pick(genCtx,
			"该命令不支持与 #vs 多模型对比模式同时使用",
			"This command cannot be combined with #vs versus comparison mode",
		))
	}

	var res provider.GenerateResult
	var err error
	if len(plan.Versus) > 0 {
		res, err = p.generateVersus(genCtx, plan)
	} else {
		res, err = p.generate(genCtx, plan)
	}
	if err != nil {
		return nil, "", err
	}
	if genCtx.Err() != nil {
		return nil, "", genCtx.Err()
	}
	if handoff != nil && handoff.isAborted() {
		return nil, "", context.Canceled
	}

	if plan.PostProcess != nil {
		formatted, ppApplyErr := plan.PostProcess.Apply(genCtx, res.Text, plan.Target.RawSpec())
		if ppApplyErr != nil {
			return nil, "", ppApplyErr
		}
		res.Text = formatted
		res.Messages = []model.Message{{
			Role:  model.RoleAssistant,
			Parts: []model.Part{model.TextPart{Text: formatted}},
		}}
	}
	if genCtx.Err() != nil {
		return nil, "", genCtx.Err()
	}
	if handoff != nil && handoff.isAborted() {
		return nil, "", context.Canceled
	}

	resp, memoBody, ppErr := p.postProcessCore(bgCtx, res, plan)
	if ppErr != nil {
		return nil, "", ppErr
	}
	return resp, memoBody, nil
}

func (p *Pipeline) generateVersus(ctx context.Context, plan ResolvedAIPlan) (provider.GenerateResult, error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.versus",
		trace.WithAttributes(attribute.Int("rachibot.versus_count", 1+len(plan.Versus))),
	)
	defer span.End()

	targets := make([]provider.Target, 0, 1+len(plan.Versus))
	targets = append(targets, plan.Target)
	targets = append(targets, plan.Versus...)

	entries := make([]versusEntry, len(targets))
	grp, grpCtx := errgroup.WithContext(ctx)
	grp.SetLimit(4)
	for i, target := range targets {
		grp.Go(func() error {
			started := time.Now()
			imgOpts := plan.ImageOpts
			if i > 0 {
				imgOpts, _ = extractImageOptions(target, plan.EffectiveTags)
			}
			jevRule := plan.JevRuleYAML
			if _, isJev := target.(provider.JevTarget); isJev && jevRule == "" && len(plan.Instructions) > 0 {
				jevRule = plan.Instructions[0]
			}
			out, genErr := p.generateTarget(
				grpCtx,
				plan.QQ,
				target,
				imgOpts,
				jevRule,
				plan.Instructions,
				plan.AllMessages,
				plan.EnrichedText,
				plan.RawMsg,
				plan.RawRef,
			)
			entries[i] = versusEntry{
				Label:   formatContenderLabel(i, target),
				Text:    out.Text,
				Images:  out.Images,
				Usage:   out.Usage,
				Latency: time.Since(started),
				Err:     genErr,
			}
			return nil
		})
	}
	_ = grp.Wait()

	var succeeded int
	var firstErr error
	var allImages []model.ImageFile
	modelIDs := make([]string, len(targets))
	for i, e := range entries {
		modelIDs[i] = targets[i].RawSpec()
		if e.Err == nil {
			succeeded++
			if len(e.Images) > 0 {
				allImages = append(allImages, e.Images...)
			}
		} else if firstErr == nil {
			firstErr = e.Err
		}
	}
	if succeeded == 0 {
		return provider.GenerateResult{}, firstErr
	}

	var judgeLabel, judgeVerdict string
	var judgeUsage provider.Usage
	if plan.Judge != nil && succeeded >= 2 {
		judgeLabel = plan.Judge.RawSpec()
		loc := i18n.FromContext(ctx)
		judgePrompt := buildJudgePrompt(loc, plan.JudgeQuestion, entries)
		judgeMsgs := []model.Message{{
			Role:  model.RoleUser,
			Parts: []model.Part{model.TextPart{Text: judgePrompt}},
		}}
		jRes, jErr := p.generateTarget(ctx, plan.QQ, plan.Judge, nil, "", nil, judgeMsgs, "", judgePrompt, "")
		if jErr == nil {
			judgeVerdict = jRes.Text
			judgeUsage = jRes.Usage
		} else {
			slog.WarnContext(ctx, "versus judge failed", "judge", judgeLabel, "err", jErr)
		}
	}

	combined := formatVersusResult(i18n.FromContext(ctx), entries, judgeLabel, judgeVerdict)
	return provider.GenerateResult{
		Text:     combined,
		Images:   allImages,
		Usage:    aggregateVersusUsage(entries, judgeUsage),
		ModelID:  "arena:" + strings.Join(modelIDs, "+"),
		Messages: []model.Message{{Role: model.RoleAssistant, Parts: []model.Part{model.TextPart{Text: combined}}}},
	}, nil
}

func (p *Pipeline) generate(ctx context.Context, plan ResolvedAIPlan) (provider.GenerateResult, error) {
	return p.generateTarget(
		ctx,
		plan.QQ,
		plan.Target,
		plan.ImageOpts,
		plan.JevRuleYAML,
		plan.Instructions,
		plan.AllMessages,
		plan.EnrichedText,
		plan.RawMsg,
		plan.RawRef,
	)
}

func (p *Pipeline) generateTarget(
	ctx context.Context,
	user string,
	target provider.Target,
	imageOpts *provider.ImageOptions,
	jevRuleYAML string,
	instructions []string,
	messages []model.Message,
	enrichedText, rawMsg, rawRef string,
) (provider.GenerateResult, error) {
	var limiter *bg.Limiter
	var invoke func(context.Context) (provider.GenerateResult, error)

	switch t := target.(type) {
	case nil:
		return provider.GenerateResult{}, model.ErrBadInput(i18n.Pick(ctx, "不支持的模型目标格式", "Unsupported model target format"))
	case provider.GeminiTarget:
		if p.gemini == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 Gemini 服务（缺少 API Key）", "Gemini service not configured (missing API key)"))
		}
		limiter = p.poolLimiters[poolGemini]
		invoke = func(callCtx context.Context) (provider.GenerateResult, error) {
			return p.gemini.Generate(callCtx, provider.GeminiRequest{
				Target:       t,
				User:         user,
				Instructions: instructions,
				Messages:     messages,
				Image:        imageOpts,
			})
		}
	case provider.OpenRouterTarget:
		if p.openRouter == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 OpenRouter 服务（缺少 API Key）", "OpenRouter service not configured (missing API key)"))
		}
		limiter = p.poolLimiters[poolOpenRouter]
		invoke = func(callCtx context.Context) (provider.GenerateResult, error) {
			return p.openRouter.Generate(callCtx, provider.OpenRouterRequest{
				Target:       t,
				User:         user,
				Instructions: instructions,
				Messages:     messages,
			})
		}
	case provider.OpenCodeTarget:
		if p.openCode == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 OpenCode 服务（缺少 OPENCODE_URL）", "OpenCode service not configured (missing OPENCODE_URL)"))
		}
		limiter = p.poolLimiters[poolOpenCode]
		openCodeMsg := joinNonEmpty(enrichedText, rawMsg)
		invoke = func(callCtx context.Context) (provider.GenerateResult, error) {
			return p.openCode.Generate(callCtx, provider.OpenCodeRequest{
				Target: t,
				User:   user,
				RawMsg: openCodeMsg,
				RawRef: rawRef,
			})
		}
	case provider.JevTarget:
		if p.decider == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置决策模型服务（缺少 OpenRouter Key）", "Decision model service not configured (missing OpenRouter key)"))
		}
		if strings.TrimSpace(jevRuleYAML) == "" {
			return provider.GenerateResult{}, model.ErrBadInput(i18n.Pick(ctx,
				"该决策模型需要通过 #标签 指定 YAML 规则\n示例：/x/jev/openai/gpt-5#judge 待评估内容",
				"This decision model requires a #tag pointing to a YAML rule\nExample: /x/jev/openai/gpt-5#judge content",
			))
		}
		limiter = p.poolLimiters[poolOpenRouter]
		state := buildJevState(enrichedText, rawRef, rawMsg)
		invoke = func(callCtx context.Context) (provider.GenerateResult, error) {
			return p.decider.Decide(callCtx, t, state, jevRuleYAML, user)
		}
	}

	if limiter == nil || invoke == nil {
		return provider.GenerateResult{}, model.ErrBadInput(i18n.Pick(ctx, "不支持的模型目标格式", "Unsupported model target format"))
	}

	backend := target.Backend()
	providerName := genAIProviderName(target)
	modelName := genAIRequestModel(target)
	if span := trace.SpanFromContext(ctx); span.IsRecording() {
		span.SetAttributes(attribute.Int("rachibot.queue.inflight", limiter.InFlight()))
	}
	release, acquireErr := limiter.Acquire(ctx)
	if acquireErr != nil {
		if errors.Is(acquireErr, bg.ErrQueueBusy) {
			telemetry.RecordQueueShed(ctx, backend)
			telemetry.RecordGenAICall(ctx, providerName, modelName, "queue_shed", 0, 0, 0, 0)
			return provider.GenerateResult{}, model.ErrTooManyRequests(i18n.Pick(ctx, "当前模型队列繁忙，请稍后再试", "Model queue is busy; please try again shortly"))
		}
		return provider.GenerateResult{}, acquireErr
	}
	defer release()

	startedAt := time.Now()
	res, err := invoke(ctx)
	elapsed := time.Since(startedAt)
	if err == nil {
		telemetry.RecordGenAICall(ctx, providerName, modelName, "", elapsed, res.Usage.InputTokens, res.Usage.OutputTokens, res.Usage.ReasoningTokens)
		return res, nil
	}
	telemetry.RecordGenAICall(ctx, providerName, modelName, telemetry.ErrorType(err), elapsed, 0, 0, 0)
	return provider.GenerateResult{}, err
}

func genAIProviderName(target provider.Target) string {
	switch target.(type) {
	case nil:
		return ""
	case provider.GeminiTarget:
		return "gcp.gemini"
	case provider.OpenRouterTarget, provider.JevTarget:
		return "openrouter"
	case provider.OpenCodeTarget:
		return "opencode"
	}
	return ""
}

func genAIRequestModel(target provider.Target) string {
	switch t := target.(type) {
	case nil:
		return ""
	case provider.GeminiTarget:
		return t.Model
	case provider.OpenRouterTarget:
		return t.Model
	case provider.OpenCodeTarget:
		return t.Provider + "/" + t.Model
	case provider.JevTarget:
		return t.Model
	}
	return ""
}

func (p *Pipeline) postProcessCore(
	ctx context.Context,
	res provider.GenerateResult,
	plan ResolvedAIPlan,
) (out model.Response, memoBody string, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.post_process")
	var imagesUploaded int
	defer func() {
		span.SetAttributes(attribute.Int("rachibot.images_uploaded", imagesUploaded))
		telemetry.EndSpan(span, err)
	}()

	var urls []string
	if len(res.Images) > 0 {
		if p.mainS3 == nil {
			return nil, "", store.ErrS3NotConfigured
		}
		urls = make([]string, 0, len(res.Images))
		for _, img := range res.Images {
			ext := imageExt(img.MediaType)
			id, idErr := model.UUIDv7()
			if idErr != nil {
				return nil, "", idErr
			}
			key := id + "." + ext
			if putErr := p.mainS3.Put(ctx, key, img.Data, img.MediaType); putErr != nil {
				return nil, "", putErr
			}
			presigned, presignErr := p.mainS3.PresignGet(ctx, key, time.Hour)
			if presignErr != nil {
				return nil, "", presignErr
			}
			urls = append(urls, presigned)
		}
		imagesUploaded = len(urls)
	}

	p.recordUsage(ctx, plan.QQ, plan.Group, res.ModelID, res.Usage)

	if !plan.SkipContext {
		assistantMsgs := nonEmptyMessages(res.Messages)
		if len(assistantMsgs) == 0 && strings.TrimSpace(res.Text) != "" {
			assistantMsgs = []model.Message{{
				Role:  model.RoleAssistant,
				Parts: []model.Part{model.TextPart{Text: res.Text}},
			}}
		}
		if len(assistantMsgs) > 0 {
			turnToSave := sanitizeHistoryMessages(append(append([]model.Message(nil), plan.TurnMessages...), assistantMsgs...))
			if ctxJSON, marshalErr := json.Marshal(turnToSave); marshalErr != nil {
				slog.WarnContext(ctx, "marshal context turn failed", "qq", plan.QQ, "group", plan.Group, "err", marshalErr)
			} else if p.kv != nil {
				ctxKey := store.ContextKey(plan.QQ, plan.Group)
				if saveErr := p.kv.AppendCappedList(ctx, ctxKey, 42, 2*time.Hour, string(ctxJSON)); saveErr != nil {
					slog.WarnContext(ctx, "save context pipeline failed", "qq", plan.QQ, "group", plan.Group, "err", saveErr)
				}
			}
		}
	}

	if len(urls) > 0 {
		memoBody = strings.Join(urls, "\n")
		trimmedText := strings.TrimSpace(res.Text)
		if trimmedText != "" {
			memoBody += "\n\n" + trimmedText
		}
		return model.ImagesResponse{URLs: urls, Text: trimmedText}, memoBody, nil
	}

	return textResp(res.Text), res.Text, nil
}

func (p *Pipeline) recordUsage(ctx context.Context, qq, group, modelID string, usage provider.Usage) {
	if p.kv == nil {
		return
	}
	usagePayload := map[string]any{"modelId": modelID}
	maps.Copy(usagePayload, usage.ToMap())
	usageKey := store.UsageKey(qq, group)
	usageJSON, err := json.Marshal(usagePayload)
	if err != nil {
		slog.WarnContext(ctx, "marshal usage payload failed", "qq", qq, "group", group, "err", err)
		return
	}
	if err := p.kv.RecordUsage(ctx, usageKey, string(usageJSON), usage.InputTokens, usage.OutputTokens, 30*24*time.Hour); err != nil {
		slog.WarnContext(ctx, "save usage failed", "qq", qq, "group", group, "err", err)
	}
}

func imageExt(mediaType string) string {
	switch strings.ToLower(strings.TrimSpace(mediaType)) {
	case "image/png":
		return "png"
	case "image/jpeg":
		return "jpg"
	case "image/webp":
		return "webp"
	case "image/gif":
		return "gif"
	case "image/svg+xml":
		return "svg"
	default:
		if parts := strings.Split(mediaType, "/"); len(parts) > 1 && parts[len(parts)-1] != "" {
			ext, _, _ := strings.Cut(parts[len(parts)-1], "+")
			if ext != "" {
				return ext
			}
		}
		return "png"
	}
}
