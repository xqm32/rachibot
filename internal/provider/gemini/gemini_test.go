package gemini

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"testing"

	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/netguard"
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
	if got := provider.ResolveMIMEType("image/webp; charset=utf-8", "image", []byte("ignored")); got != "image/webp" {
		t.Fatalf("got %q, want image/webp", got)
	}
	if got := provider.ResolveMIMEType("application/octet-stream", "application/pdf", []byte("ignored")); got != "application/pdf" {
		t.Fatalf("got %q, want application/pdf", got)
	}
	pngHeader := []byte{0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A}
	if got := provider.ResolveMIMEType("", "image", pngHeader); got != "image/png" {
		t.Fatalf("got %q, want image/png", got)
	}
	if got := provider.ResolveMIMEType("image/jpg", "image", []byte("ignored")); got != "image/jpeg" {
		t.Fatalf("got %q, want image/jpeg", got)
	}
	if got := provider.ResolveMIMEType("binary/octet-stream", "image", pngHeader); got != "image/png" {
		t.Fatalf("got %q, want image/png", got)
	}
	if got := provider.ResolveMIMEType("text/plain", "image", pngHeader); got != "image/png" {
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
			Role: model.RoleUser,
			Parts: []model.Part{
				model.FilePart{MediaType: "image", URL: "data:image/png;base64," + spacedB64},
				model.FilePart{MediaType: "image", URL: "data:image/jpg;base64," + b64},
				model.TextPart{Text: "compare"},
				model.InlineFilePart{MediaType: "image/png", Data: pngBytes},
			},
		},
	})
	if err != nil {
		t.Fatalf("buildContents data url error: %v", err)
	}
	if len(contents) != 1 || len(contents[0].Parts) != 4 {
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
			Role: model.RoleUser,
			Parts: []model.Part{
				model.FilePart{MediaType: "image", URL: srv.URL + "/img.png"},
				model.TextPart{Text: "describe"},
			},
		},
		{
			Role:  model.RoleAssistant,
			Parts: []model.Part{model.TextPart{Text: "a png"}},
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
	_, err := p.Generate(context.Background(), provider.GeminiRequest{Target: provider.GeminiTarget{Model: "gemini-4-neon"}})
	if !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("expected model.ErrUnavailable when API key is missing, got %v", err)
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
		if !strings.HasPrefix(strings.ToLower(raw), "data:") {
			return
		}
		_, _, _ = provider.FetchMedia(context.Background(), nil, raw, fallbackMIME, maxDownloadBytes)
	})
}

func TestBuildGenerateConfig(t *testing.T) {
	t.Run("nano banana 3 with image options", func(t *testing.T) {
		cfg := buildGenerateConfig(provider.GeminiRequest{
			Target: provider.GeminiTarget{Model: "gemini-nano-banana-3"},
			Image: &provider.ImageOptions{
				AspectRatio: "16:9",
				ImageSize:   "2k",
				Background:  "transparent",
			},
		})
		if !reflect.DeepEqual(cfg.ResponseModalities, []string{"TEXT", "IMAGE"}) {
			t.Fatalf("ResponseModalities = %v, want [TEXT IMAGE]", cfg.ResponseModalities)
		}
		if cfg.ImageConfig == nil ||
			cfg.ImageConfig.AspectRatio != "16:9" ||
			cfg.ImageConfig.ImageSize != "2K" ||
			cfg.ImageConfig.Background != genai.BackgroundTransparent {
			t.Fatalf("unexpected ImageConfig: %+v", cfg.ImageConfig)
		}
		if len(cfg.Tools) != 0 {
			t.Fatalf("expected no tools by default on nano-banana-3, got %+v", cfg.Tools)
		}
	})

	t.Run("nano banana 3 with search opt-in", func(t *testing.T) {
		cfg := buildGenerateConfig(provider.GeminiRequest{
			Target: provider.GeminiTarget{Model: "gemini-nano-banana-3"},
			Image:  &provider.ImageOptions{Search: true},
		})
		if len(cfg.Tools) != 1 || cfg.Tools[0].GoogleSearch == nil {
			t.Fatalf("expected GoogleSearch tool when opted in, got %+v", cfg.Tools)
		}
	})

	t.Run("nano banana 3 svg task drops search even if opted in", func(t *testing.T) {
		cfg := buildGenerateConfig(provider.GeminiRequest{
			Target: provider.GeminiTarget{Model: "gemini-nano-banana-3"},
			Image:  &provider.ImageOptions{Task: "svg", Search: true},
		})
		if cfg.ImageConfig == nil || cfg.ImageConfig.Task != genai.ImageTaskSvgLayering {
			t.Fatalf("Task = %+v, want SVG_LAYERING", cfg.ImageConfig)
		}
		if len(cfg.Tools) != 0 {
			t.Fatalf("expected no tools when task is specified, got %+v", cfg.Tools)
		}
	})

	t.Run("gemini 2.5 flash image omits search even if opted in", func(t *testing.T) {
		cfg := buildGenerateConfig(provider.GeminiRequest{
			Target: provider.GeminiTarget{Model: "gemini-2.5-flash-image"},
			Image:  &provider.ImageOptions{Search: true},
		})
		if !reflect.DeepEqual(cfg.ResponseModalities, []string{"TEXT", "IMAGE"}) {
			t.Fatalf("ResponseModalities = %v", cfg.ResponseModalities)
		}
		if len(cfg.Tools) != 0 {
			t.Fatalf("expected no tools on gemini-2.5-flash-image, got %+v", cfg.Tools)
		}
	})

	t.Run("standard text model preserves all 3 tools", func(t *testing.T) {
		cfg := buildGenerateConfig(provider.GeminiRequest{Target: provider.GeminiTarget{Model: "gemini-2.5-pro"}})
		if len(cfg.ResponseModalities) != 0 {
			t.Fatalf("unexpected ResponseModalities on text model: %v", cfg.ResponseModalities)
		}
		if len(cfg.Tools) != 3 || cfg.Tools[0].GoogleSearch == nil || cfg.Tools[1].URLContext == nil || cfg.Tools[2].CodeExecution == nil {
			t.Fatalf("expected GoogleSearch+URLContext+CodeExecution, got %+v", cfg.Tools)
		}
	})
}

func TestGenerateNanoBananaImageRoundTrip(t *testing.T) {
	pngBytes, _ := base64.StdEncoding.DecodeString("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
	var gotPath string
	var gotBody map[string]any

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotPath = r.URL.Path
		if err := json.NewDecoder(r.Body).Decode(&gotBody); err != nil {
			t.Fatalf("decode request body: %v", err)
		}
		w.Header().Set("Content-Type", "application/json")
		resp := map[string]any{
			"modelVersion": "gemini-nano-banana-3",
			"candidates": []map[string]any{
				{
					"finishReason": "STOP",
					"content": map[string]any{
						"role": "model",
						"parts": []map[string]any{
							{"thought": true, "text": "planning layout"},
							{"text": "Here is your image."},
							{"inlineData": map[string]any{
								"mimeType": "image/x-png",
								"data":     base64.StdEncoding.EncodeToString(pngBytes),
							}},
						},
					},
				},
			},
		}
		_ = json.NewEncoder(w).Encode(resp)
	}))
	defer srv.Close()

	httpClient := srv.Client()
	// Route Google genai SDK requests to httptest server via HTTPOptions in test client?
	// Direct NewClient with BaseURL via RoundTripper rewrite:
	origTransport := httpClient.Transport
	httpClient.Transport = roundTripperFunc(func(req *http.Request) (*http.Response, error) {
		clone := req.Clone(req.Context())
		clone.URL.Scheme = "http"
		clone.URL.Host = srv.Listener.Addr().String()
		return origTransport.RoundTrip(clone)
	})

	p := NewProvider("test-key", httpClient)
	res, err := p.Generate(t.Context(), provider.GeminiRequest{
		Target: provider.GeminiTarget{Model: "gemini-nano-banana-3"},
		Image: &provider.ImageOptions{
			AspectRatio: "16:9",
			ImageSize:   "2K",
			Background:  "transparent",
		},
		Messages: []model.Message{
			{Role: model.RoleUser, Parts: []model.Part{model.TextPart{Text: "draw a banana"}}},
		},
	})
	if err != nil {
		t.Fatalf("Generate error: %v", err)
	}
	if res.Text != "Here is your image." {
		t.Fatalf("Text = %q, want %q", res.Text, "Here is your image.")
	}
	if len(res.Images) != 1 || res.Images[0].MediaType != "image/png" || len(res.Images[0].Data) != len(pngBytes) {
		t.Fatalf("unexpected Images: %+v", res.Images)
	}

	if !strings.HasPrefix(gotPath, "/v1beta/models/gemini-nano-banana-3:") {
		t.Fatalf("request path = %q, want /v1beta/models/gemini-nano-banana-3:...", gotPath)
	}
	genCfg, _ := gotBody["generationConfig"].(map[string]any)
	if genCfg == nil {
		t.Fatalf("missing generationConfig in request: %+v", gotBody)
	}
	if !reflect.DeepEqual(genCfg["responseModalities"], []any{"TEXT", "IMAGE"}) {
		t.Fatalf("responseModalities = %v", genCfg["responseModalities"])
	}
	imgCfg, _ := genCfg["imageConfig"].(map[string]any)
	if imgCfg == nil || imgCfg["aspectRatio"] != "16:9" || imgCfg["imageSize"] != "2K" || imgCfg["background"] != "TRANSPARENT" {
		t.Fatalf("unexpected imageConfig: %+v", imgCfg)
	}
	if tools, exists := gotBody["tools"]; exists && len(tools.([]any)) > 0 {
		t.Fatalf("expected no tools by default on image generation, got %+v", tools)
	}
}

type roundTripperFunc func(*http.Request) (*http.Response, error)

func (f roundTripperFunc) RoundTrip(r *http.Request) (*http.Response, error) {
	return f(r)
}

func TestNormalizeGeminiError(t *testing.T) {
	raw := genai.APIError{
		Code:    429,
		Message: `{"error":{"message":"quota exceeded"}}`,
		Status:  "RESOURCE_EXHAUSTED",
	}
	err := normalizeGeminiError(raw)
	if !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("expected ErrUnavailable, got: %v", err)
	}
	if cause, ok := errors.AsType[genai.APIError](err); !ok || cause.Code != 429 {
		t.Fatalf("expected underlying genai.APIError cause, got (%+v, %v)", cause, ok)
	}
	if err.Error() != "quota exceeded" {
		t.Fatalf("Error() = %q, want %q", err.Error(), "quota exceeded")
	}
}

func TestExtractCandidateOutput(t *testing.T) {
	cropPNG := []byte("crop-png")
	genPNG := []byte("gen-png")

	t.Run("text model ignores intermediate code execution crop when text present", func(t *testing.T) {
		resp := &genai.GenerateContentResponse{
			Candidates: []*genai.Candidate{{
				Content: &genai.Content{
					Parts: []*genai.Part{
						{Text: "hidden thought", Thought: true},
						{ExecutableCode: &genai.ExecutableCode{Code: "img.crop(...)"}},
						{InlineData: &genai.Blob{MIMEType: "image/png", Data: cropPNG}},
						{CodeExecutionResult: &genai.CodeExecutionResult{Outcome: genai.OutcomeOK}},
						{Text: "图中左下角是一个二维码。"},
					},
				},
			}},
		}
		text, imgs := extractCandidateOutput(resp, false)
		if text != "图中左下角是一个二维码。" {
			t.Fatalf("text = %q, want answer without thoughts", text)
		}
		if len(imgs) != 0 {
			t.Fatalf("expected 0 images for text model answer, got %d", len(imgs))
		}
	})

	t.Run("text model keeps inline image when no text was produced", func(t *testing.T) {
		resp := &genai.GenerateContentResponse{
			Candidates: []*genai.Candidate{{
				Content: &genai.Content{
					Parts: []*genai.Part{
						{InlineData: &genai.Blob{MIMEType: "image/png", Data: cropPNG}},
					},
				},
			}},
		}
		text, imgs := extractCandidateOutput(resp, false)
		if text != "" || len(imgs) != 1 || string(imgs[0].Data) != string(cropPNG) {
			t.Fatalf("got (text=%q, imgs=%+v)", text, imgs)
		}
	})

	t.Run("native image model returns both text and generated images", func(t *testing.T) {
		resp := &genai.GenerateContentResponse{
			Candidates: []*genai.Candidate{{
				Content: &genai.Content{
					Parts: []*genai.Part{
						{Text: "Here is your generated image."},
						{InlineData: &genai.Blob{MIMEType: "image/x-png", Data: genPNG}},
					},
				},
			}},
		}
		text, imgs := extractCandidateOutput(resp, true)
		if text != "Here is your generated image." {
			t.Fatalf("text = %q", text)
		}
		if len(imgs) != 1 || imgs[0].MediaType != "image/png" || string(imgs[0].Data) != string(genPNG) {
			t.Fatalf("unexpected image output: %+v", imgs)
		}
	})
}

func TestDownloadURLTransportErrorClassification(t *testing.T) {
	ctx := t.Context()

	t.Run("preserves context cancellation", func(t *testing.T) {
		cctx, cancel := context.WithCancel(ctx)
		cancel()
		p := NewProvider("k", &http.Client{Transport: roundTripperFunc(func(r *http.Request) (*http.Response, error) {
			return nil, r.Context().Err()
		})})
		_, _, err := p.loadFile(cctx, "https://example.com/a.png", "image/png", maxDownloadBytes)
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("err = %v, want context.Canceled", err)
		}
	})

	t.Run("classifies SSRF and invalid URL as ErrInvalidInput", func(t *testing.T) {
		p := NewProvider("k", &http.Client{Transport: roundTripperFunc(func(*http.Request) (*http.Response, error) {
			return nil, netguard.ErrSSRFBlocked
		})})
		_, _, err := p.loadFile(ctx, "https://127.0.0.1/secret", "image/png", maxDownloadBytes)
		if !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("SSRF err = %v, want ErrInvalidInput", err)
		}
		_, _, badURLErr := p.loadFile(ctx, "://bad-url", "image/png", maxDownloadBytes)
		if !errors.Is(badURLErr, model.ErrInvalidInput) {
			t.Fatalf("bad URL err = %v, want ErrInvalidInput", badURLErr)
		}
	})

	t.Run("classifies generic transport failure as ErrUnavailable", func(t *testing.T) {
		p := NewProvider("k", &http.Client{Transport: roundTripperFunc(func(*http.Request) (*http.Response, error) {
			return nil, errors.New("connection refused")
		})})
		_, _, err := p.loadFile(ctx, "https://example.com/a.png", "image/png", maxDownloadBytes)
		if !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("transport err = %v, want ErrUnavailable", err)
		}
	})
}

func TestGeminiAggregateMediaCapAndResponseGuards(t *testing.T) {
	t.Run("enforces aggregate 25 MiB cap across multiple attachments", func(t *testing.T) {
		p := NewProvider("k", nil)
		chunk := make([]byte, 15<<20)
		_, err := p.buildContents(t.Context(), []model.Message{
			{
				Role: model.RoleUser,
				Parts: []model.Part{
					model.InlineFilePart{MediaType: "image/png", Data: chunk},
					model.InlineFilePart{MediaType: "image/png", Data: chunk},
				},
			},
		})
		if !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("aggregate cap err = %v, want ErrInvalidInput", err)
		}
	})

	t.Run("no candidates without BlockReason returns ErrUnavailable", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"candidates":[]}`))
		}))
		defer srv.Close()

		httpClient := srv.Client()
		orig := httpClient.Transport
		httpClient.Transport = roundTripperFunc(func(req *http.Request) (*http.Response, error) {
			clone := req.Clone(req.Context())
			clone.URL.Scheme = "http"
			clone.URL.Host = srv.Listener.Addr().String()
			return orig.RoundTrip(clone)
		})

		p := NewProvider("k", httpClient)
		_, err := p.Generate(t.Context(), provider.GeminiRequest{
			Target:   provider.GeminiTarget{Model: "gemini-2.5-flash"},
			Messages: []model.Message{{Role: model.RoleUser, Parts: []model.Part{model.TextPart{Text: "hi"}}}},
		})
		if !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("empty candidates err = %v, want ErrUnavailable", err)
		}
	})

	t.Run("safety FinishReason maps to ErrUnprocessable and UsageMetadata populates Usage", func(t *testing.T) {
		var mode string
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			if mode == "safety" {
				_, _ = w.Write([]byte(`{"candidates":[{"finishReason":"SAFETY"}]}`))
				return
			}
			_, _ = w.Write([]byte(`{
				"modelVersion":"gemini-2.5-flash",
				"candidates":[{"finishReason":"STOP","content":{"role":"model","parts":[{"text":"ok"}]}}],
				"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":7,"thoughtsTokenCount":3,"totalTokenCount":21}
			}`))
		}))
		defer srv.Close()

		httpClient := srv.Client()
		orig := httpClient.Transport
		httpClient.Transport = roundTripperFunc(func(req *http.Request) (*http.Response, error) {
			clone := req.Clone(req.Context())
			clone.URL.Scheme = "http"
			clone.URL.Host = srv.Listener.Addr().String()
			return orig.RoundTrip(clone)
		})

		p := NewProvider("k", httpClient)
		mode = "safety"
		_, err := p.Generate(t.Context(), provider.GeminiRequest{
			Target:   provider.GeminiTarget{Model: "gemini-2.5-flash"},
			Messages: []model.Message{{Role: model.RoleUser, Parts: []model.Part{model.TextPart{Text: "hi"}}}},
		})
		if !errors.Is(err, model.ErrUnprocessable) {
			t.Fatalf("safety err = %v, want ErrUnprocessable", err)
		}

		mode = "ok"
		res, err := p.Generate(t.Context(), provider.GeminiRequest{
			Target:   provider.GeminiTarget{Model: "gemini-2.5-flash"},
			Messages: []model.Message{{Role: model.RoleUser, Parts: []model.Part{model.TextPart{Text: "hi"}}}},
		})
		if err != nil {
			t.Fatalf("Generate ok error: %v", err)
		}
		if res.Usage.InputTokens != 11 || res.Usage.OutputTokens != 7 || res.Usage.ReasoningTokens != 3 || res.Usage.TotalTokens != 21 {
			t.Fatalf("unexpected Usage: %+v", res.Usage)
		}
	})

	t.Run("transport error normalizes to ErrUnavailable", func(t *testing.T) {
		err := normalizeGeminiError(errors.New("dial tcp: connection refused"))
		if !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("normalizeGeminiError = %v, want ErrUnavailable", err)
		}
	})
}
