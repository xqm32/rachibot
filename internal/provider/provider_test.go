package provider

import (
	"encoding/base64"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"testing"

	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/netguard"
)

func TestParseTarget(t *testing.T) {
	tests := []struct {
		raw  string
		want Target
	}{
		{
			raw:  "gemini/gemini-4-neon$xhigh",
			want: GeminiTarget{Raw: "gemini/gemini-4-neon$xhigh", Model: "gemini-4-neon", Variant: "xhigh"},
		},
		{
			raw:  "gemini/gemini-2.5-pro",
			want: GeminiTarget{Raw: "gemini/gemini-2.5-pro", Model: "gemini-2.5-pro"},
		},
		{
			raw:  "opencode/anthropic/claude-sonnet-4$high",
			want: OpenCodeTarget{Raw: "opencode/anthropic/claude-sonnet-4$high", Provider: "anthropic", Model: "claude-sonnet-4", Variant: "high"},
		},
		{
			raw:  "opencode/openrouter/openai/gpt-5$xhigh",
			want: OpenCodeTarget{Raw: "opencode/openrouter/openai/gpt-5$xhigh", Provider: "openrouter", Model: "openai/gpt-5", Variant: "xhigh"},
		},
		{
			raw:  "opencode/openrouter/openai/gpt-5",
			want: OpenCodeTarget{Raw: "opencode/openrouter/openai/gpt-5", Provider: "openrouter", Model: "openai/gpt-5"},
		},
		{
			raw:  "opencode/openrouter/openai/gpt-5/high",
			want: OpenCodeTarget{Raw: "opencode/openrouter/openai/gpt-5/high", Provider: "openrouter", Model: "openai/gpt-5/high"},
		},
		{
			raw:  "opencode/anthropic/claude-sonnet-4/minimal",
			want: OpenCodeTarget{Raw: "opencode/anthropic/claude-sonnet-4/minimal", Provider: "anthropic", Model: "claude-sonnet-4", Variant: "minimal"},
		},
		{
			raw:  "opencode/anthropic/claude-sonnet-4/low",
			want: OpenCodeTarget{Raw: "opencode/anthropic/claude-sonnet-4/low", Provider: "anthropic", Model: "claude-sonnet-4", Variant: "low"},
		},
		{
			raw:  "opencode/anthropic/claude-sonnet-4/medium",
			want: OpenCodeTarget{Raw: "opencode/anthropic/claude-sonnet-4/medium", Provider: "anthropic", Model: "claude-sonnet-4", Variant: "medium"},
		},
		{
			raw:  "opencode/anthropic/claude-sonnet-4/high",
			want: OpenCodeTarget{Raw: "opencode/anthropic/claude-sonnet-4/high", Provider: "anthropic", Model: "claude-sonnet-4", Variant: "high"},
		},
		{
			raw:  "opencode/anthropic/claude-sonnet-4/xhigh",
			want: OpenCodeTarget{Raw: "opencode/anthropic/claude-sonnet-4/xhigh", Provider: "anthropic", Model: "claude-sonnet-4", Variant: "xhigh"},
		},
		{
			raw:  "opencode/anthropic/claude-sonnet-4/none",
			want: OpenCodeTarget{Raw: "opencode/anthropic/claude-sonnet-4/none", Provider: "anthropic", Model: "claude-sonnet-4", Variant: "none"},
		},
		{
			raw:  "opencode/anthropic/claude-sonnet-4/max",
			want: OpenCodeTarget{Raw: "opencode/anthropic/claude-sonnet-4/max", Provider: "anthropic", Model: "claude-sonnet-4", Variant: "max"},
		},
		{
			raw:  "opencode/openai/gpt-5",
			want: OpenCodeTarget{Raw: "opencode/openai/gpt-5", Provider: "openai", Model: "gpt-5"},
		},
		{
			raw:  "agent/anthropic/claude-opus-4@anthropic$high",
			want: OpenRouterTarget{Raw: "agent/anthropic/claude-opus-4@anthropic$high", Model: "anthropic/claude-opus-4", Provider: "anthropic", Variant: "high", AgentMode: true},
		},
		{
			raw:  "jev/openai/gpt-5",
			want: JevTarget{Raw: "jev/openai/gpt-5", Model: "openai/gpt-5"},
		},
		{
			raw:  "google/gemini-2.5-pro@google-ai-studio$medium",
			want: OpenRouterTarget{Raw: "google/gemini-2.5-pro@google-ai-studio$medium", Model: "google/gemini-2.5-pro", Provider: "google-ai-studio", Variant: "medium"},
		},
		{
			raw:  "deepseek/deepseek-r1$high",
			want: OpenRouterTarget{Raw: "deepseek/deepseek-r1$high", Model: "deepseek/deepseek-r1", Variant: "high"},
		},
	}

	for _, tc := range tests {
		t.Run(tc.raw, func(t *testing.T) {
			got, err := ParseTarget(tc.raw)
			if err != nil {
				t.Fatalf("ParseTarget(%q) unexpected error: %v", tc.raw, err)
			}
			if !reflect.DeepEqual(got, tc.want) {
				t.Fatalf("ParseTarget(%q) = %#v, want %#v", tc.raw, got, tc.want)
			}
			if got.Backend() != tc.want.Backend() || got.ModelID() != tc.want.ModelID() || got.RawSpec() != tc.want.RawSpec() {
				t.Fatalf("Target accessors mismatch: %#v", got)
			}
		})
	}

	for _, invalid := range []string{
		"", "   ", "/",
		"gemini/", "gemini/a/", "gemini//a",
		"agent/", "agent/a/", "agent/a//b",
		"jev/", "jev/a/", "jev/a//b",
		"opencode/anthropic", "opencode/anthropic/", "opencode//gpt-5", "opencode/a/b/",
		"openai//gpt-5", "openai/",
	} {
		if _, err := ParseTarget(invalid); err == nil {
			t.Fatalf("expected error for invalid target %q", invalid)
		}
	}
}

func TestUsageHelpers(t *testing.T) {
	var zero Usage
	if !zero.IsZero() {
		t.Fatal("zero Usage must report IsZero() == true")
	}
	if m := zero.ToMap(); len(m) != 0 {
		t.Fatalf("zero Usage.ToMap() = %v, want empty map", m)
	}

	c1 := 0.25
	c2 := 0.75
	u1 := Usage{InputTokens: 10, OutputTokens: 5, ReasoningTokens: 2, TotalTokens: 17, Cost: &c1}
	u2 := Usage{InputTokens: 20, OutputTokens: 15, Cost: &c2}

	sum := u1.Add(u2)
	if sum.InputTokens != 30 || sum.OutputTokens != 20 || sum.ReasoningTokens != 2 || sum.TotalTokens != 52 {
		t.Fatalf("sum = %+v", sum)
	}
	if sum.Cost == nil || *sum.Cost != 1.0 {
		t.Fatalf("sum.Cost = %v, want 1.0", sum.Cost)
	}
	// Mutating sum.Cost must not affect u1.Cost.
	*sum.Cost = 99
	if *u1.Cost != 0.25 {
		t.Fatal("Usage.Add aliased Cost pointer")
	}

	m := u1.ToMap()
	if m["prompt_tokens"] != int64(10) || m["completion_tokens"] != int64(5) ||
		m["total_tokens"] != int64(17) || m["reasoning_tokens"] != int64(2) || m["cost"] != 0.25 {
		t.Fatalf("ToMap() = %v", m)
	}
}

type rtFunc func(*http.Request) (*http.Response, error)

func (f rtFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

type errReader struct{ err error }

func (e errReader) Read([]byte) (int, error) { return 0, e.err }
func (e errReader) Close() error             { return nil }

func TestFetchMedia(t *testing.T) {
	pngBytes := []byte{0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A}

	t.Run("data URL sniffed when octet-stream", func(t *testing.T) {
		raw := "data:application/octet-stream;base64," + base64.StdEncoding.EncodeToString(pngBytes)
		got, mimeType, err := FetchMedia(t.Context(), nil, raw, "", 1024)
		if err != nil {
			t.Fatalf("FetchMedia data URL error: %v", err)
		}
		if mimeType != "image/png" || string(got) != string(pngBytes) {
			t.Fatalf("got (%x, %q)", got, mimeType)
		}
	})

	t.Run("http response octet-stream uses DetectContentType", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			w.Header().Set("Content-Type", "application/octet-stream")
			_, _ = w.Write(pngBytes)
		}))
		defer srv.Close()

		got, mimeType, err := FetchMedia(t.Context(), srv.Client(), srv.URL+"/blob", "", 1024)
		if err != nil || mimeType != "image/png" || len(got) != len(pngBytes) {
			t.Fatalf("FetchMedia = (%d bytes, %q, %v)", len(got), mimeType, err)
		}
	})

	t.Run("classifies io.ReadAll transport and SSRF errors", func(t *testing.T) {
		readFailClient := &http.Client{Transport: rtFunc(func(*http.Request) (*http.Response, error) {
			return &http.Response{
				StatusCode: http.StatusOK,
				Header:     make(http.Header),
				Body:       errReader{err: errors.New("stream reset")},
			}, nil
		})}
		if _, _, err := FetchMedia(t.Context(), readFailClient, "https://example.com/a.bin", "", 1024); !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("read err = %v, want ErrUnavailable", err)
		}

		ssrfReadClient := &http.Client{Transport: rtFunc(func(*http.Request) (*http.Response, error) {
			return &http.Response{
				StatusCode: http.StatusOK,
				Header:     make(http.Header),
				Body:       errReader{err: netguard.ErrSSRFBlocked},
			}, nil
		})}
		if _, _, err := FetchMedia(t.Context(), ssrfReadClient, "https://example.com/a.bin", "", 1024); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("ssrf read err = %v, want ErrInvalidInput", err)
		}

		oversizeClient := &http.Client{Transport: rtFunc(func(*http.Request) (*http.Response, error) {
			return &http.Response{
				StatusCode: http.StatusOK,
				Header:     make(http.Header),
				Body:       io.NopCloser(strings.NewReader("0123456789")),
			}, nil
		})}
		if _, _, err := FetchMedia(t.Context(), oversizeClient, "https://example.com/big.bin", "", 5); !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("oversize err = %v, want ErrInvalidInput", err)
		}
	})
}

func TestIsGeminiImageModel(t *testing.T) {
	tests := []struct {
		model string
		want  bool
	}{
		{"gemini-nano-banana-3", true},
		{"gemini-nano-banana-2.1", true},
		{"nano-banana-pro-preview", true},
		{"gemini-3-pro-image-preview", true},
		{"gemini-3.1-flash-image", true},
		{"gemini-2.5-flash-image", true},
		{"  Nano-Banana-3  ", true},
		{"gemini-2.5-pro", false},
		{"gemini-3-flash-preview", false},
		{"", false},
	}
	for _, tc := range tests {
		if got := IsGeminiImageModel(tc.model); got != tc.want {
			t.Errorf("IsGeminiImageModel(%q) = %v, want %v", tc.model, got, tc.want)
		}
	}
}

func TestImageOptionsIsZero(t *testing.T) {
	var zero ImageOptions
	if !zero.IsZero() {
		t.Fatal("zero ImageOptions must report IsZero() == true")
	}
	nonZero := []ImageOptions{
		{AspectRatio: "16:9"},
		{ImageSize: "2K"},
		{Background: "transparent"},
		{Task: "svg"},
		{Search: true},
	}
	for _, opts := range nonZero {
		if opts.IsZero() {
			t.Fatalf("non-zero ImageOptions %+v reported IsZero() == true", opts)
		}
	}
}
