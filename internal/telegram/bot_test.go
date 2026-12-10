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

	"github.com/xqm32/rachibot/internal/bg"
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
	if !ok || !isX || xc.Target.ChatID != 88 || xc.Req.QQ != "7" || xc.Req.Ref != "quoted" || xc.Req.Msg != "line1\nline2" {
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

	// /start and /help
	if cmd, ok := parseBotCommand(Update{Message: &Message{Chat: Chat{ID: 10}, Text: "/start"}}); !ok {
		t.Fatal("/start should parse")
	} else if _, isStart := cmd.(startCommand); !isStart {
		t.Fatalf("expected startCommand, got %#v", cmd)
	}
	for _, tc := range []struct {
		raw  string
		want string
	}{
		{"/help", "help"},
		{"/help todo", "help todo"},
		{"/help text", "help text"},
		{"/help #text", "#text help"},
		{"/help #ratio:16:9#size:4K 极简风", "#ratio:16:9#size:4K help 极简风"},
	} {
		cmd, ok := parseBotCommand(Update{Message: &Message{Chat: Chat{ID: 10}, Text: tc.raw}})
		if !ok || cmd.(xCommand).Req.Msg != tc.want {
			t.Fatalf("parseBotCommand(%q) = (%v, %#v), want %q", tc.raw, ok, cmd, tc.want)
		}
	}

	// Compact /x prefixes and DSL headers
	for _, tc := range []struct {
		raw  string
		want string
	}{
		{"/xhoyo ys", "hoyo ys"},
		{"/xtodo@mybot list", "todo list"},
		{"/x/g 你好", "/g 你好"},
		{"/x#all hoyo", "#all hoyo"},
		{"/x<10> hi", "<10> hi"},
		{"/x/agent/openai/gpt-5@openai query", "/agent/openai/gpt-5@openai query"},
	} {
		cmd, ok := parseBotCommand(Update{Message: &Message{Chat: Chat{ID: 55}, Text: tc.raw}})
		if !ok {
			t.Fatalf("compact %q failed to parse", tc.raw)
		}
		if got := cmd.(xCommand).Req.Msg; got != tc.want {
			t.Fatalf("compact %q => %q, want %q", tc.raw, got, tc.want)
		}
	}

	// Caption + Photo (selects largest resolution) & ReplyToMessage photo fallback & topic thread
	cmd, ok = parseBotCommand(Update{
		Message: &Message{
			MessageID:       33,
			MessageThreadID: 77,
			Chat:            Chat{ID: -1001, Type: "supergroup"},
			Caption:         "/x/g 看图",
			Photo: []PhotoSize{
				{FileID: "small", Width: 90, Height: 90, FileSize: 1000},
				{FileID: "large", Width: 1280, Height: 720, FileSize: 50000},
			},
		},
	})
	if !ok {
		t.Fatal("caption photo should parse")
	}
	xc = cmd.(xCommand)
	if xc.FileID != "large" || xc.FileMIME != "image/jpeg" || xc.Target.ThreadID != 77 || xc.Target.MessageID != 33 || xc.Req.Msg != "/g 看图" {
		t.Fatalf("unexpected caption photo cmd: %#v", xc)
	}

	// Reply to an image document
	cmd, ok = parseBotCommand(Update{
		Message: &Message{
			Chat: Chat{ID: 55},
			Text: "/x/g OCR",
			ReplyToMessage: &Message{
				Caption:  "原图说明",
				Document: &Document{FileID: "doc-png", MimeType: "image/png"},
			},
		},
	})
	if !ok || cmd.(xCommand).FileID != "doc-png" || cmd.(xCommand).FileMIME != "image/png" || cmd.(xCommand).Req.Ref != "原图说明" {
		t.Fatalf("unexpected reply document parse: (%v, %#v)", ok, cmd)
	}

	// Private chat direct message without /x prefix
	cmd, ok = parseBotCommand(Update{
		Message: &Message{
			From: &User{ID: 9},
			Chat: Chat{ID: 9, Type: "private"},
			Text: "/g 私聊直发",
		},
	})
	if !ok || cmd.(xCommand).Req.Msg != "/g 私聊直发" {
		t.Fatalf("unexpected private chat parse: (%v, %#v)", ok, cmd)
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

	err = bot.sendMessage(t.Context(), replyTarget{ChatID: 123}, "hello")
	if err == nil || strings.Contains(err.Error(), secretToken) || !strings.Contains(err.Error(), "[REDACTED]") {
		t.Fatalf("sendMessage err = %v; expected token redacted", err)
	}

	err = bot.sendPhotoBytes(t.Context(), replyTarget{ChatID: 123}, "a.png", []byte("x"))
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

func TestSplitTelegramMessage(t *testing.T) {
	if got := splitTelegramMessage("   ", 10); got != nil {
		t.Fatalf("whitespace-only = %#v, want nil", got)
	}
	if got := splitTelegramMessage("短消息😀", 10); len(got) != 1 || got[0] != "短消息😀" {
		t.Fatalf("short split = %#v", got)
	}
	multi := strings.Repeat("你", 6) + "\n\n" + strings.Repeat("好", 7)
	chunks := splitTelegramMessage(multi, 8)
	if len(chunks) != 2 || chunks[0] != strings.Repeat("你", 6) || chunks[1] != strings.Repeat("好", 7) {
		t.Fatalf("paragraph split = %#v", chunks)
	}
	hard := strings.Repeat("汉", 10)
	hardChunks := splitTelegramMessage(hard, 4)
	if len(hardChunks) != 3 || hardChunks[0] != "汉汉汉汉" || hardChunks[1] != "汉汉汉汉" || hardChunks[2] != "汉汉" {
		t.Fatalf("hard rune split = %#v", hardChunks)
	}
}

func TestBotImageDownloadThreadTopicPhotoFallbackAndMenu(t *testing.T) {
	pngBytes := []byte{0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A}

	var mu sync.Mutex
	var sentBodies []map[string]any
	var menuCount int
	var gotImageData []byte
	var gotImageMIME string

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/bot/sendChatAction":
			_, _ = w.Write([]byte(`{"ok":true}`))
		case "/bot/getFile":
			_, _ = w.Write([]byte(`{"ok":true,"result":{"file_path":"photos/img.png","file_size":8}}`))
		case "/file/photos/img.png":
			_, _ = w.Write(pngBytes)
		case "/bot/sendPhoto":
			w.WriteHeader(http.StatusBadRequest)
			_, _ = w.Write([]byte(`{"ok":false,"description":"failed to get HTTP URL content"}`))
		case "/bot/sendMessage":
			var body map[string]any
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			sentBodies = append(sentBodies, body)
			mu.Unlock()
			_, _ = w.Write([]byte(`{"ok":true}`))
		case "/bot/setMyCommands":
			var body struct {
				Commands []map[string]string `json:"commands"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			menuCount = len(body.Commands)
			mu.Unlock()
			_, _ = w.Write([]byte(`{"ok":true}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	h := stubHandler{
		fn: func(_ context.Context, req model.Request) (model.Response, error) {
			if len(req.ImageData) > 0 {
				mu.Lock()
				gotImageData = req.ImageData
				gotImageMIME = req.ImageMIME
				mu.Unlock()
				return model.ImagesResponse{URLs: []string{"https://example.com/gen.png"}}, nil
			}
			return model.TextResponse{Text: "ok"}, nil
		},
	}

	bot := NewBot(Config{BotToken: "tok"}, h, srv.Client())
	bot.apiBase = srv.URL + "/bot"
	bot.fileBase = srv.URL + "/file"

	if err := bot.SetMyCommands(t.Context()); err != nil {
		t.Fatalf("SetMyCommands failed: %v", err)
	}

	accepted := bot.TryHandleUpdate(t.Context(), Update{
		UpdateID: 101,
		Message: &Message{
			MessageID:       55,
			MessageThreadID: 12,
			From:            &User{ID: 7},
			Chat:            Chat{ID: -200, Type: "supergroup"},
			Caption:         "/x/g 画个图",
			Photo:           []PhotoSize{{FileID: "f1", Width: 640, Height: 480}},
		},
	})
	if !accepted {
		t.Fatal("expected TryHandleUpdate to accept update")
	}
	bot.TryHandleUpdate(t.Context(), Update{
		UpdateID: 102,
		Message: &Message{
			MessageID: 56,
			Chat:      Chat{ID: 7, Type: "private"},
			Text:      "/start",
		},
	})
	bot.Wait()

	mu.Lock()
	defer mu.Unlock()
	if menuCount < 5 {
		t.Fatalf("expected registered commands >= 5, got %d", menuCount)
	}
	if string(gotImageData) != string(pngBytes) || gotImageMIME != "image/jpeg" {
		t.Fatalf("downloaded image mismatch: len=%d mime=%q", len(gotImageData), gotImageMIME)
	}
	if len(sentBodies) != 2 {
		t.Fatalf("expected fallback URL + start message (2 sends), got %d: %#v", len(sentBodies), sentBodies)
	}
}

func TestBotTryHandleUpdateBackpressure(t *testing.T) {
	gate := make(chan struct{})
	started := make(chan struct{})
	var runs atomic.Int32
	h := stubHandler{
		fn: func(_ context.Context, _ model.Request) (model.Response, error) {
			if runs.Add(1) == 1 {
				close(started)
				<-gate
			}
			return model.TextResponse{Text: "ok"}, nil
		},
	}

	bot := NewBot(Config{}, h, http.DefaultClient)
	bot.pool = bg.New(t.Context(), 1, time.Minute)

	if !bot.TryHandleUpdate(t.Context(), Update{UpdateID: 1, Message: &Message{Chat: Chat{ID: 1}, Text: "/x first"}}) {
		t.Fatal("first update should be accepted")
	}
	<-started

	// Pool is saturated (1/1): second update must be rejected cleanly and release its dedup lease.
	upd2 := Update{UpdateID: 2, Message: &Message{Chat: Chat{ID: 1}, Text: "/x second"}}
	if bot.TryHandleUpdate(t.Context(), upd2) {
		t.Fatal("expected TryHandleUpdate to return false when saturated")
	}
	close(gate)
	bot.Wait()

	// After pool drains, retrying UpdateID=2 MUST succeed because lease.Release() freed it.
	if !bot.TryHandleUpdate(t.Context(), upd2) {
		t.Fatal("retry of rejected update should succeed after pool drains")
	}
	bot.Wait()
	if runs.Load() != 2 {
		t.Fatalf("runs = %d, want 2", runs.Load())
	}
}
