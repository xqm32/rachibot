package pipeline

import (
	"context"
	"errors"
	"strings"
	"sync"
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
		resp, err := p.Handle(t.Context(), model.Request{QQ: "u1", Group: "grp1", Msg: "/g slow"})
		elapsed := time.Since(start)
		if err != nil {
			t.Fatalf("Handle failed: %v", err)
		}
		if got := model.ResponseText(resp); got != "" {
			t.Fatalf("expected empty fallback URL when memo hangs past 5s wait, got %q", got)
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
