package gemini

import (
	"context"
	"encoding/base64"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/provider"
	"google.golang.org/genai"
)

func TestParseThinkingLevel(t *testing.T) {
	tests := []struct {
		in     string
		want   genai.ThinkingLevel
		wantOK bool
	}{
		{"minimal", genai.ThinkingLevelMinimal, true},
		{"LOW", genai.ThinkingLevelLow, true},
		{"medium", genai.ThinkingLevelMedium, true},
		{"high", genai.ThinkingLevelHigh, true},
		{"xhigh", genai.ThinkingLevelXhigh, true},
		{"", "", false},
		{"unknown", "", false},
	}
	for _, tc := range tests {
		got, ok := parseThinkingLevel(tc.in)
		if ok != tc.wantOK || got != tc.want {
			t.Errorf("parseThinkingLevel(%q) = (%q, %v), want (%q, %v)", tc.in, got, ok, tc.want, tc.wantOK)
		}
	}
}

func TestResolveMIMEType(t *testing.T) {
	if got := resolveMIMEType("image/webp; charset=utf-8", "image", []byte("ignored")); got != "image/webp" {
		t.Fatalf("got %q, want image/webp", got)
	}
	if got := resolveMIMEType("application/octet-stream", "application/pdf", []byte("ignored")); got != "application/pdf" {
		t.Fatalf("got %q, want application/pdf", got)
	}
	pngHeader := []byte{0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A}
	if got := resolveMIMEType("", "image", pngHeader); got != "image/png" {
		t.Fatalf("got %q, want image/png", got)
	}
	if got := resolveMIMEType("image/jpg", "image", []byte("ignored")); got != "image/jpeg" {
		t.Fatalf("got %q, want image/jpeg", got)
	}
	if got := resolveMIMEType("binary/octet-stream", "image", pngHeader); got != "image/png" {
		t.Fatalf("got %q, want image/png", got)
	}
	if got := resolveMIMEType("text/plain", "image", pngHeader); got != "image/png" {
		t.Fatalf("got %q, want image/png", got)
	}
}

func TestBuildContentsDataURL(t *testing.T) {
	pngBytes := []byte{0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A}
	b64 := base64.StdEncoding.EncodeToString(pngBytes)
	spacedB64 := b64[:4] + "\n " + b64[4:]

	p := NewProvider("test-key", nil)
	contents, err := p.buildContents(t.Context(), []model.Message{
		{
			Role: "user",
			Parts: []model.Part{
				{Type: "file", MediaType: "image", URL: "data:image/png;base64," + spacedB64},
				{Type: "file", MediaType: "image", URL: "data:image/jpg;base64," + b64},
				{Type: "text", Text: "compare"},
			},
		},
	})
	if err != nil {
		t.Fatalf("buildContents data url error: %v", err)
	}
	if len(contents) != 1 || len(contents[0].Parts) != 3 {
		t.Fatalf("unexpected contents: %+v", contents)
	}
	if contents[0].Parts[0].InlineData == nil || contents[0].Parts[0].InlineData.MIMEType != "image/png" {
		t.Fatalf("first inline data = %+v, want image/png", contents[0].Parts[0].InlineData)
	}
	if len(contents[0].Parts[0].InlineData.Data) != len(pngBytes) {
		t.Fatalf("decoded len = %d, want %d", len(contents[0].Parts[0].InlineData.Data), len(pngBytes))
	}
	if contents[0].Parts[1].InlineData == nil || contents[0].Parts[1].InlineData.MIMEType != "image/jpeg" {
		t.Fatalf("second inline data = %+v, want image/jpeg", contents[0].Parts[1].InlineData)
	}
}

func TestBuildContentsDownloadsFiles(t *testing.T) {
	pngBytes := []byte{0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "image/png")
		_, _ = w.Write(pngBytes)
	}))
	defer srv.Close()

	p := NewProvider("test-key", srv.Client())
	contents, err := p.buildContents(context.Background(), []model.Message{
		{
			Role: "user",
			Parts: []model.Part{
				{Type: "file", MediaType: "image", URL: srv.URL + "/img.png"},
				{Type: "text", Text: "describe"},
			},
		},
		{
			Role:  "assistant",
			Parts: []model.Part{{Type: "text", Text: "a png"}},
		},
	})
	if err != nil {
		t.Fatalf("buildContents error: %v", err)
	}
	if len(contents) != 2 {
		t.Fatalf("len(contents) = %d, want 2", len(contents))
	}
	if contents[0].Role != "user" || len(contents[0].Parts) != 2 {
		t.Fatalf("unexpected user content: %+v", contents[0])
	}
	if contents[0].Parts[0].InlineData == nil || contents[0].Parts[0].InlineData.MIMEType != "image/png" {
		t.Fatalf("unexpected inline data: %+v", contents[0].Parts[0].InlineData)
	}
	if contents[1].Role != "model" || contents[1].Parts[0].Text != "a png" {
		t.Fatalf("unexpected model content: %+v", contents[1])
	}
}

func TestGenerateRequiresAPIKey(t *testing.T) {
	p := NewProvider("", nil)
	_, err := p.Generate(context.Background(), provider.GenerateRequest{Model: "gemini-4-neon"})
	if err == nil {
		t.Fatal("expected error when API key is missing")
	}
}

func FuzzDecodeDataURL(f *testing.F) {
	seeds := []string{
		"data:image/png;base64,iVBORw0KGgo=",
		"data:text/plain,hello%20world",
		"data:,",
		"not-a-data-url",
		"data:image/jpeg;base64,!!!invalid!!!",
	}
	for _, s := range seeds {
		f.Add(s, "image/png")
	}
	f.Fuzz(func(_ *testing.T, raw, fallbackMIME string) {
		_, _, _ = decodeDataURL(raw, fallbackMIME)
	})
}
