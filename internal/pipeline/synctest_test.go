package pipeline

import (
	"context"
	"errors"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"

	"github.com/xqm32/rachibot/internal/command"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"github.com/xqm32/rachibot/internal/store"
)

type virtualMemoClient struct {
	mu          sync.Mutex
	createDelay time.Duration
	hangCreate  bool
	createCalls atomic.Int32
	patchCalls  atomic.Int32
	patched     string
	patchGate   chan struct{}
}

func (c *virtualMemoClient) Configured() bool { return true }
func (c *virtualMemoClient) MemoURL(name string) string {
	if name == "" {
		return ""
	}
	return "https://memos.example/" + name
}
func (c *virtualMemoClient) Create(ctx context.Context, _ string) (string, error) {
	c.createCalls.Add(1)
	if c.hangCreate {
		<-ctx.Done()
		return "", ctx.Err()
	}
	if c.createDelay > 0 {
		select {
		case <-time.After(c.createDelay):
		case <-ctx.Done():
			return "", ctx.Err()
		}
	}
	return "memos/virtual-90s", nil
}
func (c *virtualMemoClient) PatchContent(_ context.Context, _, content string) error {
	c.patchCalls.Add(1)
	c.mu.Lock()
	c.patched = content
	gate := c.patchGate
	c.mu.Unlock()
	if gate != nil {
		close(gate)
	}
	return nil
}

type panicGeminiProvider struct{}

func (panicGeminiProvider) Generate(context.Context, provider.GeminiRequest) (provider.GenerateResult, error) {
	panic("synctest boom")
}

func TestEvalAIPlanVirtualTime90sDetachSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		kv := newFakeKV()
		_ = kv.Set(t.Context(), store.AliasKey("g"), "gemini/gemini-2.5-flash")

		patchGate := make(chan struct{})
		memos := &virtualMemoClient{
			createDelay: 100 * time.Millisecond,
			patchGate:   patchGate,
		}
		gem := &fakeGemini{
			delay: 120 * time.Second, // exceeds 90s raceTimeout
			reply: "deep research completed",
		}
		p := New(Options{
			BaseContext: t.Context(),
			Deps:        &command.Deps{KV: kv},
			KV:          kv,
			Memos:       memos,
			Gemini:      gem,
			RaceTimeout: 90 * time.Second,
		})

		resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "grp1", Msg: "/g synthesize"})
		if err != nil {
			t.Fatalf("Handle failed: %v", err)
		}
		if got := model.ResponseText(resp); got != "https://memos.example/memos/virtual-90s" {
			t.Fatalf("detached response = %q, want memo URL", got)
		}

		<-patchGate
		p.Close()
		p.Wait()

		memos.mu.Lock()
		gotPatched := memos.patched
		memos.mu.Unlock()
		if gotPatched != "deep research completed" {
			t.Fatalf("patched memo = %q, want %q", gotPatched, "deep research completed")
		}
	})
}

func TestEvalAIPlanHungMemoDetachWaitTimeoutSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		kv := newFakeKV()
		_ = kv.Set(t.Context(), store.AliasKey("g"), "gemini/gemini-2.5-flash")

		memos := &virtualMemoClient{hangCreate: true}
		gem := &fakeGemini{
			delay: 30 * time.Second,
			reply: "done eventually",
		}
		p := New(Options{
			BaseContext: t.Context(),
			Deps:        &command.Deps{KV: kv},
			KV:          kv,
			Memos:       memos,
			Gemini:      gem,
			RaceTimeout: 10 * time.Second,
		})

		start := time.Now()
		_, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "grp1", Msg: "/g slow"})
		elapsed := time.Since(start)
		if !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("Handle err = %v, want model.ErrUnavailable", err)
		}
		if elapsed != 15*time.Second {
			t.Fatalf("elapsed = %v, want exact 15s (10s race + 5s memo detach wait)", elapsed)
		}
		p.Close()
		p.Wait()
	})
}

func TestEvalAIPlanCallerCancelAndPanicSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		kv := newFakeKV()
		_ = kv.Set(t.Context(), store.AliasKey("g"), "gemini/gemini-2.5-flash")

		gem := &fakeGemini{
			delay: 30 * time.Second,
			reply: "late",
		}
		p := New(Options{
			BaseContext: t.Context(),
			Deps:        &command.Deps{KV: kv},
			KV:          kv,
			Gemini:      gem,
			RaceTimeout: 90 * time.Second,
		})

		reqCtx, cancel := context.WithCancel(t.Context())
		go func() {
			time.Sleep(2 * time.Second)
			cancel()
		}()

		_, err := p.Handle(reqCtx, model.Request{QQ: "u1", Group: "grp1", Msg: "/g hello"})
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("Handle err = %v, want context.Canceled", err)
		}
		p.Close()
		p.Wait()

		pPanic := New(Options{
			BaseContext: t.Context(),
			Deps:        &command.Deps{KV: kv},
			KV:          kv,
			Gemini:      panicGeminiProvider{},
			RaceTimeout: 10 * time.Second,
		})
		_, pErr := pPanic.Handle(t.Context(), model.Request{QQ: "u1", Group: "grp1", Msg: "/g boom"})
		if pErr == nil || !strings.Contains(pErr.Error(), "synctest boom") {
			t.Fatalf("expected recovered panic error, got %v", pErr)
		}
		pPanic.Close()
		pPanic.Wait()
	})
}

func TestEvalAIPlanWantMemo90sDetachSingleMemoSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		kv := newFakeKV()
		_ = kv.Set(t.Context(), store.AliasKey("g"), "gemini/gemini-2.5-flash")

		patchGate := make(chan struct{})
		memos := &virtualMemoClient{patchGate: patchGate}
		gem := &fakeGemini{
			delay: 120 * time.Second,
			reply: "memo body after timeout",
		}
		p := New(Options{
			BaseContext: t.Context(),
			Deps:        &command.Deps{KV: kv},
			KV:          kv,
			Memos:       memos,
			Gemini:      gem,
			RaceTimeout: 90 * time.Second,
		})

		resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "grp1", Msg: "/g#memo slow"})
		if err != nil {
			t.Fatalf("Handle failed: %v", err)
		}
		if got := model.ResponseText(resp); got != "https://memos.example/memos/virtual-90s" {
			t.Fatalf("detached response = %q, want memo URL", got)
		}

		<-patchGate
		p.Close()
		p.Wait()

		if gotCreates := memos.createCalls.Load(); gotCreates != 1 {
			t.Fatalf("Memos.Create calls = %d, want 1 (no orphan duplicate memo)", gotCreates)
		}
		if gotPatches := memos.patchCalls.Load(); gotPatches != 1 {
			t.Fatalf("Memos.PatchContent calls = %d, want 1", gotPatches)
		}
	})
}

func TestEvalAIPlanPoolSaturationBudgetSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		kv := newFakeKV()
		_ = kv.Set(t.Context(), store.AliasKey("g"), "gemini/gemini-2.5-flash")

		gem := &fakeGemini{
			delay: 25 * time.Second,
			reply: "done",
		}
		p := New(Options{
			BaseContext: t.Context(),
			Deps:        &command.Deps{KV: kv},
			KV:          kv,
			Gemini:      gem,
			RaceTimeout: 10 * time.Second,
			MaxBGJobs:   1,
		})

		firstErr := make(chan error, 1)
		go func() {
			_, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "grp1", Msg: "/g first"})
			firstErr <- err
		}()
		synctest.Wait()

		start := time.Now()
		_, secondErr := p.Handle(t.Context(), model.Request{QQ: "u2", Group: "grp1", Msg: "/g second"})
		elapsed := time.Since(start)

		if !errors.Is(secondErr, model.ErrUnavailable) {
			t.Fatalf("saturated pool err = %v, want model.ErrUnavailable", secondErr)
		}
		if elapsed != 10*time.Second {
			t.Fatalf("pool-admission budget elapsed = %v, want 10s", elapsed)
		}
		<-firstErr
		p.Close()
		p.Wait()
	})
}

func TestEvalWithImageCacheSingleflightLocaleAndCancelSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		kv := newFakeKV()
		s3 := &fakeS3{}
		gem := &fakeGemini{
			delay: 100 * time.Millisecond,
			images: []model.ImageFile{{
				MediaType: "image/png",
				Data:      []byte("png-bytes"),
			}},
		}
		p := New(Options{
			BaseContext: t.Context(),
			Deps:        &command.Deps{KV: kv},
			KV:          kv,
			MainS3:      s3,
			Gemini:      gem,
			RaceTimeout: 10 * time.Second,
		})

		plan := ResolvedAIPlan{
			QQ:    "u1",
			Group: "g1",
			Call: GeminiCall{
				TargetVal: provider.GeminiTarget{Raw: "gemini/gemini-nano-banana", Model: "gemini-nano-banana"},
				Messages:  []model.Message{{Role: model.RoleUser, Parts: []model.Part{model.TextPart{Text: "draw"}}}},
			},
			Mode:          singleMode{},
			ImageCacheKey: "cache/help/synctest-key",
		}

		ctx1, cancel1 := context.WithCancel(i18n.WithLocale(t.Context(), i18n.En))
		ctx2 := i18n.WithLocale(t.Context(), i18n.En)

		type resMsg struct {
			resp    model.Response
			outcome string
			err     error
		}
		ch1 := make(chan resMsg, 1)
		ch2 := make(chan resMsg, 1)

		go func() {
			r, o, e := p.evalWithImageCache(ctx1, plan)
			ch1 <- resMsg{r, o, e}
		}()
		go func() {
			r, o, e := p.evalWithImageCache(ctx2, plan)
			ch2 <- resMsg{r, o, e}
		}()
		synctest.Wait()

		// Canceling caller 1 must not abort the shared singleflight for caller 2.
		cancel1()
		r1 := <-ch1
		if !errors.Is(r1.err, context.Canceled) {
			t.Fatalf("caller 1 err = %v, want context.Canceled", r1.err)
		}

		r2 := <-ch2
		if r2.err != nil {
			t.Fatalf("caller 2 failed after caller 1 cancel: %v", r2.err)
		}
		if gem.calls.Load() != 1 {
			t.Fatalf("singleflight Gemini calls = %d, want 1", gem.calls.Load())
		}

		// Missing provider inside singleflight preserves caller En locale.
		pNoGem := New(Options{
			BaseContext: t.Context(),
			KV:          kv,
			MainS3:      &fakeS3{},
			RaceTimeout: 10 * time.Second,
		})
		_, _, locErr := pNoGem.evalWithImageCache(i18n.WithLocale(t.Context(), i18n.En), plan)
		if locErr == nil || !strings.Contains(locErr.Error(), "not configured") {
			t.Fatalf("expected English locale error from singleflight, got %v", locErr)
		}
		p.Close()
		p.Wait()
		pNoGem.Close()
		pNoGem.Wait()
	})
}

func TestGenerateDoesNotPoisonOpenRouterOnUnconfiguredJev(t *testing.T) {
	p := New(Options{
		OpenRouter: &fakeOpenRouter{reply: "ok"},
	})
	defer func() {
		p.Close()
		p.Wait()
	}()

	_, initLimit := p.poolLimiters[poolOpenRouter].Stats()
	jevPlan := ResolvedAIPlan{
		QQ: "u1",
		Call: JevCall{
			TargetVal: provider.JevTarget{Raw: "jev/openai/gpt-5", Model: "openai/gpt-5"},
			State:     "hello",
			RuleYAML:  "rules: []",
		},
		Mode: singleMode{},
	}
	for range 5 {
		_, err := p.generate(t.Context(), jevPlan)
		if !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("unconfigured Jev err = %v, want ErrUnavailable", err)
		}
	}
	_, afterLimit := p.poolLimiters[poolOpenRouter].Stats()
	if afterLimit != initLimit {
		t.Fatalf("OpenRouter AIMD limit poisoned by unconfigured Jev: %d -> %d", initLimit, afterLimit)
	}
}
