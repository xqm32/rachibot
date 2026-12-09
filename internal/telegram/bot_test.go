package telegram

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/model"
)

type stubHandler struct {
	fn func(ctx context.Context, req model.Request) (model.Response, error)
}

func (s stubHandler) Handle(ctx context.Context, req model.Request) (model.Response, error) {
	return s.fn(ctx, req)
}

func TestParseBotCommand(t *testing.T) {
	if _, ok := parseBotCommand(Update{}); ok {
		t.Fatal("empty Update should not parse")
	}
	if _, ok := parseBotCommand(Update{Message: &Message{Text: "/unknown hello"}}); ok {
		t.Fatal("unknown command should not parse")
	}
	if _, ok := parseBotCommand(Update{Message: &Message{Text: "/x@ hi"}}); ok {
		t.Fatal("empty @mention should not parse")
	}

	cmd, ok := parseBotCommand(Update{
		Message: &Message{
			From:           &User{ID: 7},
			Chat:           Chat{ID: 88},
			Text:           "/x@mybot\nline1\nline2",
			ReplyToMessage: &Message{Text: "quoted"},
		},
	})
	xc, isX := cmd.(xCommand)
	if !ok || !isX || xc.ChatID != 88 || xc.Req.QQ != "7" || xc.Req.Ref != "quoted" || xc.Req.Msg != "line1\nline2" {
		t.Fatalf("unexpected xCommand: ok=%v cmd=%#v", ok, cmd)
	}

	cmd, ok = parseBotCommand(Update{
		Message: &Message{
			Chat: Chat{ID: 99},
			Text: "/7s@mybot  刻晴  ",
		},
	})
	cc, isCard := cmd.(cardCommand)
	if !ok || !isCard || !cc.IsCHS || cc.Query != "刻晴" {
		t.Fatalf("unexpected cardCommand: ok=%v cmd=%#v", ok, cmd)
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

func TestBotHandleUpdateDeduplicatesRetries(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	defer srv.Close()

	var calls atomic.Int32
	h := stubHandler{
		fn: func(_ context.Context, _ model.Request) (model.Response, error) {
			calls.Add(1)
			return model.TextResponse{Text: "ok"}, nil
		},
	}

	bot := NewBot(Config{BotToken: "tok"}, h, srv.Client())
	bot.apiBase = srv.URL

	upd := Update{
		UpdateID: 777,
		Message:  &Message{From: &User{ID: 1}, Chat: Chat{ID: 2}, Text: "/x ping"},
	}
	bot.HandleUpdate(t.Context(), upd)
	bot.HandleUpdate(t.Context(), upd)
	bot.Wait()

	if got := calls.Load(); got != 1 {
		t.Fatalf("Handle called %d times for duplicate UpdateID, want 1", got)
	}
}

func TestBotHandleUpdateNonBlockingOnSlowChatAction(t *testing.T) {
	typingStarted := make(chan struct{})
	releaseTyping := make(chan struct{})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/sendChatAction" {
			close(typingStarted)
			<-releaseTyping
		}
		w.WriteHeader(http.StatusOK)
	}))
	defer srv.Close()

	h := stubHandler{
		fn: func(_ context.Context, _ model.Request) (model.Response, error) {
			return model.TextResponse{Text: "done"}, nil
		},
	}

	bot := NewBot(Config{BotToken: "tok"}, h, srv.Client())
	bot.apiBase = srv.URL

	done := make(chan struct{})
	go func() {
		bot.HandleUpdate(t.Context(), Update{
			UpdateID: 888,
			Message:  &Message{From: &User{ID: 1}, Chat: Chat{ID: 2}, Text: "/x fast"},
		})
		close(done)
	}()

	select {
	case <-done:
	case <-time.After(200 * time.Millisecond):
		close(releaseTyping)
		t.Fatal("HandleUpdate blocked waiting for slow sendChatAction")
	}
	<-typingStarted
	close(releaseTyping)
	bot.Wait()
}
