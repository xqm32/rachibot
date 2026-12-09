package telegram

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"unicode/utf8"

	"github.com/xqm32/rachibot/internal/model"
)

type stubHandler struct {
	fn func(ctx context.Context, req model.Request) (model.Response, error)
}

func (s stubHandler) Handle(ctx context.Context, req model.Request) (model.Response, error) {
	return s.fn(ctx, req)
}

func TestTruncateRunes(t *testing.T) {
	if got := TruncateRunes("你好世界", 2); got != "你好" {
		t.Fatalf("TruncateRunes = %q, want %q", got, "你好")
	}
	longCJK := strings.Repeat("龙", 5000)
	got := TruncateRunes(longCJK, maxMessageRunes)
	if utf8.RuneCountInString(got) != maxMessageRunes || !utf8.ValidString(got) {
		t.Fatalf("unexpected rune count %d or invalid utf8", utf8.RuneCountInString(got))
	}
	if got := TruncateRunes("abc", 0); got != "" {
		t.Fatalf("got %q, want empty", got)
	}
}

func TestBotHandleXAndImages(t *testing.T) {
	var mu sync.Mutex
	var sentText, sentPhoto string

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/sendChatAction":
			w.WriteHeader(http.StatusOK)
		case "/sendMessage":
			var body struct {
				Text string `json:"text"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			sentText = body.Text
			mu.Unlock()
			w.WriteHeader(http.StatusOK)
		case "/sendPhoto":
			var body struct {
				Photo string `json:"photo"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			sentPhoto = body.Photo
			mu.Unlock()
			w.WriteHeader(http.StatusOK)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	h := stubHandler{
		fn: func(_ context.Context, req model.Request) (model.Response, error) {
			if req.Msg == "img" {
				return model.ImagesResponse{URLs: []string{"https://example.com/a.png"}}, nil
			}
			return model.TextResponse{Text: "echo:" + req.Msg + "|ref:" + req.Ref}, nil
		},
	}

	bot := NewBot(Config{BotToken: "tok"}, h, srv.Client())
	bot.apiBase = srv.URL

	bot.HandleUpdate(context.Background(), Update{
		UpdateID: 1,
		Message: &Message{
			From:           &User{ID: 42},
			Chat:           Chat{ID: 99},
			Text:           "/x hello",
			ReplyToMessage: &Message{Text: "quoted"},
		},
	})
	bot.HandleUpdate(context.Background(), Update{
		UpdateID: 2,
		Message: &Message{
			From: &User{ID: 42},
			Chat: Chat{ID: 99},
			Text: "/x img",
		},
	})
	bot.Wait()

	mu.Lock()
	defer mu.Unlock()
	if sentText != "echo:hello|ref:quoted" {
		t.Fatalf("sentText = %q, want %q", sentText, "echo:hello|ref:quoted")
	}
	if sentPhoto != "https://example.com/a.png" {
		t.Fatalf("sentPhoto = %q, want %q", sentPhoto, "https://example.com/a.png")
	}
}

type failingRoundTripper struct{ err error }

func (f failingRoundTripper) RoundTrip(*http.Request) (*http.Response, error) {
	return nil, f.err
}

func TestBotRedactsTokenInErrors(t *testing.T) {
	const secretToken = "999999:SUPER_SECRET_BOT_TOKEN"
	client := &http.Client{
		Transport: failingRoundTripper{err: errors.New("dial tcp failed")},
	}
	bot := NewBot(Config{BotToken: secretToken}, stubHandler{}, client)

	_, err := bot.getUpdates(t.Context(), 0, 1)
	if err == nil || strings.Contains(err.Error(), secretToken) || !strings.Contains(err.Error(), "[REDACTED]") {
		t.Fatalf("getUpdates err = %v; expected token redacted", err)
	}

	err = bot.sendMessage(t.Context(), 123, "hello")
	if err == nil || strings.Contains(err.Error(), secretToken) || !strings.Contains(err.Error(), "[REDACTED]") {
		t.Fatalf("sendMessage err = %v; expected token redacted", err)
	}

	err = bot.sendPhotoBytes(t.Context(), 123, "a.png", []byte("x"))
	if err == nil || strings.Contains(err.Error(), secretToken) || !strings.Contains(err.Error(), "[REDACTED]") {
		t.Fatalf("sendPhotoBytes err = %v; expected token redacted", err)
	}
}
