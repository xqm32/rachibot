package pipeline

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"maps"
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

type abortFlag struct {
	mu      sync.Mutex
	aborted bool
	cancel  context.CancelFunc
}

func (a *abortFlag) attach(cancel context.CancelFunc) {
	a.mu.Lock()
	alreadyAborted := a.aborted
	a.cancel = cancel
	a.mu.Unlock()
	if alreadyAborted && cancel != nil {
		cancel()
	}
}

func (a *abortFlag) abort() {
	a.mu.Lock()
	a.aborted = true
	cancel := a.cancel
	a.mu.Unlock()
	if cancel != nil {
		cancel()
	}
}

func (p *Pipeline) evalAIPlan(ctx context.Context, plan ResolvedAIPlan) (model.Response, string, error) {
	loc := i18n.FromContext(ctx)
	hasMemos := p.memos != nil && p.memos.Configured()
	sender, receiver := bg.NewOneShot[raceOutcome]()
	detachedMemoCh := make(chan string, 1)
	var abort abortFlag

	raceDeadline := time.Now().Add(p.raceTimeout)
	admitCtx, cancelAdmit := context.WithDeadline(ctx, raceDeadline)

	attrs := []attribute.KeyValue{
		attribute.String("rachibot.provider", plan.Call.Backend()),
		attribute.String("rachibot.model", plan.Call.ModelID()),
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
			abort.attach(cancelGen)

			resp, memoBody, execErr := p.respond(genCtx, bgCtx, plan)
			telemetry.RecordSpanError(trace.SpanFromContext(bgCtx), execErr)
			if execErr != nil {
				if !sender.Deliver(raceOutcome{err: execErr}) {
					if hasMemos {
						p.patchDetachedMemo(bgCtx, detachedMemoCh, "❌ "+model.UserErrorMessage(execErr))
					}
					slog.ErrorContext(bgCtx, "detached respond failed", "err", execErr)
				}
				return
			}

			if sender.Deliver(raceOutcome{resp: resp, memoBody: memoBody}) {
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
				p.patchDetachedMemo(bgCtx, detachedMemoCh, memoBody)
			}
		},
		func(bgCtx context.Context, r any) {
			panicErr := fmt.Errorf("pipeline panic: %v", r)
			telemetry.RecordSpanError(trace.SpanFromContext(bgCtx), panicErr)
			if !sender.Deliver(raceOutcome{err: panicErr}) {
				if hasMemos {
					p.patchDetachedMemo(bgCtx, detachedMemoCh, "❌ "+model.UserErrorMessage(panicErr))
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
	case <-receiver.Done():
		out, _ := receiver.Value()
		return p.finalizeRaceOutcome(ctx, handleSpan, plan, hasMemos, out)
	case <-timer.C:
		if out, delivered := receiver.Detach(); delivered {
			return p.finalizeRaceOutcome(ctx, handleSpan, plan, hasMemos, out)
		}
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", true))
		handleSpan.AddEvent("race.timeout_detached")
		if hasMemos {
			createCtx, cancel := context.WithTimeout(ctx, memoDetachWaitTimeout)
			memoName, createErr := p.memos.Create(createCtx, i18n.ByLocale(loc, "少女祈祷中...", "Thinking... (pending)"))
			cancel()
			if createErr == nil && memoName != "" {
				detachedMemoCh <- memoName
				close(detachedMemoCh)
				handleSpan.SetAttributes(attribute.String("rachibot.memo", memoName))
				return textResp(p.memos.MemoURL(memoName)), "ai_detached", nil
			}
			slog.WarnContext(ctx, "create detached placeholder memo failed", "err", createErr)
		}
		close(detachedMemoCh)
		abort.abort()
		return nil, "error", model.ErrServiceUnavailable(i18n.ByLocaleKey(loc, i18n.KeyTimeoutUnavailable))
	case <-ctx.Done():
		if out, delivered := receiver.Detach(); delivered {
			return p.finalizeRaceOutcome(ctx, handleSpan, plan, hasMemos, out)
		}
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", true))
		close(detachedMemoCh)
		abort.abort()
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
			if tr, ok := resp.(model.TextResponse); ok {
				resp = textResp("📝 " + p.memos.MemoURL(memoName) + "\n\n" + tr.Text)
			}
		}
	}
	return resp, "ai", nil
}

func (p *Pipeline) respond(genCtx, bgCtx context.Context, plan ResolvedAIPlan) (model.Response, string, error) {
	var res provider.GenerateResult
	var err error
	switch mode := plan.Mode.(type) {
	case nil, singleMode:
		res, err = p.generate(genCtx, plan)
	case versusMode:
		res, err = p.generateVersus(genCtx, plan, mode)
	}
	if err == nil && plan.PostProcess != nil {
		var formatted string
		formatted, err = plan.PostProcess.Apply(genCtx, res.Text, plan.Call.RawSpec())
		if err == nil {
			res.Text = formatted
			res.Messages = []model.Message{{
				Role:  model.RoleAssistant,
				Parts: []model.Part{model.TextPart{Text: formatted}},
			}}
		}
	}
	if err != nil {
		return nil, "", err
	}

	resp, memoBody, ppErr := p.postProcessCore(bgCtx, res, plan)
	if ppErr != nil {
		return nil, "", ppErr
	}
	return resp, memoBody, nil
}

func (p *Pipeline) generateVersus(ctx context.Context, plan ResolvedAIPlan, mode versusMode) (provider.GenerateResult, error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.versus",
		trace.WithAttributes(attribute.Int("rachibot.versus_count", 1+len(mode.Opponents))),
	)
	defer span.End()

	calls := make([]ProviderCall, 0, 1+len(mode.Opponents))
	calls = append(calls, plan.Call)
	calls = append(calls, mode.Opponents...)

	entries := make([]versusEntry, len(calls))
	grp, grpCtx := errgroup.WithContext(ctx)
	grp.SetLimit(4)
	for i, call := range calls {
		grp.Go(func() error {
			started := time.Now()
			var subPlan ResolvedAIPlan
			if i == 0 {
				subPlan = plan
				subPlan.Mode = singleMode{}
				subPlan.PostProcess = nil
			} else {
				subPlan = plan.withSingleCall(call)
			}
			out, genErr := p.generate(grpCtx, subPlan)
			entries[i] = versusEntry{
				Label:   formatContenderLabel(i, call.Target()),
				Text:    out.Text,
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
	modelIDs := make([]string, len(calls))
	for i, e := range entries {
		modelIDs[i] = calls[i].RawSpec()
		if e.Err == nil {
			succeeded++
		} else if firstErr == nil {
			firstErr = e.Err
		}
	}
	if succeeded == 0 {
		return provider.GenerateResult{}, firstErr
	}

	var judgeLabel, judgeVerdict string
	var judgeUsage map[string]any
	if mode.Judge != nil && succeeded >= 2 {
		judgeLabel = mode.Judge.RawSpec()
		loc := i18n.FromContext(ctx)
		judgePrompt := buildJudgePrompt(loc, plan.JudgeQuestion, entries)
		judgeCall, jErr := buildProviderCall(loc, mode.Judge, nil, []model.Message{{
			Role:  model.RoleUser,
			Parts: []model.Part{model.TextPart{Text: judgePrompt}},
		}}, nil, "", judgePrompt, "")
		if jErr == nil {
			var jRes provider.GenerateResult
			jRes, jErr = p.generate(ctx, plan.withSingleCall(judgeCall))
			if jErr == nil {
				judgeVerdict = jRes.Text
				judgeUsage = jRes.Usage
			}
		}
		if jErr != nil {
			slog.WarnContext(ctx, "versus judge failed", "judge", judgeLabel, "err", jErr)
		}
	}

	combined := formatVersusResult(i18n.FromContext(ctx), entries, judgeLabel, judgeVerdict)
	return provider.GenerateResult{
		Text:     combined,
		Usage:    aggregateVersusUsage(entries, judgeUsage),
		ModelID:  "arena:" + strings.Join(modelIDs, "+"),
		Messages: []model.Message{{Role: model.RoleAssistant, Parts: []model.Part{model.TextPart{Text: combined}}}},
	}, nil
}

func (p *Pipeline) limiterForCall(call ProviderCall) *bg.AdaptiveLimiter {
	switch call.(type) {
	case nil:
		return nil
	case GeminiCall:
		return p.poolLimiters[poolGemini]
	case OpenRouterCall, JevCall:
		return p.poolLimiters[poolOpenRouter]
	case OpenCodeCall:
		return p.poolLimiters[poolOpenCode]
	}
	return nil
}

func (p *Pipeline) generate(ctx context.Context, plan ResolvedAIPlan) (provider.GenerateResult, error) {
	if err := p.validateProviderConfigured(ctx, plan.Call); err != nil {
		return provider.GenerateResult{}, err
	}

	backend := plan.Call.Backend()
	modelName := plan.Call.ModelID()
	limiter := p.limiterForCall(plan.Call)
	if span := trace.SpanFromContext(ctx); span.IsRecording() && limiter != nil {
		inFlight, limit := limiter.Stats()
		span.SetAttributes(
			attribute.Int("rachibot.aimd.inflight", inFlight),
			attribute.Int("rachibot.aimd.limit", limit),
		)
	}
	lease, acquireErr := limiter.Acquire(ctx)
	if acquireErr != nil {
		if errors.Is(acquireErr, bg.ErrAdaptiveShed) {
			telemetry.RecordAdaptiveShed(ctx, backend)
			telemetry.RecordGenAICall(ctx, backend, modelName, "adaptive_shed", 0, 0, 0, 0)
			return provider.GenerateResult{}, model.ErrTooManyRequests(i18n.Pick(ctx, "当前模型队列繁忙，请稍后再试", "Model queue is busy; please try again shortly"))
		}
		return provider.GenerateResult{}, acquireErr
	}
	defer lease.Ignore()

	startedAt := time.Now()
	res, err := p.dispatchCall(ctx, plan.QQ, plan.Call)
	elapsed := time.Since(startedAt)
	if err == nil {
		lease.Success()
		inTok, outTok, reasonTok := extractGenAITokens(res.Usage)
		telemetry.RecordGenAICall(ctx, backend, modelName, "", elapsed, inTok, outTok, reasonTok)
		return res, nil
	}
	spec := model.ClassifyError(err)
	if ctx.Err() == nil && (spec.Kind == model.ErrorKindRateLimited || (spec.Kind == model.ErrorKindUnavailable && !spec.IsClient)) {
		lease.Drop()
	} else {
		lease.Ignore()
	}
	telemetry.RecordGenAICall(ctx, backend, modelName, telemetry.ErrorType(err), elapsed, 0, 0, 0)
	return provider.GenerateResult{}, err
}

func (p *Pipeline) validateProviderConfigured(ctx context.Context, call ProviderCall) error {
	switch call.(type) {
	case nil:
		return model.ErrBadInput(i18n.Pick(ctx, "不支持的模型目标格式", "Unsupported model target format"))
	case GeminiCall:
		if p.gemini == nil {
			return model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 Gemini 服务（缺少 API Key）", "Gemini service not configured (missing API key)"))
		}
		return nil
	case OpenCodeCall:
		if p.openCode == nil {
			return model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 OpenCode 服务（缺少 OPENCODE_URL）", "OpenCode service not configured (missing OPENCODE_URL)"))
		}
		return nil
	case JevCall:
		if p.decider == nil {
			return model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置决策模型服务（缺少 OpenRouter Key）", "Decision model service not configured (missing OpenRouter key)"))
		}
		return nil
	case OpenRouterCall:
		if p.openRouter == nil {
			return model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 OpenRouter 服务（缺少 API Key）", "OpenRouter service not configured (missing API key)"))
		}
		return nil
	}
	return model.ErrBadInput(i18n.Pick(ctx, "不支持的模型目标格式", "Unsupported model target format"))
}

func (p *Pipeline) dispatchCall(ctx context.Context, user string, call ProviderCall) (provider.GenerateResult, error) {
	switch c := call.(type) {
	case nil:
		return provider.GenerateResult{}, model.ErrBadInput(i18n.Pick(ctx, "不支持的模型目标格式", "Unsupported model target format"))
	case GeminiCall:
		if p.gemini == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 Gemini 服务（缺少 API Key）", "Gemini service not configured (missing API key)"))
		}
		return p.gemini.Generate(ctx, provider.GeminiRequest{
			Target:       c.TargetVal,
			User:         user,
			Instructions: c.Instructions,
			Messages:     c.Messages,
			Image:        c.Image,
		})

	case OpenCodeCall:
		if p.openCode == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 OpenCode 服务（缺少 OPENCODE_URL）", "OpenCode service not configured (missing OPENCODE_URL)"))
		}
		return p.openCode.Generate(ctx, provider.OpenCodeRequest{
			Target: c.TargetVal,
			User:   user,
			RawMsg: c.RawMsg,
			RawRef: c.RawRef,
		})

	case JevCall:
		if p.decider == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置决策模型服务（缺少 OpenRouter Key）", "Decision model service not configured (missing OpenRouter key)"))
		}
		return p.decider.Decide(ctx, c.TargetVal, c.State, c.RuleYAML, user)

	case OpenRouterCall:
		if p.openRouter == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置 OpenRouter 服务（缺少 API Key）", "OpenRouter service not configured (missing API key)"))
		}
		return p.openRouter.Generate(ctx, provider.OpenRouterRequest{
			Target:       c.TargetVal,
			User:         user,
			Instructions: c.Instructions,
			Messages:     c.Messages,
		})
	}
	return provider.GenerateResult{}, model.ErrBadInput(i18n.Pick(ctx, "不支持的模型目标格式", "Unsupported model target format"))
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

	p.recordUsage(ctx, plan.QQ, plan.Group, res.ModelID, res.Usage)

	if !plan.SkipContext {
		assistantMsgs := res.Messages
		if len(assistantMsgs) == 0 && strings.TrimSpace(res.Text) != "" {
			assistantMsgs = []model.Message{{
				Role:  model.RoleAssistant,
				Parts: []model.Part{model.TextPart{Text: res.Text}},
			}}
		}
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

	if len(res.Images) > 0 {
		if p.mainS3 == nil {
			return nil, "", store.ErrS3NotConfigured
		}
		urls := make([]string, 0, len(res.Images))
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
		memoBody = strings.Join(urls, "\n")
		if res.Text != "" {
			memoBody += "\n\n" + res.Text
		}
		return model.ImagesResponse{URLs: urls}, memoBody, nil
	}

	return textResp(res.Text), res.Text, nil
}

func (p *Pipeline) recordUsage(ctx context.Context, qq, group, modelID string, usage map[string]any) {
	if p.kv == nil {
		return
	}
	usagePayload := map[string]any{"modelId": modelID}
	maps.Copy(usagePayload, usage)
	usageKey := store.UsageKey(qq, group)
	usageJSON, err := json.Marshal(usagePayload)
	if err != nil {
		slog.WarnContext(ctx, "marshal usage payload failed", "qq", qq, "group", group, "err", err)
		return
	}
	if _, err := p.kv.HSet(ctx, usageKey, "last", string(usageJSON)); err != nil {
		slog.WarnContext(ctx, "save usage failed", "qq", qq, "group", group, "err", err)
		return
	}
	_, _ = p.kv.HIncrBy(ctx, usageKey, "total_calls", 1)
	inTok, outTok, _ := extractGenAITokens(usage)
	if inTok > 0 {
		_, _ = p.kv.HIncrBy(ctx, usageKey, "total_in", inTok)
	}
	if outTok > 0 {
		_, _ = p.kv.HIncrBy(ctx, usageKey, "total_out", outTok)
	}
	_ = p.kv.Expire(ctx, usageKey, 30*24*time.Hour)
}

func (p *Pipeline) createMemoBestEffort(ctx context.Context, content string) string {
	if p.memos == nil || !p.memos.Configured() || strings.TrimSpace(content) == "" {
		return ""
	}
	createCtx, cancel := context.WithTimeout(ctx, memoCreateTimeout)
	defer cancel()
	var memoName string
	if err := retryWithBackoffBudget(createCtx, p.memoRetryBudget, 200*time.Millisecond, func() error {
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
	if err := retryWithBackoffBudget(ctx, p.memoRetryBudget, 200*time.Millisecond, func() error {
		return p.memos.PatchContent(ctx, memoName, content)
	}); err != nil {
		slog.ErrorContext(ctx, "patch memo failed", "memo", memoName, "err", err)
		return false
	}
	return true
}

func retryWithBackoff(ctx context.Context, baseDelay time.Duration, fn func() error) error {
	return retryWithBackoffBudget(ctx, nil, baseDelay, fn)
}

func retryWithBackoffBudget(ctx context.Context, budget *bg.RetryBudget, baseDelay time.Duration, fn func() error) error {
	const attempts = 3
	budget.RecordAttempt()
	var err error
	for i := range attempts {
		if err = fn(); err == nil {
			return nil
		}
		if i == attempts-1 || !isRetryableError(err) || ctx.Err() != nil || !budget.AllowRetry() {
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
