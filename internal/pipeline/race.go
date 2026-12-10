package pipeline

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/xqm32/rachibot/internal/bg"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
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

func isRetryableError(err error) bool {
	return model.ClassifyError(err).Retryable
}
