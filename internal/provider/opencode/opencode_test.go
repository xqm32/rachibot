package opencode

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"go.opentelemetry.io/otel"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
)

func TestGenerate(t *testing.T) {
	wantAuth := "Basic " + base64.StdEncoding.EncodeToString([]byte("opencode:secret123"))
	var steps []string

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if got := r.Header.Get("Authorization"); got != wantAuth {
			t.Fatalf("Authorization = %q, want %q", got, wantAuth)
		}
		steps = append(steps, r.Method+" "+r.URL.RequestURI())

		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/api/session":
			var body createSessionRequest
			if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
				t.Fatal(err)
			}
			if body.Agent != "piovium" || body.Model.ProviderID != "anthropic" || body.Model.ID != "claude-sonnet-4" || body.Model.Variant != "high" {
				t.Fatalf("unexpected create session body: %+v", body)
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"data":{"id":"ses_abc"}}`))

		case r.Method == http.MethodPost && r.URL.Path == "/api/session/ses_abc/prompt":
			var body promptRequest
			if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
				t.Fatal(err)
			}
			if body.Text != "quoted\n---\nfix bug" {
				t.Fatalf("prompt text = %q", body.Text)
			}
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{}`))

		case r.Method == http.MethodPost && r.URL.Path == "/api/experimental/session/ses_abc/wait":
			w.WriteHeader(http.StatusNoContent)

		case r.Method == http.MethodGet && r.URL.Path == "/api/session/ses_abc/message":
			if r.URL.Query().Get("type") != "assistant" || r.URL.Query().Get("order") != "desc" || r.URL.Query().Get("limit") != "1" {
				t.Fatalf("unexpected query: %s", r.URL.RawQuery)
			}
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"data":[{"type":"assistant","content":[{"type":"tool","text":"ignore"},{"type":"text","text":"part 1"},{"type":"text","text":"part 2"}]}]}`))

		default:
			t.Fatalf("unexpected request: %s %s", r.Method, r.URL.String())
		}
	}))
	defer srv.Close()

	p := NewProvider(srv.URL, "secret123", srv.Client())
	res, err := p.Generate(context.Background(), provider.OpenCodeRequest{
		Target: provider.OpenCodeTarget{
			Provider: "anthropic",
			Model:    "claude-sonnet-4",
			Variant:  "high",
		},
		RawRef: "quoted",
		RawMsg: "fix bug",
	})
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if res.Text != "part 1\n\npart 2" {
		t.Fatalf("Text = %q, want %q", res.Text, "part 1\n\npart 2")
	}
	if len(steps) != 4 {
		t.Fatalf("expected 4 HTTP calls, got %d: %v", len(steps), steps)
	}
}

func TestOpenCodeEmptyPasswordWaitAbortTransportErrAndSingleSpan(t *testing.T) {
	t.Run("omits Authorization header when serverPassword is empty and emits only opencode.generate span", func(t *testing.T) {
		exp := tracetest.NewInMemoryExporter()
		tp := sdktrace.NewTracerProvider(sdktrace.WithSyncer(exp))
		prevTP := otel.GetTracerProvider()
		otel.SetTracerProvider(tp)
		defer func() {
			otel.SetTracerProvider(prevTP)
			_ = tp.Shutdown(context.Background())
		}()

		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if got := r.Header.Get("Authorization"); got != "" {
				t.Fatalf("expected no Authorization header when password empty, got %q", got)
			}
			switch {
			case r.Method == http.MethodPost && r.URL.Path == "/api/session":
				_, _ = w.Write([]byte(`{"id":"ses_noauth"}`))
			case r.Method == http.MethodPost && r.URL.Path == "/api/session/ses_noauth/prompt":
				_, _ = w.Write([]byte(`{}`))
			case r.Method == http.MethodPost && r.URL.Path == "/api/experimental/session/ses_noauth/wait":
				w.WriteHeader(http.StatusNoContent)
			case r.Method == http.MethodGet && r.URL.Path == "/api/session/ses_noauth/message":
				_, _ = w.Write([]byte(`{"data":[{"type":"assistant","content":[{"type":"text","text":"done"}]}]}`))
			default:
				t.Fatalf("unexpected %s %s", r.Method, r.URL.Path)
			}
		}))
		defer srv.Close()

		p := NewProvider(srv.URL, "", srv.Client())
		res, err := p.Generate(t.Context(), provider.OpenCodeRequest{
			Target: provider.OpenCodeTarget{Provider: "openai", Model: "gpt-5"},
			RawMsg: "hi",
		})
		if err != nil || res.Text != "done" {
			t.Fatalf("Generate = (%+v, %v)", res, err)
		}
		spans := exp.GetSpans()
		if len(spans) != 1 || spans[0].Name != "opencode.generate" {
			t.Fatalf("expected single opencode.generate span, got %d (%+v)", len(spans), spans)
		}
	})

	t.Run("aborts session when ctx canceled during wait", func(t *testing.T) {
		var aborted atomic.Bool
		waitStarted := make(chan struct{})
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch {
			case r.Method == http.MethodPost && r.URL.Path == "/api/session":
				_, _ = w.Write([]byte(`{"id":"ses_cancel"}`))
			case r.Method == http.MethodPost && r.URL.Path == "/api/session/ses_cancel/prompt":
				_, _ = w.Write([]byte(`{}`))
			case r.Method == http.MethodPost && r.URL.Path == "/api/experimental/session/ses_cancel/wait":
				close(waitStarted)
				<-r.Context().Done()
			case r.Method == http.MethodPost && r.URL.Path == "/api/session/ses_cancel/abort":
				aborted.Store(true)
				w.WriteHeader(http.StatusNoContent)
			default:
				t.Fatalf("unexpected %s %s", r.Method, r.URL.Path)
			}
		}))
		defer srv.Close()

		ctx, cancel := context.WithCancel(t.Context())
		go func() {
			<-waitStarted
			cancel()
		}()

		p := NewProvider(srv.URL, "pw", srv.Client())
		_, err := p.Generate(ctx, provider.OpenCodeRequest{
			Target: provider.OpenCodeTarget{Provider: "openai", Model: "gpt-5"},
			RawMsg: "hi",
		})
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("err = %v, want context.Canceled", err)
		}
		if !aborted.Load() {
			t.Fatal("expected best-effort POST /api/session/{id}/abort on wait cancellation")
		}
	})

	t.Run("maps transport errors to ErrUnavailable", func(t *testing.T) {
		p := NewProvider("http://127.0.0.1:1", "", &http.Client{Transport: rtFunc(func(*http.Request) (*http.Response, error) {
			return nil, errors.New("dial tcp: connection refused")
		})})
		_, err := p.Generate(t.Context(), provider.OpenCodeRequest{
			Target: provider.OpenCodeTarget{Provider: "openai", Model: "gpt-5"},
			RawMsg: "hi",
		})
		if !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("transport err = %v, want ErrUnavailable", err)
		}
	})
}

type rtFunc func(*http.Request) (*http.Response, error)

func (f rtFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func TestOpenCodeDoJSONRejectsOversizedResponse(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte(strings.Repeat("x", maxOpenCodeResponseBytes+10)))
	}))
	defer srv.Close()

	p := NewProvider(srv.URL, "secret123", srv.Client())
	var out map[string]any
	err := p.doJSON(t.Context(), http.MethodGet, "/api/test", nil, &out)
	if !errors.Is(err, model.ErrUnavailable) || !strings.Contains(err.Error(), "exceeds") {
		t.Fatalf("oversized doJSON err = %v, want ErrUnavailable size-limit error", err)
	}
}
