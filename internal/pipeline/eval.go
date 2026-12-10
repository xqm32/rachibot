package pipeline

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"maps"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/bg"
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
	resp model.Response
	err  error
}

type memoFuture struct {
	done chan struct{}
	name string
}

func (m *memoFuture) wait(ctx context.Context) string {
	if m == nil {
		return ""
	}
	select {
	case <-m.done:
		return m.name
	case <-ctx.Done():
		return ""
	}
}

func (m *memoFuture) tryName() string {
	if m == nil {
		return ""
	}
	select {
	case <-m.done:
		return m.name
	default:
		return ""
	}
}

func startMemoFuture(ctx context.Context, memos MemoStore) *memoFuture {
	if memos == nil || !memos.Configured() {
		return nil
	}
	fut := &memoFuture{done: make(chan struct{})}
	go func() {
		defer close(fut.done)
		defer func() {
			if r := recover(); r != nil {
				slog.ErrorContext(ctx, "create placeholder memo panic", "panic", r)
			}
		}()
		createCtx, cancel := context.WithTimeout(ctx, memoCreateTimeout)
		defer cancel()
		if created, createErr := memos.Create(createCtx, "少女祈祷中..."); createErr == nil {
			fut.name = created
			span := trace.SpanFromContext(ctx)
			span.SetAttributes(attribute.String("rachibot.memo", created))
			span.AddEvent("memo.created", trace.WithAttributes(attribute.String("rachibot.memo", created)))
		} else {
			slog.WarnContext(ctx, "create placeholder memo failed", "err", createErr)
		}
	}()
	return fut
}

func (p *Pipeline) evalAIPlan(ctx context.Context, plan ResolvedAIPlan) (model.Response, string, error) {
	hasMemos := p.memos != nil && p.memos.Configured()
	sender, receiver := bg.NewOneShot[raceOutcome]()
	memoReady := make(chan *memoFuture, 1)

	attrs := []attribute.KeyValue{
		attribute.String("rachibot.provider", plan.Call.Backend()),
		attribute.String("rachibot.model", plan.Call.ModelID()),
	}
	err := p.pool.SpawnWithPanic(
		ctx,
		p.tracer,
		"pipeline.respond",
		attrs,
		func(bgCtx context.Context) {
			memoCtx, cancelMemo := context.WithCancel(bgCtx)
			mf := startMemoFuture(memoCtx, p.memos)
			memoReady <- mf
			// Wait on mf.done before cancelMemo runs so LIFO defer cancels first if needed.
			if mf != nil {
				defer func() { <-mf.done }()
			}
			defer cancelMemo()

			resp, genErr := p.respond(bgCtx, plan, mf, cancelMemo)
			telemetry.RecordSpanError(trace.SpanFromContext(bgCtx), genErr)
			if !sender.Deliver(raceOutcome{resp: resp, err: genErr}) && genErr != nil {
				slog.ErrorContext(bgCtx, "detached respond failed", "memo", mf.tryName(), "err", genErr)
			}
		},
		func(bgCtx context.Context, r any) {
			select {
			case memoReady <- nil:
			default:
			}
			panicErr := fmt.Errorf("pipeline panic: %v", r)
			telemetry.RecordSpanError(trace.SpanFromContext(bgCtx), panicErr)
			if !sender.Deliver(raceOutcome{err: panicErr}) {
				slog.ErrorContext(bgCtx, "detached respond panic", "panic", r)
			}
		},
	)
	if err != nil {
		return nil, "error", err
	}

	timer := time.NewTimer(p.raceTimeout)
	defer timer.Stop()

	handleSpan := trace.SpanFromContext(ctx)
	select {
	case <-receiver.Done():
		out, _ := receiver.Value()
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", false))
		return out.resp, "ai", out.err
	case <-timer.C:
		if out, delivered := receiver.Detach(); delivered {
			handleSpan.SetAttributes(attribute.Bool("rachibot.detached", false))
			return out.resp, "ai", out.err
		}
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", true))
		handleSpan.AddEvent("race.timeout_detached")
		if hasMemos {
			waitCtx, cancel := context.WithTimeout(ctx, memoDetachWaitTimeout)
			defer cancel()
			var mf *memoFuture
			select {
			case mf = <-memoReady:
			case <-waitCtx.Done():
			}
			return textResp(p.memos.MemoURL(mf.wait(waitCtx))), "ai_detached", nil
		}
		return textResp(""), "ai_detached", nil
	case <-ctx.Done():
		if out, delivered := receiver.Detach(); delivered {
			handleSpan.SetAttributes(attribute.Bool("rachibot.detached", false))
			return out.resp, "ai", out.err
		}
		handleSpan.SetAttributes(attribute.Bool("rachibot.detached", true))
		return nil, "error", ctx.Err()
	}
}

func (p *Pipeline) respond(ctx context.Context, plan ResolvedAIPlan, memoFut *memoFuture, cancelMemo context.CancelFunc) (model.Response, error) {
	var res provider.GenerateResult
	var err error
	switch mode := plan.Mode.(type) {
	case nil, singleMode:
		res, err = p.generate(ctx, plan)
	case versusMode:
		res, err = p.generateVersus(ctx, plan, mode)
	case debateMode:
		res, err = p.generateDebate(ctx, plan, mode)
	case pipeMode:
		res, err = p.generatePipe(ctx, plan, mode)
	}
	if err == nil && plan.PostProcess != nil {
		var formatted string
		formatted, err = plan.PostProcess.Apply(ctx, res.Text, plan.Call.RawSpec())
		if err == nil {
			res.Text = formatted
			res.Messages = []model.Message{{
				Role:  model.RoleAssistant,
				Parts: []model.Part{model.TextPart{Text: formatted}},
			}}
		}
	}
	if err != nil {
		if plan.FallbackText != "" && !errors.Is(err, context.Canceled) && !errors.Is(err, context.DeadlineExceeded) {
			slog.WarnContext(ctx, "ai generation failed; returning fallback text",
				"qq", plan.QQ, "group", plan.Group, "model", plan.Call.ModelID(), "err", err)
			p.settleErrorMemo(ctx, memoFut, cancelMemo, plan.FallbackText)
			return textResp(plan.FallbackText), nil
		}
		p.settleErrorMemo(ctx, memoFut, cancelMemo, "❌ "+model.UserErrorMessage(err))
		return nil, err
	}

	memoName := memoFut.wait(ctx)
	return p.postProcess(ctx, res, plan, memoName)
}

func (p *Pipeline) settleErrorMemo(ctx context.Context, memoFut *memoFuture, cancelMemo context.CancelFunc, content string) {
	if memoFut == nil {
		return
	}
	patchCtx, cancelPatch := context.WithTimeout(ctx, 100*time.Millisecond)
	memoName := memoFut.wait(patchCtx)
	cancelPatch()
	if memoName != "" {
		p.patchMemoBestEffort(ctx, memoName, content)
	} else if cancelMemo != nil {
		cancelMemo()
	}
}

func (p *Pipeline) generateVersus(ctx context.Context, plan ResolvedAIPlan, mode versusMode) (provider.GenerateResult, error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.versus",
		trace.WithAttributes(attribute.Int("rachibot.versus_count", 1+len(mode.Opponents))),
	)
	defer span.End()

	contenders := make([]provider.Target, 0, 1+len(mode.Opponents))
	contenders = append(contenders, plan.Call.Target())
	contenders = append(contenders, mode.Opponents...)

	entries := make([]versusEntry, len(contenders))
	grp, grpCtx := errgroup.WithContext(ctx)
	grp.SetLimit(4)
	for i, contender := range contenders {
		grp.Go(func() error {
			started := time.Now()
			var (
				subPlan ResolvedAIPlan
				out     provider.GenerateResult
				genErr  error
			)
			if i == 0 {
				subPlan = plan
				subPlan.Mode = singleMode{}
				subPlan.PostProcess = nil
			} else {
				subPlan, genErr = plan.withSingleSubCall(contender, plan.Instructions, plan.AllMessages, plan.RawMsg, plan.RawRef)
			}
			if genErr == nil {
				out, genErr = p.generate(grpCtx, subPlan)
			}
			entries[i] = versusEntry{
				Label:   formatContenderLabel(i, contender),
				Text:    out.Text,
				Latency: time.Since(started),
				Err:     genErr,
			}
			return nil
		})
	}
	_ = grp.Wait()

	var succeeded int
	var firstErr error
	modelIDs := make([]string, len(contenders))
	for i, e := range entries {
		modelIDs[i] = contenders[i].RawSpec()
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
	if mode.Judge != nil && succeeded >= 2 {
		judgeLabel = mode.Judge.RawSpec()
		judgePrompt := buildJudgePrompt(plan.RawMsg, entries)
		judgePlan, jErr := plan.withSingleSubCall(mode.Judge, nil, []model.Message{{
			Role:  model.RoleUser,
			Parts: []model.Part{model.TextPart{Text: judgePrompt}},
		}}, judgePrompt, "")
		if jErr == nil {
			var jRes provider.GenerateResult
			jRes, jErr = p.generate(ctx, judgePlan)
			if jErr == nil {
				judgeVerdict = jRes.Text
			}
		}
		if jErr != nil {
			slog.WarnContext(ctx, "versus judge failed", "judge", judgeLabel, "err", jErr)
		}
	}

	combined := formatVersusResult(entries, judgeLabel, judgeVerdict)
	return provider.GenerateResult{
		Text:     combined,
		ModelID:  "arena:" + strings.Join(modelIDs, "+"),
		Messages: []model.Message{{Role: model.RoleAssistant, Parts: []model.Part{model.TextPart{Text: combined}}}},
	}, nil
}

func (p *Pipeline) generateDebate(ctx context.Context, plan ResolvedAIPlan, mode debateMode) (provider.GenerateResult, error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.debate",
		trace.WithAttributes(attribute.Int("rachibot.debate_rounds", mode.Rounds)),
	)
	defer span.End()

	sides := []struct {
		side   string
		target provider.Target
	}{
		{side: "正方", target: plan.Call.Target()},
		{side: "反方", target: mode.Opponent},
	}

	turns := make([]debateTurn, 0, mode.Rounds*2)
	for round := 1; round <= mode.Rounds; round++ {
		for _, s := range sides {
			prompt := buildDebateTurnPrompt(plan.RawMsg, s.side, round, mode.Rounds, turns)
			turnPlan, err := plan.withSingleSubCall(s.target, nil, []model.Message{{
				Role:  model.RoleUser,
				Parts: []model.Part{model.TextPart{Text: prompt}},
			}}, prompt, "")
			if err != nil {
				return provider.GenerateResult{}, fmt.Errorf("debate round %d (%s %s): %w", round, s.side, s.target.RawSpec(), err)
			}

			started := time.Now()
			out, genErr := p.generate(ctx, turnPlan)
			if genErr != nil {
				return provider.GenerateResult{}, fmt.Errorf("debate round %d (%s %s): %w", round, s.side, s.target.RawSpec(), genErr)
			}
			turns = append(turns, debateTurn{
				Round:   round,
				Side:    s.side,
				Model:   s.target.RawSpec(),
				Text:    out.Text,
				Latency: time.Since(started),
			})
		}
	}

	var judgeLabel, judgeVerdict string
	if mode.Judge != nil {
		judgeLabel = mode.Judge.RawSpec()
		judgePrompt := buildDebateJudgePrompt(plan.RawMsg, turns)
		judgePlan, jErr := plan.withSingleSubCall(mode.Judge, nil, []model.Message{{
			Role:  model.RoleUser,
			Parts: []model.Part{model.TextPart{Text: judgePrompt}},
		}}, judgePrompt, "")
		if jErr == nil {
			var jRes provider.GenerateResult
			jRes, jErr = p.generate(ctx, judgePlan)
			if jErr == nil {
				judgeVerdict = jRes.Text
			}
		}
		if jErr != nil {
			slog.WarnContext(ctx, "debate judge failed", "judge", judgeLabel, "err", jErr)
		}
	}

	combined := formatDebateResult(turns, judgeLabel, judgeVerdict)
	return provider.GenerateResult{
		Text:     combined,
		ModelID:  "debate:" + plan.Call.RawSpec() + "+vs+" + mode.Opponent.RawSpec(),
		Messages: []model.Message{{Role: model.RoleAssistant, Parts: []model.Part{model.TextPart{Text: combined}}}},
	}, nil
}

func (p *Pipeline) generatePipe(ctx context.Context, plan ResolvedAIPlan, mode pipeMode) (provider.GenerateResult, error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.pipe",
		trace.WithAttributes(attribute.Int("rachibot.pipe_stages", 1+len(mode.Stages))),
	)
	defer span.End()

	started := time.Now()
	firstPlan := plan
	firstPlan.Mode = singleMode{}
	firstPlan.PostProcess = nil
	res, err := p.generate(ctx, firstPlan)
	if err != nil {
		return provider.GenerateResult{}, fmt.Errorf("pipe stage 1 (%s): %w", plan.Call.RawSpec(), err)
	}

	labels := make([]string, 0, 1+len(mode.Stages))
	labels = append(labels, plan.Call.RawSpec())
	prevModel := plan.Call.RawSpec()
	totalStages := 1 + len(mode.Stages)

	for i, stageTarget := range mode.Stages {
		stagePrompt := buildPipeStagePrompt(plan.RawMsg, prevModel, res.Text, i+2, totalStages)
		stagePlan, buildErr := plan.withSingleSubCall(stageTarget, nil, []model.Message{{
			Role:  model.RoleUser,
			Parts: []model.Part{model.TextPart{Text: stagePrompt}},
		}}, stagePrompt, "")
		if buildErr != nil {
			return provider.GenerateResult{}, fmt.Errorf("pipe stage %d (%s): %w", i+2, stageTarget.RawSpec(), buildErr)
		}

		res, err = p.generate(ctx, stagePlan)
		if err != nil {
			return provider.GenerateResult{}, fmt.Errorf("pipe stage %d (%s): %w", i+2, stageTarget.RawSpec(), err)
		}
		prevModel = stageTarget.RawSpec()
		labels = append(labels, prevModel)
	}

	combined := formatPipeResult(labels, time.Since(started), res.Text)
	return provider.GenerateResult{
		Text:     combined,
		Usage:    res.Usage,
		ModelID:  "pipe:" + strings.Join(labels, "+"),
		Messages: []model.Message{{Role: model.RoleAssistant, Parts: []model.Part{model.TextPart{Text: combined}}}},
	}, nil
}

func (p *Pipeline) limiterFor(backend string) *bg.AdaptiveLimiter {
	if p.backendLimiters == nil {
		return nil
	}
	return p.backendLimiters[backend]
}

func (p *Pipeline) generate(ctx context.Context, plan ResolvedAIPlan) (provider.GenerateResult, error) {
	if plan.Call == nil {
		return provider.GenerateResult{}, model.ErrBadInput("不支持的模型目标格式")
	}

	backend := plan.Call.Backend()
	modelName := plan.Call.ModelID()
	limiter := p.limiterFor(backend)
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
			return provider.GenerateResult{}, model.ErrTooManyRequests("当前模型队列繁忙，请稍后再试")
		}
		return provider.GenerateResult{}, acquireErr
	}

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

func extractGenAITokens(usage map[string]any) (inputTokens, outputTokens, reasoningTokens int64) {
	if len(usage) == 0 {
		return 0, 0, 0
	}
	inputTokens = firstUsageInt64(usage, "promptTokenCount", "prompt_tokens")
	outputTokens = firstUsageInt64(usage, "candidatesTokenCount", "completion_tokens")
	reasoningTokens = firstUsageInt64(usage, "thoughtsTokenCount")
	return inputTokens, outputTokens, reasoningTokens
}

func firstUsageInt64(usage map[string]any, keys ...string) int64 {
	for _, k := range keys {
		raw, ok := usage[k]
		if !ok || raw == nil {
			continue
		}
		switch v := raw.(type) {
		case int:
			return int64(v)
		case int32:
			return int64(v)
		case int64:
			return v
		case float64:
			return int64(v)
		}
	}
	return 0
}

func (p *Pipeline) dispatchCall(ctx context.Context, user string, call ProviderCall) (provider.GenerateResult, error) {
	switch c := call.(type) {
	case nil:
		return provider.GenerateResult{}, model.ErrBadInput("不支持的模型目标格式")
	case GeminiCall:
		if p.gemini == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable("未配置 Gemini 服务（缺少 API Key）")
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
			return provider.GenerateResult{}, model.ErrServiceUnavailable("未配置 OpenCode 服务（缺少 OPENCODE_URL）")
		}
		return p.openCode.Generate(ctx, provider.OpenCodeRequest{
			Target: c.TargetVal,
			User:   user,
			RawMsg: c.RawMsg,
			RawRef: c.RawRef,
		})

	case JevCall:
		if p.decider == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable("未配置决策模型服务（缺少 OpenRouter Key）")
		}
		return p.decider.Decide(ctx, c.TargetVal, c.State, c.RuleYAML, user)

	case OpenRouterCall:
		if p.openRouter == nil {
			return provider.GenerateResult{}, model.ErrServiceUnavailable("未配置 OpenRouter 服务（缺少 API Key）")
		}
		return p.openRouter.Generate(ctx, provider.OpenRouterRequest{
			Target:       c.TargetVal,
			User:         user,
			Instructions: c.Instructions,
			Messages:     c.Messages,
		})
	}
	return provider.GenerateResult{}, model.ErrBadInput("不支持的模型目标格式")
}

func (p *Pipeline) postProcess(
	ctx context.Context,
	res provider.GenerateResult,
	plan ResolvedAIPlan,
	memoName string,
) (out model.Response, err error) {
	ctx, span := p.tracer.Start(ctx, "pipeline.post_process")
	var imagesUploaded int
	var memoPatched bool
	defer func() {
		span.SetAttributes(
			attribute.Int("rachibot.images_uploaded", imagesUploaded),
			attribute.Bool("rachibot.memo_patched", memoPatched),
		)
		telemetry.EndSpan(span, err)
	}()

	usagePayload := map[string]any{"modelId": res.ModelID}
	maps.Copy(usagePayload, res.Usage)
	if usageJSON, err := json.Marshal(usagePayload); err != nil {
		slog.WarnContext(ctx, "marshal usage payload failed", "qq", plan.QQ, "group", plan.Group, "err", err)
	} else if err := p.kv.Set(ctx, store.UsageKey(plan.QQ, plan.Group), string(usageJSON)); err != nil {
		slog.WarnContext(ctx, "save usage failed", "qq", plan.QQ, "group", plan.Group, "err", err)
	}

	if !plan.SkipContext {
		turnToSave := sanitizeHistoryMessages(append(append([]model.Message(nil), plan.TurnMessages...), res.Messages...))
		if ctxJSON, err := json.Marshal(turnToSave); err != nil {
			slog.WarnContext(ctx, "marshal context turn failed", "qq", plan.QQ, "group", plan.Group, "err", err)
		} else {
			ctxKey := store.ContextKey(plan.QQ, plan.Group)
			if err := p.kv.AppendCappedList(ctx, ctxKey, 42, time.Hour, string(ctxJSON)); err != nil {
				slog.WarnContext(ctx, "save context pipeline failed", "qq", plan.QQ, "group", plan.Group, "err", err)
			}
		}
	}

	if len(res.Images) > 0 && p.mainS3 != nil {
		urls, uploadErr := p.uploadGeneratedImages(ctx, res.Images)
		if uploadErr != nil {
			if plan.FallbackText != "" {
				slog.WarnContext(ctx, "image upload failed; returning fallback text",
					"qq", plan.QQ, "group", plan.Group, "model", plan.Call.ModelID(), "err", uploadErr)
				memoPatched = p.patchMemoBestEffort(ctx, memoName, plan.FallbackText)
				return textResp(plan.FallbackText), nil
			}
			return nil, uploadErr
		}
		imagesUploaded = len(urls)
		memoBody := strings.Join(urls, "\n")
		if res.Text != "" {
			memoBody += "\n\n" + res.Text
		}
		memoPatched = p.patchMemoBestEffort(ctx, memoName, memoBody)
		return model.ImagesResponse{URLs: urls}, nil
	}

	if plan.FallbackText != "" && (isGeminiImageCall(plan.Call) || strings.TrimSpace(res.Text) == "") {
		slog.WarnContext(ctx, "expected image or text output missing; returning fallback text",
			"qq", plan.QQ, "group", plan.Group, "model", plan.Call.ModelID())
		memoPatched = p.patchMemoBestEffort(ctx, memoName, plan.FallbackText)
		return textResp(plan.FallbackText), nil
	}

	memoPatched = p.patchMemoBestEffort(ctx, memoName, res.Text)

	if plan.WantMemo && p.memos != nil {
		memoURL := p.memos.MemoURL(memoName)
		if memoURL != "" {
			return textResp("📝 " + memoURL + "\n\n" + res.Text), nil
		}
	}

	return textResp(res.Text), nil
}

func (p *Pipeline) uploadGeneratedImages(ctx context.Context, images []model.ImageFile) ([]string, error) {
	urls := make([]string, 0, len(images))
	for _, img := range images {
		ext := imageExt(img.MediaType)
		id, err := model.UUIDv7()
		if err != nil {
			return nil, err
		}
		key := id + "." + ext
		if err := p.mainS3.Put(ctx, key, img.Data, img.MediaType); err != nil {
			return nil, err
		}
		presigned, err := p.mainS3.PresignGet(ctx, key, time.Hour)
		if err != nil {
			return nil, err
		}
		urls = append(urls, presigned)
	}
	return urls, nil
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
