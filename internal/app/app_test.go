package app

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/pipeline"
	"github.com/xqm32/rachibot/internal/server"
)

type slowPipelineHandler struct {
	started chan struct{}
	delay   time.Duration
}

func (s *slowPipelineHandler) Handle(ctx context.Context, _ model.Request) (model.Response, error) {
	if s.started != nil {
		close(s.started)
	}
	if s.delay > 0 {
		t := time.NewTimer(s.delay)
		defer t.Stop()
		select {
		case <-t.C:
		case <-ctx.Done():
			return nil, ctx.Err()
		}
	}
	return model.TextResponse{Text: "ok"}, nil
}

func TestWaitDoneDeadline(t *testing.T) {
	if !waitDoneDeadline(nil, time.Now().Add(-time.Second)) {
		t.Fatal("nil channel must report completed")
	}
	closed := make(chan struct{})
	close(closed)
	if !waitDoneDeadline(closed, time.Now().Add(-time.Second)) {
		t.Fatal("already-closed channel must report completed even when deadline passed")
	}
	open := make(chan struct{})
	if waitDoneDeadline(open, time.Now().Add(-time.Second)) {
		t.Fatal("open channel with past deadline must return false")
	}
}

func TestAppDrainIdlePipelineAtEdgeDeadlineDoesNotCancelBG(t *testing.T) {
	bgCtx, cancelBG := context.WithCancel(t.Context())
	defer cancelBG()

	pipe := pipeline.New(pipeline.Options{BaseContext: bgCtx})
	a := &App{
		Pipeline: pipe,
		bgCtx:    bgCtx,
		cancelBG: cancelBG,
	}
	// Simulate edge completing right at deadline (rem <= 0) while Pipeline is already idle.
	a.drainUntil(30*time.Millisecond, time.Now().Add(-time.Millisecond))
	if bgCtx.Err() != nil {
		t.Fatalf("expected idle Pipeline not to trigger timeout/cancelBG, got bgCtx.Err()=%v", bgCtx.Err())
	}
}

func TestAppDrainTimeoutCancelsBGAndZeroGraceCloses(t *testing.T) {
	t.Run("zero grace closes and cancels immediately", func(t *testing.T) {
		bgCtx, cancelBG := context.WithCancel(t.Context())
		a := &App{
			Server:   server.New(server.Options{BaseContext: bgCtx}),
			Pipeline: pipeline.New(pipeline.Options{BaseContext: bgCtx}),
			bgCtx:    bgCtx,
			cancelBG: cancelBG,
		}
		a.Drain(0)
		if bgCtx.Err() == nil {
			t.Fatal("expected Drain(0) to cancel bgCtx")
		}
	})

	t.Run("edge timeout cancels bgCtx and unblocks hung task", func(t *testing.T) {
		bgCtx, cancelBG := context.WithCancel(t.Context())
		defer cancelBG()

		started := make(chan struct{})
		srv := server.New(server.Options{
			BaseContext: bgCtx,
			Pipeline: &slowPipelineHandler{
				started: started,
				delay:   5 * time.Second,
			},
		})
		pipe := pipeline.New(pipeline.Options{BaseContext: bgCtx})

		rec := httptest.NewRecorder()
		req := httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/memos", strings.NewReader(`{
			"activityType":"memos.memo.created",
			"memo":{"name":"memos/drain2","content":"/ping"}
		}`))
		srv.Handler().ServeHTTP(rec, req)
		<-started

		a := &App{
			Server:   srv,
			Pipeline: pipe,
			bgCtx:    bgCtx,
			cancelBG: cancelBG,
		}
		a.Drain(15 * time.Millisecond)
		if bgCtx.Err() == nil {
			t.Fatal("expected Drain timeout to cancel bgCtx")
		}
	})
}
