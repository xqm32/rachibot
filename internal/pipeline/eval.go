package pipeline

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"maps"
	"strconv"
	"strings"
	"sync"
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

const (
	memoCreateTimeout     = 15 * time.Second
	memoDetachWaitTimeout = 5 * time.Second
)

type raceOutcome struct {
	resp     model.Response
	memoBody string
	err      error
}

const (
	handoffPending uint8 = iota
	handoffDelivered
	handoffDetached
)

type raceHandoff struct {
	mu      sync.Mutex
	state   uint8
	out     raceOutcome
	done    chan struct{}
	aborted bool
	cancel  context.CancelFunc
	memoCh  chan string
}

func newRaceHandoff() *raceHandoff {
	return &raceHandoff{
		done:   make(chan struct{}),
		memoCh: make(chan string, 1),
	}
}

func (h *raceHandoff) attachCancel(cancel context.CancelFunc) {
	h.mu.Lock()
	alreadyAborted := h.aborted
	h.cancel = cancel
	h.mu.Unlock()
	if alreadyAborted && cancel != nil {
		cancel()
	}
}

func (h *raceHandoff) abortGeneration() {
	h.mu.Lock()
	h.aborted = true
	cancel := h.cancel
	h.mu.Unlock()
	if cancel != nil {
		cancel()
	}
}

func (h *raceHandoff) deliver(out raceOutcome) bool {
	h.mu.Lock()
	if h.state != handoffPending {
		h.mu.Unlock()
		return false
	}
	h.state = handoffDelivered
	h.out = out
	close(h.done)
	h.mu.Unlock()
	return true
}

func (h *raceHandoff) detach(abort bool) (raceOutcome, bool) {
	h.mu.Lock()
	if h.state == handoffPending {
		h.state = handoffDetached
		if abort {
			h.aborted = true
		}
		cancel := h.cancel
		h.mu.Unlock()
		if abort && cancel != nil {
			cancel()
		}
		return raceOutcome{}, false
	}
	delivered := h.state == handoffDelivered
	out := h.out
	h.mu.Unlock()
	return out, delivered
}

func (h *raceHandoff) isAborted() bool {
	h.mu.Lock()
	aborted := h.aborted
	h.mu.Unlock()
	return aborted
}

func (h *raceHandoff) value() (raceOutcome, bool) {
	h.mu.Lock()
	delivered := h.state == handoffDelivered
	out := h.out
	h.mu.Unlock()
	return out, delivered
}

func (p *Pipeline) evalAIPlan(ctx context.Context, plan ResolvedAIPlan) (model.Response, string, error) {
	if !plan.SkipContext && plan.HasExplicitLen && p.kv != nil {
		if _, saveErr := p.kv.HSet(ctx, store.PrefKey(plan.QQ, plan.Group), "length", strconv.Itoa(plan.ExplicitLen)); saveErr != nil {
			slog.WarnContext(ctx, "save context length failed", "qq", plan.QQ, "group", plan.Group, "err", saveErr)
		}
	}

	loc := i18n.FromContext(ctx)
	hasMemos := p.memos != nil && p.memos.Configured()
	handoff := newRaceHandoff()

	raceDeadline := time.Now().Add(p.raceTimeout)
	admitCtx, cancelAdmit := context.WithDeadline(ctx, raceDeadline)

	attrs := []attribute.KeyValue{
		attribute.String("gen_ai.provider.name", genAIProviderName(plan.Target)),
		attribute.String("gen_ai.request.model", genAIRequestModel(plan.Target)),
	}
	err := p.pool.SpawnWithPanic(
		admitCtx,
		p.tracer,
		"pipeline.respond",
		attrs,
		func(bgCtx context.Context) {
			bgCtx = i18n.WithLocale(bgCtx, loc)
			genCtx, cancelGen := context.WithCancel(bgCtx)
			defer cancelGen()
			handoff.attachCancel(cancelGen)

			resp, memoBody, execErr := p.respond(genCtx, bgCtx, handoff, plan)
			if execErr != nil && !errors.Is(execErr, context.Canceled) {
				telemetry.RecordSpanError(trace.SpanFromContext(bgCtx), execErr)
			}
			if execErr != nil {
				if !handoff.deliver(raceOutcome{err: execErr}) {
					if errors.Is(execErr, context.Canceled) {
						slog.DebugContext(bgCtx, "detached respond canceled", "err", execErr)
						return
					}
					if hasMemos {
						p.patchDetachedMemo(bgCtx, handoff.memoCh, "❌ "+model.UserErrorMessage(execErr))
					}
					slog.ErrorContext(bgCtx, "detached respond failed", "err", execErr)
				}
				return
			}

			if handoff.deliver(raceOutcome{resp: resp, memoBody: memoBody}) {
				if hasMemos && !plan.WantMemo && memoBody != "" {
					if memoName := p.createMemoBestEffort(bgCtx, memoBody); memoName != "" {
						span := trace.SpanFromContext(bgCtx)
						span.SetAttributes(attribute.String("rachibot.memo", memoName))
						span.AddEvent("memo.archived", trace.WithAttributes(attribute.String("rachibot.memo", memoName)))
					}
				}
				return
			}

			if hasMemos {
				p.patchDetachedMemo(bgCtx, handoff.memoCh, memoBody)
			}
		},
		func(bgCtx context.Context, r any) {
			panicErr := fmt.Errorf("pipeline panic: %v", r)
			telemetry.RecordSpanError(trace.SpanFromContext(bgCtx), panicErr)
			if !handoff.deliver(raceOutcome{err: panicErr}) {
				if hasMemos {
					p.patchDetachedMemo(bgCtx, handoff.memoCh, "❌ "+model.UserErrorMessage(panicErr))
				}
				slog.ErrorContext(bgCtx, "detached respond panic", "panic", r)
			}
		},
	)
	cancelAdmit()
	if err != nil {
		if errors.Is(err, context.DeadlineExceeded) && ctx.Err() == nil {
			return nil, "error", model.ErrServiceUnavailable(i18n.ByLocaleKey(loc, i18n.KeyTimeoutUnavailable))
		}
		return nil, "error", err
	}

	remaining := max(time.Until(raceDeadline), 0)
	timer := time.NewTimer(remaining)
	defer timer.Stop()

	handleSpan := trace.SpanFromContext(ctx)
	select {
	case <-handoff.done:
		out, _ := handoff.value()
		return p.finalizeRaceOutcome(ctx, handleSpan, plan, hasMemos, out)
	case <-timer.C:
		if out, delivered := handoff.detach(false); delivered {
			return p.finalizeRaceOutcome(ctx, handleSpan, plan, hasMemos, out)
		}
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", true))
		handleSpan.AddEvent("race.timeout_detached")
		if hasMemos {
			createCtx, cancel := context.WithTimeout(ctx, memoDetachWaitTimeout)
			memoName, createErr := p.memos.Create(createCtx, i18n.ByLocale(loc, "少女祈祷中...", "Thinking... (pending)"))
			cancel()
			if createErr == nil && memoName != "" {
				handoff.memoCh <- memoName
				close(handoff.memoCh)
				handleSpan.SetAttributes(attribute.String("rachibot.memo", memoName))
				return textResp(p.memos.MemoURL(memoName)), "ai_detached", nil
			}
			slog.WarnContext(ctx, "create detached placeholder memo failed", "err", createErr)
		}
		close(handoff.memoCh)
		handoff.abortGeneration()
		return nil, "error", model.ErrServiceUnavailable(i18n.ByLocaleKey(loc, i18n.KeyTimeoutUnavailable))
	case <-ctx.Done():
		if out, delivered := handoff.detach(true); delivered {
			return p.finalizeRaceOutcome(ctx, handleSpan, plan, hasMemos, out)
		}
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", true))
		close(handoff.memoCh)
		return nil, "error", ctx.Err()
	}
}

func (p *Pipeline) finalizeRaceOutcome(
	ctx context.Context,
	handleSpan trace.Span,
	plan ResolvedAIPlan,
	hasMemos bool,
	out raceOutcome,
) (model.Response, string, error) {
	handleSpan.SetAttributes(attribute.Bool("rachibot.detached", false))
	if out.err != nil {
		return out.resp, "ai", out.err
	}
	resp := out.resp
	if plan.WantMemo && hasMemos && out.memoBody != "" {
		if memoName := p.createMemoBestEffort(ctx, out.memoBody); memoName != "" {
			handleSpan.SetAttributes(attribute.String("rachibot.memo", memoName))
			handleSpan.AddEvent("memo.created", trace.WithAttributes(attribute.String("rachibot.memo", memoName)))
			memoPrefix := "📝 " + p.memos.MemoURL(memoName)
			switch r := resp.(type) {
			case nil:
			case model.TextResponse:
				r.Text = memoPrefix + "\n\n" + r.Text
				resp = r
			case model.ImagesResponse:
				if strings.TrimSpace(r.Text) != "" {
					r.Text = memoPrefix + "\n\n" + r.Text
				} else {
					r.Text = memoPrefix
				}
				resp = r
			case model.JSONResponse:
			}
		}
	}
	return resp, "ai", nil
}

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

func (p *Pipeline) createMemoBestEffort(ctx context.Context, content string) string {
	if p.memos == nil || !p.memos.Configured() || strings.TrimSpace(content) == "" {
		return ""
	}
	createCtx, cancel := context.WithTimeout(ctx, memoCreateTimeout)
	defer cancel()
	var memoName string
	if err := retryWithBackoff(createCtx, 200*time.Millisecond, func() error {
		var err error
		memoName, err = p.memos.Create(createCtx, content)
		return err
	}); err != nil {
		slog.WarnContext(ctx, "create archive memo failed", "err", err)
		return ""
	}
	return memoName
}

func (p *Pipeline) patchDetachedMemo(ctx context.Context, ch <-chan string, content string) {
	if p.memos == nil || !p.memos.Configured() {
		return
	}
	var memoName string
	select {
	case name, ok := <-ch:
		if !ok || name == "" {
			return
		}
		memoName = name
	case <-ctx.Done():
		return
	}
	patchCtx, cancel := context.WithTimeout(ctx, memoCreateTimeout)
	defer cancel()
	if p.patchMemoBestEffort(patchCtx, memoName, content) {
		span := trace.SpanFromContext(ctx)
		span.SetAttributes(attribute.String("rachibot.memo", memoName))
		span.AddEvent("memo.patched", trace.WithAttributes(attribute.String("rachibot.memo", memoName)))
	}
}

func (p *Pipeline) patchMemoBestEffort(ctx context.Context, memoName, content string) bool {
	if p.memos == nil || !p.memos.Configured() || memoName == "" {
		return false
	}
	if err := retryWithBackoff(ctx, 200*time.Millisecond, func() error {
		return p.memos.PatchContent(ctx, memoName, content)
	}); err != nil {
		slog.ErrorContext(ctx, "patch memo failed", "memo", memoName, "err", err)
		return false
	}
	return true
}

func retryWithBackoff(ctx context.Context, baseDelay time.Duration, fn func() error) error {
	const attempts = 3
	var err error
	for i := range attempts {
		if err = fn(); err == nil {
			return nil
		}
		if i == attempts-1 || !isRetryableError(err) || ctx.Err() != nil {
			return err
		}
		wait := bg.FullJitter(baseDelay, 2*time.Second, i)
		if wait <= 0 {
			wait = baseDelay
		}
		t := time.NewTimer(wait)
		select {
		case <-ctx.Done():
			t.Stop()
			return err
		case <-t.C:
		}
	}
	return err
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

func isRetryableError(err error) bool {
	return model.ClassifyError(err).Retryable
}
