package opencode

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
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
