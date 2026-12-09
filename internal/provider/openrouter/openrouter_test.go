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
