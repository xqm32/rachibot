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

func TestGeneratePanicReleasesAdaptiveLimiter(t *testing.T) {
	p := New(Options{
		Gemini: panicGeminiProvider{},
	})
	defer func() {
		p.Close()
		p.Wait()
	}()

	lim := p.poolLimiters[poolGemini]
	plan := ResolvedAIPlan{
		QQ: "u1",
		Call: GeminiCall{
			TargetVal: provider.GeminiTarget{Raw: "gemini/gemini-2.5-flash", Model: "gemini-2.5-flash"},
		},
		Mode: singleMode{},
	}
	func() {
		defer func() {
			if r := recover(); r == nil {
				t.Fatal("expected panic from panicGeminiProvider")
			}
		}()
		_, _ = p.generate(t.Context(), plan)
	}()
	if inFlight, _ := lim.Stats(); inFlight != 0 {
		t.Fatalf("AdaptiveLimiter inFlight = %d after panic, want 0", inFlight)
	}
}

func TestPostProcessCoreImagesWithoutS3ReturnsErrS3NotConfigured(t *testing.T) {
	p := New(Options{})
	defer func() {
		p.Close()
		p.Wait()
	}()

	_, _, err := p.postProcessCore(t.Context(), provider.GenerateResult{
		Text: "here is an image",
		Images: []model.ImageFile{
			{MediaType: "image/png", Data: []byte("png")},
		},
	}, ResolvedAIPlan{QQ: "u1", SkipContext: true})
	if !errors.Is(err, store.ErrS3NotConfigured) {
		t.Fatalf("postProcessCore err = %v, want store.ErrS3NotConfigured", err)
	}
}

func TestEvalAIPlanWantMemoFastPathCreatesSingleMemoSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		kv := newFakeKV()
		_ = kv.Set(t.Context(), store.AliasKey("g"), "gemini/gemini-2.5-flash")

		memos := &virtualMemoClient{}
		gem := &fakeGemini{
			delay: 100 * time.Millisecond,
			reply: "fast memo body",
		}
		p := New(Options{
			BaseContext: t.Context(),
			Deps:        &command.Deps{KV: kv},
			KV:          kv,
			Memos:       memos,
			Gemini:      gem,
			RaceTimeout: 90 * time.Second,
		})

		resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "grp1", Msg: "/g#memo write"})
		if err != nil {
			t.Fatalf("Handle failed: %v", err)
		}
		want := "📝 https://memos.example/memos/virtual-90s\n\nfast memo body"
		if got := model.ResponseText(resp); got != want {
			t.Fatalf("response = %q, want %q", got, want)
		}
		p.Close()
		p.Wait()

		if got := memos.createCalls.Load(); got != 1 {
			t.Fatalf("Memos.Create calls = %d, want 1", got)
		}
		if got := memos.patchCalls.Load(); got != 0 {
			t.Fatalf("Memos.PatchContent calls = %d, want 0", got)
		}
	})
}
