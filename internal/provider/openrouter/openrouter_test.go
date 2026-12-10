package openrouter

import (
	"context"
	"encoding/base64"
	"errors"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/OpenRouterTeam/go-sdk/models/components"
	"github.com/OpenRouterTeam/go-sdk/models/sdkerrors"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/netguard"
	"github.com/xqm32/rachibot/internal/provider"
	"go.opentelemetry.io/otel"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
)

func TestToSDKMessage(t *testing.T) {
	userMsg := toSDKMessage(model.Message{
		Role: model.RoleUser,
		Parts: []model.Part{
			model.TextPart{Text: "read this"},
			model.FilePart{MediaType: "application/pdf", URL: "https://arxiv.org/pdf/2401.00001"},
			model.FilePart{MediaType: "image", URL: "https://example.com/a.png"},
			model.InlineFilePart{MediaType: "image/png", Data: []byte("png")},
		},
	})
	if userMsg.ChatUserMessage == nil {
		t.Fatalf("expected ChatUserMessage, got %+v", userMsg)
	}
	items := userMsg.ChatUserMessage.Content.ArrayOfChatContentItems
	if len(items) != 4 {
		t.Fatalf("len(items) = %d, want 4", len(items))
	}
	if items[0].ChatContentText == nil || items[0].ChatContentText.Text != "read this" {
		t.Fatalf("unexpected text item: %+v", items[0])
	}
	if items[1].ChatContentFile == nil || items[1].ChatContentFile.File.Filename == nil || *items[1].ChatContentFile.File.Filename != "2401.00001" {
		t.Fatalf("unexpected file item: %+v", items[1])
	}
	if items[2].ChatContentImage == nil || items[2].ChatContentImage.ImageURL.URL != "https://example.com/a.png" {
		t.Fatalf("unexpected image item: %+v", items[2])
	}
	if items[3].ChatContentImage == nil || items[3].ChatContentImage.ImageURL.URL != "data:image/png;base64,cG5n" {
		t.Fatalf("unexpected inline image item: %+v", items[3])
	}

	astMsg := toSDKMessage(model.Message{
		Role:  model.RoleAssistant,
		Parts: []model.Part{model.TextPart{Text: "ok"}},
	})
	if astMsg.ChatAssistantMessage == nil {
		t.Fatalf("expected ChatAssistantMessage, got %+v", astMsg)
	}
	if got := extractAssistantText(astMsg.ChatAssistantMessage.Content); got != "ok" {
		t.Fatalf("extractAssistantText = %q, want %q", got, "ok")
	}
}

func TestResolveImageURL(t *testing.T) {
	p := NewProvider("test", nil)

	payload := []byte("hello-png")
	dataURL := "data:image/webp;base64," + base64.StdEncoding.EncodeToString(payload)
	img, err := p.resolveImageURL(context.Background(), dataURL)
	if err != nil {
		t.Fatalf("data URL error: %v", err)
	}
	if img.MediaType != "image/webp" || string(img.Data) != string(payload) {
		t.Fatalf("unexpected data URL result: %+v", img)
	}

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "image/jpeg")
		_, _ = w.Write([]byte("jpeg-bytes"))
	}))
	defer srv.Close()

	p.httpClient = srv.Client()
	img2, err := p.resolveImageURL(context.Background(), srv.URL+"/out.jpg")
	if err != nil {
		t.Fatalf("http URL error: %v", err)
	}
	if img2.MediaType != "image/jpeg" || string(img2.Data) != "jpeg-bytes" {
		t.Fatalf("unexpected http URL result: %+v", img2)
	}

	// Parameterized data: URL MIME normalization and size cap
	jpgDataURL := "data:image/jpg;charset=utf-8;base64," + base64.StdEncoding.EncodeToString(payload)
	img3, err := p.resolveImageURL(context.Background(), jpgDataURL)
	if err != nil || img3.MediaType != "image/jpeg" || string(img3.Data) != string(payload) {
		t.Fatalf("normalized data URL = (%+v, %v)", img3, err)
	}

	oversized := "data:image/png;base64," + base64.StdEncoding.EncodeToString(make([]byte, maxImageDownloadBytes+10))
	if _, err := p.resolveImageURL(context.Background(), oversized); err == nil {
		t.Fatal("expected error for oversized data URL")
	}

	// WithDownloadHTTPClient isolates image downloads from API httpClient
	usedDownload := false
	dlSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		usedDownload = true
		w.Header().Set("Content-Type", "image/x-png")
		_, _ = w.Write([]byte("dl-bytes"))
	}))
	defer dlSrv.Close()

	p.WithDownloadHTTPClient(dlSrv.Client())
	img4, err := p.resolveImageURL(context.Background(), dlSrv.URL+"/pic.png")
	if err != nil || !usedDownload || img4.MediaType != "image/png" || string(img4.Data) != "dl-bytes" {
		t.Fatalf("download client result = (%+v, used=%v, err=%v)", img4, usedDownload, err)
	}
}

func TestExtractAssistantTextArray(t *testing.T) {
	c := components.CreateChatAssistantMessageContentArrayOfChatContentItems([]components.ChatContentItems{
		components.CreateChatContentItemsText(components.ChatContentText{
			Type: components.ChatContentTextTypeText,
			Text: "hello ",
		}),
		components.CreateChatContentItemsText(components.ChatContentText{
			Type: components.ChatContentTextTypeText,
			Text: "world",
		}),
	})
	m := components.ChatAssistantMessage{}
	m.Content.Set(&c)
	if got := extractAssistantText(m.Content); got != "hello world" {
		t.Fatalf("got %q, want %q", got, "hello world")
	}
}

func TestNormalizeOpenRouterError(t *testing.T) {
	raw := sdkerrors.NewAPIError(
		"API error occurred",
		429,
		`{"error":{"message":"Provider returned error","metadata":{"raw":"{\"error\":{\"message\":\"rate limited\"}}"}}}`,
		nil,
	)
	err := normalizeError(raw)
	if !errors.Is(err, model.ErrUnavailable) || !errors.Is(err, raw) {
		t.Fatalf("unexpected error chain: %v", err)
	}
	if err.Error() != "rate limited" {
		t.Fatalf("Error() = %q, want %q", err.Error(), "rate limited")
	}
}

func TestToSDKMessageNormalizesFilePartPDFMIME(t *testing.T) {
	msg := toSDKMessage(model.Message{
		Role: model.RoleUser,
		Parts: []model.Part{
			model.FilePart{MediaType: "Application/PDF; charset=utf-8", URL: "https://example.com/paper.pdf"},
		},
	})
	if msg.ChatUserMessage == nil || msg.ChatUserMessage.Content.ArrayOfChatContentItems == nil {
		t.Fatalf("expected user content array, got %+v", msg)
	}
	items := msg.ChatUserMessage.Content.ArrayOfChatContentItems
	if len(items) != 1 || items[0].ChatContentFile == nil {
		t.Fatalf("expected FilePart with Application/PDF; charset=utf-8 to dispatch as ChatContentFile, got %+v", items)
	}
}

type rtFunc func(*http.Request) (*http.Response, error)

func (f rtFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func TestResolveImageURLTransportErrorClassification(t *testing.T) {
	ctx := t.Context()

	cctx, cancel := context.WithCancel(ctx)
	cancel()
	pCancel := NewProvider("k", &http.Client{Transport: rtFunc(func(r *http.Request) (*http.Response, error) {
		return nil, r.Context().Err()
	})})
	if _, err := pCancel.resolveImageURL(cctx, "https://example.com/img.png"); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancel err = %v, want context.Canceled", err)
	}

	pSSRF := NewProvider("k", &http.Client{Transport: rtFunc(func(*http.Request) (*http.Response, error) {
		return nil, netguard.ErrSSRFBlocked
	})})
	if _, err := pSSRF.resolveImageURL(ctx, "https://127.0.0.1/img.png"); !errors.Is(err, model.ErrInvalidInput) {
		t.Fatalf("SSRF err = %v, want ErrInvalidInput", err)
	}
	if _, err := pSSRF.resolveImageURL(ctx, "://bad-url"); !errors.Is(err, model.ErrInvalidInput) {
		t.Fatalf("invalid URL err = %v, want ErrInvalidInput", err)
	}

	pDown := NewProvider("k", &http.Client{Transport: rtFunc(func(*http.Request) (*http.Response, error) {
		return nil, errors.New("dial tcp: connection refused")
	})})
	if _, err := pDown.resolveImageURL(ctx, "https://example.com/img.png"); !errors.Is(err, model.ErrUnavailable) {
		t.Fatalf("transport err = %v, want ErrUnavailable", err)
	}
}

func TestOpenRouterGenerateEdgeCasesReasoningSpanAndDecideYAML(t *testing.T) {
	t.Run("empty choices and raw network errors return ErrUnavailable", func(t *testing.T) {
		if err := normalizeError(errors.New("dial tcp: reset")); !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("normalizeError = %v, want ErrUnavailable", err)
		}

		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"id":"c1","model":"openai/gpt-5","created":1,"object":"chat.completion","choices":[]}`))
		}))
		defer srv.Close()

		hc := srv.Client()
		orig := hc.Transport
		hc.Transport = rtFunc(func(r *http.Request) (*http.Response, error) {
			clone := r.Clone(r.Context())
			clone.URL.Scheme = "http"
			clone.URL.Host = srv.Listener.Addr().String()
			return orig.RoundTrip(clone)
		})
		p := NewProvider("test-key", hc)
		_, err := p.Generate(t.Context(), provider.OpenRouterRequest{
			Target:   provider.OpenRouterTarget{Model: "openai/gpt-5"},
			Messages: []model.Message{{Role: model.RoleUser, Parts: []model.Part{model.TextPart{Text: "hi"}}}},
		})
		if !errors.Is(err, model.ErrUnavailable) {
			t.Fatalf("empty choices err = %v, want ErrUnavailable", err)
		}
	})

	t.Run("records reasoning_tokens on span and Usage", func(t *testing.T) {
		exp := tracetest.NewInMemoryExporter()
		tp := sdktrace.NewTracerProvider(sdktrace.WithSyncer(exp))
		prevTP := otel.GetTracerProvider()
		otel.SetTracerProvider(tp)
		defer func() {
			otel.SetTracerProvider(prevTP)
			_ = tp.Shutdown(context.Background())
		}()

		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{
				"id":"c2",
				"model":"openai/o3",
				"created":1,
				"object":"chat.completion",
				"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"42"}}],
				"usage":{"prompt_tokens":10,"completion_tokens":20,"total_tokens":30,"cost":0.05,"completion_tokens_details":{"reasoning_tokens":12}}
			}`))
		}))
		defer srv.Close()

		hc := srv.Client()
		orig := hc.Transport
		hc.Transport = rtFunc(func(r *http.Request) (*http.Response, error) {
			clone := r.Clone(r.Context())
			clone.URL.Scheme = "http"
			clone.URL.Host = srv.Listener.Addr().String()
			return orig.RoundTrip(clone)
		})
		p := NewProvider("test-key", hc)
		res, err := p.Generate(t.Context(), provider.OpenRouterRequest{
			Target:   provider.OpenRouterTarget{Model: "openai/o3"},
			Messages: []model.Message{{Role: model.RoleUser, Parts: []model.Part{model.TextPart{Text: "hi"}}}},
		})
		if err != nil {
			t.Fatalf("Generate error: %v", err)
		}
		if res.Usage.ReasoningTokens != 12 || res.Usage.Cost == nil || *res.Usage.Cost != 0.05 {
			t.Fatalf("unexpected Usage: %+v", res.Usage)
		}
		var foundReasoning bool
		for _, sp := range exp.GetSpans() {
			for _, attr := range sp.Attributes {
				if attr.Key == "gen_ai.usage.reasoning_tokens" && attr.Value.AsInt64() == 12 {
					foundReasoning = true
				}
			}
		}
		if !foundReasoning {
			t.Fatal("missing gen_ai.usage.reasoning_tokens=12 attribute on OpenRouter span")
		}
	})

	t.Run("Decide wraps non-string YAML map key marshal error as ErrInvalidInput", func(t *testing.T) {
		p := NewProvider("test-key", nil)
		_, err := p.Decide(t.Context(), provider.JevTarget{Model: "openai/gpt-5"}, "state", "[1, 2]: {type: bool}\n", "u1")
		if !errors.Is(err, model.ErrInvalidInput) {
			t.Fatalf("Decide non-string YAML key err = %v, want ErrInvalidInput", err)
		}
	})
}
