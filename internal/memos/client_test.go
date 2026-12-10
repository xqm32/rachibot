package memos

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/xqm32/rachibot/internal/model"
)

func TestMemosClient(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if got := r.Header.Get("Authorization"); got != "Bearer tok" {
			t.Fatalf("Authorization = %q, want Bearer tok", got)
		}
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/api/memos":
			_, _ = w.Write([]byte(`{"name":"memos/42"}`))
		case r.Method == http.MethodPatch && r.URL.Path == "/api/memos/42":
			if r.URL.Query().Get("updateMask") != "content" {
				t.Fatalf("unexpected updateMask: %s", r.URL.RawQuery)
			}
			w.WriteHeader(http.StatusOK)
		case r.Method == http.MethodGet && r.URL.Path == "/api/memos/42":
			_, _ = w.Write([]byte(`{"name":"memos/42","content":"done"}`))
		case r.Method == http.MethodPost && r.URL.Path == "/api/memos/42/comments":
			var body struct {
				Content string `json:"content"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			if body.Content != "hi" {
				t.Fatalf("comment content = %q", body.Content)
			}
			w.WriteHeader(http.StatusOK)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	c := NewClient(srv.URL, "tok", srv.Client())
	ctx := context.Background()

	name, err := c.Create(ctx, "少女祈祷中...")
	if err != nil || name != "memos/42" {
		t.Fatalf("Create = (%q, %v)", name, err)
	}
	if got := c.MemoURL(name); got != srv.URL+"/memos/42" {
		t.Fatalf("MemoURL = %q", got)
	}
	if err := c.PatchContent(ctx, name, "done"); err != nil {
		t.Fatalf("PatchContent error: %v", err)
	}
	content, err := c.GetContent(ctx, name)
	if err != nil || content != "done" {
		t.Fatalf("GetContent = (%q, %v)", content, err)
	}
	if err := c.CreateComment(ctx, name, "hi"); err != nil {
		t.Fatalf("CreateComment error: %v", err)
	}
}

func TestMemosDoJSONRejectsOversizedResponse(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte(strings.Repeat("a", maxMemosResponseBytes+10)))
	}))
	defer srv.Close()

	c := NewClient(srv.URL, "tok", srv.Client())
	_, err := c.GetContent(t.Context(), "memos/1")
	if !errors.Is(err, model.ErrUnavailable) || !strings.Contains(err.Error(), "exceeds") {
		t.Fatalf("oversized GetContent err = %v, want ErrUnavailable size-limit error", err)
	}
}

type rtFunc func(*http.Request) (*http.Response, error)

func (f rtFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func TestMemosValidationConfiguredAndErrors(t *testing.T) {
	// Unconfigured client consistently returns ErrNotConfigured across all methods.
	var nilClient *Client
	if nilClient.Configured() {
		t.Fatal("nil client must not report Configured()")
	}
	emptyClient := NewClient("", "", nil)
	if _, err := emptyClient.Create(t.Context(), "x"); !errors.Is(err, ErrNotConfigured) {
		t.Fatalf("Create unconfigured = %v, want ErrNotConfigured", err)
	}
	if err := emptyClient.PatchContent(t.Context(), "memos/1", "x"); !errors.Is(err, ErrNotConfigured) {
		t.Fatalf("PatchContent unconfigured = %v, want ErrNotConfigured", err)
	}
	if _, err := emptyClient.GetContent(t.Context(), "memos/1"); !errors.Is(err, ErrNotConfigured) {
		t.Fatalf("GetContent unconfigured = %v, want ErrNotConfigured", err)
	}
	if err := emptyClient.CreateComment(t.Context(), "memos/1", "x"); !errors.Is(err, ErrNotConfigured) {
		t.Fatalf("CreateComment unconfigured = %v, want ErrNotConfigured", err)
	}

	// Name validation rejects traversal, queries, fragments, extra slashes.
	c := NewClient("https://memos.example", "tok", http.DefaultClient)
	for _, bad := range []string{"", "123", "/memos/123", "memos/", "memos/..", "memos/a..b", "memos/1/2", "memos/1?x=1", "memos/1#frag", "users/1"} {
		if err := c.PatchContent(t.Context(), bad, "hi"); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("PatchContent(%q) = %v, want ErrInvalidInput", bad, err)
		}
		if _, err := c.GetContent(t.Context(), bad); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("GetContent(%q) = %v, want ErrInvalidInput", bad, err)
		}
		if err := c.CreateComment(t.Context(), bad, "hi"); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("CreateComment(%q) = %v, want ErrInvalidInput", bad, err)
		}
	}

	// Create rejects empty out.Name.
	emptyNameSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte(`{"name":""}`))
	}))
	defer emptyNameSrv.Close()
	cEmptyName := NewClient(emptyNameSrv.URL, "tok", emptyNameSrv.Client())
	if _, err := cEmptyName.Create(t.Context(), "hi"); !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("Create empty name err = %v, want ErrUnavailable", err)
	}

	// Transport errors map to ErrUnavailable while preserving context.Canceled.
	cErr := NewClient("https://memos.example", "tok", &http.Client{Transport: rtFunc(func(*http.Request) (*http.Response, error) {
		return nil, errors.New("connection refused")
	})})
	if _, err := cErr.GetContent(t.Context(), "memos/1"); !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("transport err = %v, want ErrUnavailable", err)
	}

	cctx, cancel := context.WithCancel(t.Context())
	cancel()
	cCancel := NewClient("https://memos.example", "tok", &http.Client{Transport: rtFunc(func(r *http.Request) (*http.Response, error) {
		return nil, r.Context().Err()
	})})
	if _, err := cCancel.GetContent(cctx, "memos/1"); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancel err = %v, want context.Canceled", err)
	}
}
