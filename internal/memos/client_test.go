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
