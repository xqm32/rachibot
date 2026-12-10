package telegram

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"slices"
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
		{"/xip 1.1.1.1", "ip 1.1.1.1"},
		{"/xresolve example.com", "resolve example.com"},
		{"/x/g 你好", "/g 你好"},
		{"/x#all hoyo", "#all hoyo"},
		{"/x<10> hi", "<10> hi"},
		{"/x$NVDA", "$NVDA"},
		{`/x\clear`, `\clear`},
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

	// Private chat direct message without /x prefix sets empty Group for global preference fallback
	cmd, ok = parseBotCommand(Update{
		Message: &Message{
			From: &User{ID: 9},
			Chat: Chat{ID: 9, Type: "private"},
			Text: "/g 私聊直发",
		},
	})
	if !ok || cmd.(xCommand).Req.Msg != "/g 私聊直发" || cmd.(xCommand).Req.Group != "" {
		t.Fatalf("unexpected private chat parse: (%v, %#v)", ok, cmd)
	}

	// Group chat keeps numeric Chat.ID as Group; /xxkcd parses, /xmigrate and /xlist do not.
	cmd, ok = parseBotCommand(Update{
		Message: &Message{
			From: &User{ID: 9},
			Chat: Chat{ID: -100, Type: "group"},
			Text: "/xxkcd 303",
		},
	})
	if !ok || cmd.(xCommand).Req.Group != "-100" || cmd.(xCommand).Req.Msg != "xkcd 303" {
		t.Fatalf("unexpected group /xxkcd parse: (%v, %#v)", ok, cmd)
	}
	// /xm compact command forwards "m" with ReplyToMessage preserved for Memos polling.
	cmd, ok = parseBotCommand(Update{
		Message: &Message{
			From:           &User{ID: 9},
			Chat:           Chat{ID: -100, Type: "group"},
			Text:           "/xm",
			ReplyToMessage: &Message{Text: "https://memos.example.com/memos/abc123"},
		},
	})
	if !ok || cmd.(xCommand).Req.Msg != "m" || cmd.(xCommand).Req.Ref != "https://memos.example.com/memos/abc123" {
		t.Fatalf("unexpected group /xm parse: (%v, %#v)", ok, cmd)
	}
	cmd, ok = parseBotCommand(Update{
		Message: &Message{
			From:           &User{ID: 9},
			Chat:           Chat{ID: -100, Type: "group"},
			Text:           "/x#now m",
			ReplyToMessage: &Message{Text: "https://memos.example.com/memos/abc123"},
		},
	})
	if !ok || cmd.(xCommand).Req.Msg != "#now m" || cmd.(xCommand).Req.Ref != "https://memos.example.com/memos/abc123" {
		t.Fatalf("unexpected group /x#now m parse: (%v, %#v)", ok, cmd)
	}
	for _, tc := range []struct {
		text string
		want string
	}{
		{"/xr", "r"},
		{"/xd", "d"},
		{"/xw list", "w list"},
		{"/xjwt tok", "jwt tok"},
		{"/xtldr tar", "tldr tar"},
		{"/xtls example.com", "tls example.com"},
		{"/xpkg npm zod", "pkg npm zod"},
		{"/xcidr 10.0.0.0/24", "cidr 10.0.0.0/24"},
		{"/xcron @daily", "cron @daily"},
		{"/xb64e hi", "b64e hi"},
		{"/xb64d aGk=", "b64d aGk="},
		{"/xhash abc", "hash abc"},
		{"/xuuid v7", "uuid v7"},
		{"/xlolm", "lolm"},
		{"/xcsm", "csm"},
		{"/xvalm", "valm"},
		{"/xlol BLG", "lol BLG"},
		{"/xchain", "chain"},
		{"/xname", "name"},
		{"/xfx usd", "fx usd"},
	} {
		parsed, ok := parseBotCommand(Update{
			Message: &Message{
				From: &User{ID: 9},
				Chat: Chat{ID: -100, Type: "group"},
				Text: tc.text,
			},
		})
		if !ok || parsed.(xCommand).Req.Msg != tc.want {
			t.Fatalf("parseBotCommand(%q) = (%v, %#v), want %q", tc.text, ok, parsed, tc.want)
		}
	}
	for _, removed := range []string{"/xmigrate dry", "/xlist"} {
		if _, ok := parseBotCommand(Update{
			Message: &Message{Chat: Chat{ID: -100, Type: "group"}, Text: removed},
		}); ok {
			t.Fatalf("compact command %q must not match in group chat", removed)
		}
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

func TestMarkdownToTelegramHTML(t *testing.T) {
	src := "# Heading Title\n**bold** *italic* ~~old~~ snake_case_var `code <T>` [doc](https://example.com/a?b=1&c=2) [bad](javascript:alert(1))\n2 * 3 * 4 & <tag>\n```go\nif a < b && c > 0 {\n    println(\"ok\")\n}\n```"
	got := markdownToTelegramHTML(src)
	for _, want := range []string{
		"<b>Heading Title</b>",
		"<b>bold</b> <i>italic</i> <s>old</s> snake_case_var",
		"<code>code &lt;T&gt;</code>",
		`<a href="https://example.com/a?b=1&amp;c=2">doc</a>`,
		"[bad](javascript:alert(1))",
		"2 * 3 * 4 &amp; &lt;tag&gt;",
		`<pre><code class="language-go">if a &lt; b &amp;&amp; c &gt; 0 {`,
	} {
		if !strings.Contains(got, want) {
			t.Fatalf("markdownToTelegramHTML missing %q in:\n%s", want, got)
		}
	}
}

func TestParseBotCommandWithBotEdges(t *testing.T) {
	if _, ok := parseBotCommandWithBot(Update{
		Message: &Message{Chat: Chat{ID: -1, Type: "group"}, Text: "/x@otherbot ping"},
	}, "rachibot"); ok {
		t.Fatal("expected @otherbot command to be ignored")
	}
	if _, ok := parseBotCommandWithBot(Update{
		Message: &Message{Chat: Chat{ID: -1, Type: "group"}, Text: "/x@RachiBot ping"},
	}, "rachibot"); !ok {
		t.Fatal("expected case-insensitive @rachibot command to parse")
	}

	// /xkcd and /x-ai/grok-4 must NOT be greedily stripped in groups, and preserved in DMs.
	for _, raw := range []string{"/xkcd", "/x-ai/grok-4 explain"} {
		if _, ok := parseBotCommand(Update{Message: &Message{Chat: Chat{ID: -1, Type: "group"}, Text: raw}}); ok {
			t.Fatalf("group message %q should not be misparsed by /x prefix", raw)
		}
		cmd, ok := parseBotCommand(Update{Message: &Message{Chat: Chat{ID: 9, Type: "private"}, Text: raw}})
		if !ok || cmd.(xCommand).Req.Msg != raw {
			t.Fatalf("DM %q => (%v, %#v), want verbatim %q", raw, ok, cmd, raw)
		}
	}

	// PDF document attachment + RefAuthor extraction.
	cmd, ok := parseBotCommand(Update{
		Message: &Message{
			From: &User{ID: 7},
			Chat: Chat{ID: -10, Type: "group"},
			Text: "/x/g summarize",
			ReplyToMessage: &Message{
				Text:     "paper summary request",
				From:     &User{ID: 88, FirstName: "Alice", Username: "alice_dev"},
				Document: &Document{FileID: "pdf-1", FileName: "paper.pdf", MimeType: "application/pdf"},
			},
		},
	})
	if !ok {
		t.Fatal("PDF reply command should parse")
	}
	xc := cmd.(xCommand)
	if xc.FileID != "pdf-1" || xc.FileMIME != "application/pdf" || xc.Req.RefAuthor != "Alice (@alice_dev)" {
		t.Fatalf("unexpected PDF/RefAuthor parse: %#v", xc)
	}
}

func TestBotHTMLFallbackOnBadRequest(t *testing.T) {
	var mu sync.Mutex
	var payloads []map[string]any

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/sendMessage" {
			w.WriteHeader(http.StatusOK)
			return
		}
		var body map[string]any
		_ = json.NewDecoder(r.Body).Decode(&body)
		mu.Lock()
		payloads = append(payloads, body)
		attempt := len(payloads)
		mu.Unlock()
		if attempt == 1 {
			w.WriteHeader(http.StatusBadRequest)
			_, _ = w.Write([]byte(`{"ok":false,"description":"Bad Request: can't parse entities"}`))
			return
		}
		_, _ = w.Write([]byte(`{"ok":true}`))
	}))
	defer srv.Close()

	bot := NewBot(Config{BotToken: "tok"}, stubHandler{}, srv.Client())
	bot.apiBase = srv.URL

	if err := bot.sendMessage(t.Context(), replyTarget{ChatID: 12}, "**hi**"); err != nil {
		t.Fatalf("sendMessage fallback failed: %v", err)
	}
	mu.Lock()
	defer mu.Unlock()
	if len(payloads) != 2 {
		t.Fatalf("expected 2 sendMessage calls (HTML then plain), got %d", len(payloads))
	}
	if payloads[0]["parse_mode"] != "HTML" || payloads[0]["text"] != "<b>hi</b>" {
		t.Fatalf("unexpected first attempt payload: %#v", payloads[0])
	}
	if _, hasPM := payloads[1]["parse_mode"]; hasPM || payloads[1]["text"] != "**hi**" {
		t.Fatalf("unexpected fallback payload: %#v", payloads[1])
	}
}

type stubCards struct{}

func (stubCards) RenderCard(_ context.Context, query string, isCHS bool) ([]byte, []string, error) {
	if query == "ke" {
		return nil, []string{"刻晴", "可莉"}, nil
	}
	return []byte("WEBP"), nil, nil
}

func TestBotCallbacksAndCardButtons(t *testing.T) {
	var mu sync.Mutex
	var sentBodies []map[string]any
	var editedBodies []map[string]any
	var answeredIDs []string
	var sentPhotos int
	var handled []string

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/sendChatAction":
			_, _ = w.Write([]byte(`{"ok":true}`))
		case "/getMe":
			_, _ = w.Write([]byte(`{"ok":true,"result":{"username":"my_rachi_bot"}}`))
		case "/sendMessage":
			var body map[string]any
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			sentBodies = append(sentBodies, body)
			mu.Unlock()
			_, _ = w.Write([]byte(`{"ok":true}`))
		case "/editMessageText":
			var body map[string]any
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			editedBodies = append(editedBodies, body)
			mu.Unlock()
			_, _ = w.Write([]byte(`{"ok":true}`))
		case "/answerCallbackQuery":
			var body map[string]string
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			answeredIDs = append(answeredIDs, body["callback_query_id"])
			mu.Unlock()
			_, _ = w.Write([]byte(`{"ok":true}`))
		case "/sendPhoto":
			mu.Lock()
			sentPhotos++
			mu.Unlock()
			_, _ = w.Write([]byte(`{"ok":true}`))
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	h := stubHandler{
		fn: func(_ context.Context, req model.Request) (model.Response, error) {
			mu.Lock()
			handled = append(handled, req.Msg)
			mu.Unlock()
			switch req.Msg {
			case "vote 1":
				return model.TextResponse{
					Text:    "Poll updated",
					Buttons: [][]model.ActionButton{{{Label: "Close", Data: "v:close"}}},
				}, nil
			case "todo group done 1":
				return model.TextResponse{Text: "done"}, nil
			case "todo group":
				return model.TextResponse{Text: "Group board", Buttons: [][]model.ActionButton{{{Label: "Refresh", Data: "tg:ls"}}}}, nil
			default:
				return model.TextResponse{Text: "ok"}, nil
			}
		},
	}

	bot := NewBot(Config{BotToken: "tok", Cards: stubCards{}}, h, srv.Client())
	bot.apiBase = srv.URL

	// 1. @otherbot ignored via lazy getMe cache
	bot.HandleUpdate(t.Context(), Update{
		UpdateID: 500,
		Message:  &Message{Chat: Chat{ID: 1, Type: "group"}, Text: "/x@some_other_bot ping"},
	})
	// 2. /7s suggestions inline keyboard
	bot.HandleUpdate(t.Context(), Update{
		UpdateID: 501,
		Message:  &Message{MessageID: 10, Chat: Chat{ID: 1, Type: "group"}, Text: "/7s ke"},
	})
	// 3. Card callback click
	bot.HandleUpdate(t.Context(), Update{
		UpdateID: 502,
		CallbackQuery: &CallbackQuery{
			ID:      "cq-card",
			From:    &User{ID: 7},
			Message: &Message{MessageID: 11, Chat: Chat{ID: 1}},
			Data:    "c:zh:刻晴",
		},
	})
	// 4. Vote callback click
	bot.HandleUpdate(t.Context(), Update{
		UpdateID: 503,
		CallbackQuery: &CallbackQuery{
			ID:      "cq-vote",
			From:    &User{ID: 7},
			Message: &Message{MessageID: 12, Chat: Chat{ID: 1}},
			Data:    "v:1",
		},
	})
	// 5. Group todo done callback click
	bot.HandleUpdate(t.Context(), Update{
		UpdateID: 504,
		CallbackQuery: &CallbackQuery{
			ID:      "cq-todo",
			From:    &User{ID: 7},
			Message: &Message{MessageID: 13, Chat: Chat{ID: 1}},
			Data:    "tg:d:1",
		},
	})
	bot.Wait()

	mu.Lock()
	defer mu.Unlock()
	if len(sentBodies) != 1 || sentBodies[0]["reply_markup"] == nil {
		t.Fatalf("expected /7s suggestion message with inline keyboard, got %#v", sentBodies)
	}
	if sentPhotos != 1 {
		t.Fatalf("sentPhotos = %d, want 1", sentPhotos)
	}
	if len(editedBodies) != 2 {
		t.Fatalf("editedBodies = %d, want 2", len(editedBodies))
	}
	if len(answeredIDs) != 3 {
		t.Fatalf("answeredIDs = %v, want 3 callback acks", answeredIDs)
	}
	for _, wantMsg := range []string{"vote 1", "todo group done 1", "todo group"} {
		if !slices.Contains(handled, wantMsg) {
			t.Fatalf("handler never saw %q; handled=%v", wantMsg, handled)
		}
	}
}

func TestCachedBotUsernameCoalescesAndSurvivesCallerCancel(t *testing.T) {
	var getMeCalls atomic.Int32
	started := make(chan struct{})
	release := make(chan struct{})

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/getMe" {
			if getMeCalls.Add(1) == 1 {
				close(started)
				<-release
			}
			_, _ = w.Write([]byte(`{"ok":true,"result":{"username":"coalesced_bot"}}`))
			return
		}
		w.WriteHeader(http.StatusNotFound)
	}))
	defer srv.Close()

	bot := NewBot(Config{BotToken: "tok", BaseContext: t.Context()}, stubHandler{}, srv.Client())
	bot.apiBase = srv.URL

	upd := Update{Message: &Message{Chat: Chat{ID: 1, Type: "group"}, Text: "/x@coalesced_bot ping"}}
	leaderCtx, leaderCancel := context.WithCancel(t.Context())

	var wg sync.WaitGroup
	results := make([]string, 6)
	wg.Go(func() {
		results[0] = bot.cachedBotUsername(leaderCtx, upd)
	})
	<-started
	leaderCancel()
	for i := 1; i < len(results); i++ {
		idx := i
		wg.Go(func() {
			results[idx] = bot.cachedBotUsername(t.Context(), upd)
		})
	}
	close(release)
	wg.Wait()

	if got := getMeCalls.Load(); got != 1 {
		t.Fatalf("getMeCalls = %d, want 1 (coalesced via singleflight)", got)
	}
	for i, got := range results {
		if got != "coalesced_bot" {
			t.Fatalf("results[%d] = %q, want coalesced_bot", i, got)
		}
	}
}

func TestCuratedTelegramRegressions(t *testing.T) {
	t.Run("postFormattedText does not overwrite on message is not modified", func(t *testing.T) {
		var calls atomic.Int32
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			calls.Add(1)
			w.WriteHeader(http.StatusBadRequest)
			_, _ = w.Write([]byte(`{"ok":false,"description":"Bad Request: message is not modified"}`))
		}))
		defer srv.Close()

		bot := NewBot(Config{BotToken: "tok"}, stubHandler{}, srv.Client())
		bot.apiBase = srv.URL

		err := bot.editMessageText(t.Context(), replyTarget{ChatID: 1, MessageID: 2}, "**bold**", nil)
		if !isTelegramMessageNotModified(err) {
			t.Fatalf("editMessageText err = %v, want message is not modified", err)
		}
		if got := calls.Load(); got != 1 {
			t.Fatalf("expected exactly 1 editMessageText call (no plain-text retry), got %d", got)
		}
	})

	t.Run("parseInlineLink handles CJK UTF-8 URLs with 0x85/0xA0 bytes", func(t *testing.T) {
		// "内" = E5 86 85 (contains 0x85), "码" = E7 A0 81 (contains 0xA0).
		got := markdownToTelegramHTML("请看 [中文文档](https://example.com/内容/编码)")
		want := `请看 <a href="https://example.com/内容/编码">中文文档</a>`
		if got != want {
			t.Fatalf("markdownToTelegramHTML = %q, want %q", got, want)
		}
	})

	t.Run("handleCallbackQuery c:zh: error replies to user", func(t *testing.T) {
		var sent []string
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path == "/sendMessage" {
				var body map[string]any
				_ = json.NewDecoder(r.Body).Decode(&body)
				if txt, ok := body["text"].(string); ok {
					sent = append(sent, txt)
				}
			}
			_, _ = w.Write([]byte(`{"ok":true}`))
		}))
		defer srv.Close()

		bot := NewBot(Config{BotToken: "tok", Cards: errStubCards{}}, stubHandler{}, srv.Client())
		bot.apiBase = srv.URL

		bot.handleCallbackQuery(t.Context(), callbackCommand{
			QueryID: "cq1",
			Target:  replyTarget{ChatID: 10, MessageID: 20},
			Data:    "c:zh:badcard",
		})
		if len(sent) != 1 || !strings.Contains(sent[0], "card lookup failed") {
			t.Fatalf("expected user-facing error message for failed card callback, got %v", sent)
		}
	})

	t.Run("compact x/ strips @botUsername without breaking @openai", func(t *testing.T) {
		cmd, ok := parseBotCommandWithBot(Update{
			Message: &Message{Chat: Chat{ID: -1, Type: "group"}, Text: "/x/g@MyBot hello"},
		}, "mybot")
		if !ok || cmd.(xCommand).Req.Msg != "/g hello" {
			t.Fatalf("compact /x/g@MyBot => (%v, %#v), want \"/g hello\"", ok, cmd)
		}
		cmd2, ok2 := parseBotCommandWithBot(Update{
			Message: &Message{Chat: Chat{ID: -1, Type: "group"}, Text: "/x/agent/openai/gpt-5@openai query"},
		}, "mybot")
		if !ok2 || cmd2.(xCommand).Req.Msg != "/agent/openai/gpt-5@openai query" {
			t.Fatalf("compact @openai => (%v, %#v)", ok2, cmd2)
		}
	})

	t.Run("private callback uses empty Group and ImagesResponse forwards Text", func(t *testing.T) {
		var mu sync.Mutex
		var gotGroup string
		var photos []string
		var messages []string

		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch r.URL.Path {
			case "/sendPhoto":
				var body struct {
					Photo string `json:"photo"`
				}
				_ = json.NewDecoder(r.Body).Decode(&body)
				mu.Lock()
				photos = append(photos, body.Photo)
				mu.Unlock()
			case "/sendMessage":
				var body struct {
					Text string `json:"text"`
				}
				_ = json.NewDecoder(r.Body).Decode(&body)
				mu.Lock()
				messages = append(messages, body.Text)
				mu.Unlock()
			}
			_, _ = w.Write([]byte(`{"ok":true}`))
		}))
		defer srv.Close()

		h := stubHandler{
			fn: func(_ context.Context, req model.Request) (model.Response, error) {
				if req.Msg == "todo" {
					mu.Lock()
					gotGroup = req.Group
					mu.Unlock()
					return model.TextResponse{Text: "DM board"}, nil
				}
				return model.ImagesResponse{
					URLs: []string{"https://img.example/1.png"},
					Text: "Here is your cat",
				}, nil
			},
		}
		bot := NewBot(Config{BotToken: "tok"}, h, srv.Client())
		bot.apiBase = srv.URL

		bot.handleCallbackQuery(t.Context(), callbackCommand{
			QueryID:    "cq-dm",
			Target:     replyTarget{ChatID: 77, MessageID: 1},
			ChatType:   "private",
			FromUserID: 77,
			Data:       "t:ls",
		})
		bot.HandleUpdate(t.Context(), Update{
			UpdateID: 900,
			Message:  &Message{Chat: Chat{ID: 77, Type: "private"}, From: &User{ID: 77}, Text: "/x draw"},
		})
		bot.Wait()

		mu.Lock()
		defer mu.Unlock()
		if gotGroup != "" {
			t.Fatalf("private callback Group = %q, want empty", gotGroup)
		}
		if len(photos) != 1 || photos[0] != "https://img.example/1.png" {
			t.Fatalf("photos = %v, want [https://img.example/1.png]", photos)
		}
		if len(messages) != 1 || messages[0] != "Here is your cat" {
			t.Fatalf("messages = %v, want [Here is your cat]", messages)
		}
	})
}

type errStubCards struct{}

func (errStubCards) RenderCard(context.Context, string, bool) ([]byte, []string, error) {
	return nil, nil, model.ErrMissing("card lookup failed")
}

func TestWave2TelegramEdgeFixes(t *testing.T) {
	t.Run("normalizes /X uniformly and rejects trailing @otherbot on compact headers", func(t *testing.T) {
		for _, tc := range []struct {
			raw  string
			want string
		}{
			{"/X hi", "hi"},
			{"/X/g hi", "/g hi"},
			{"/X#all hoyo", "#all hoyo"},
			{"/XTodo list", "todo list"},
			{"/x/agent/openai/gpt-5@openai@MyBot query", "/agent/openai/gpt-5@openai query"},
		} {
			cmd, ok := parseBotCommandWithBot(Update{
				Message: &Message{Chat: Chat{ID: -10, Type: "group"}, Text: tc.raw},
			}, "mybot")
			if !ok || cmd.(xCommand).Req.Msg != tc.want {
				t.Fatalf("parseBotCommandWithBot(%q) = (%v, %#v), want %q", tc.raw, ok, cmd, tc.want)
			}
		}

		for _, rejected := range []string{
			"/x/g@otherbot hi",
			"/X/g@otherbot hi",
			"/x#all@other hi",
			"/x$NVDA@otherbot",
			"/x/g@ hi",
			"/x/openai/gpt-5@openai@otherbot hi",
		} {
			if cmd, ok := parseBotCommandWithBot(Update{
				Message: &Message{Chat: Chat{ID: -10, Type: "group"}, Text: rejected},
			}, "mybot"); ok {
				t.Fatalf("expected %q to be rejected, got %#v", rejected, cmd)
			}
		}
	})

	t.Run("group @mention ignored when getMe fails with non-empty token", func(t *testing.T) {
		var handled atomic.Int32
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path == "/getMe" {
				w.WriteHeader(http.StatusInternalServerError)
				_, _ = w.Write([]byte(`{"ok":false,"description":"upstream error"}`))
				return
			}
			_, _ = w.Write([]byte(`{"ok":true}`))
		}))
		defer srv.Close()

		h := stubHandler{
			fn: func(context.Context, model.Request) (model.Response, error) {
				handled.Add(1)
				return model.TextResponse{Text: "ok"}, nil
			},
		}
		bot := NewBot(Config{BotToken: "tok"}, h, srv.Client())
		bot.apiBase = srv.URL

		for i, raw := range []string{"/x@otherbot ping", "/7s@otherbot ke", "/x/g@otherbot hi"} {
			bot.HandleUpdate(t.Context(), Update{
				UpdateID: int64(1000 + i),
				Message:  &Message{Chat: Chat{ID: -20, Type: "group"}, Text: raw},
			})
		}
		// OpenRouter @openai provider still works even when getMe fails.
		bot.HandleUpdate(t.Context(), Update{
			UpdateID: 1010,
			Message:  &Message{Chat: Chat{ID: -20, Type: "group"}, Text: "/x/agent/openai/gpt-5@openai hi"},
		})
		bot.Wait()

		if got := handled.Load(); got != 1 {
			t.Fatalf("handled = %d, want 1 (only non-bot @openai provider command)", got)
		}
	})

	t.Run("splitTelegramMessage preserves code fences and postFormattedText uses visible rune budget", func(t *testing.T) {
		code := "```go\n    line1()\n    line2()\n    line3()\n    line4()\n```"
		chunks := splitTelegramMessage(code, 28)
		if len(chunks) < 2 {
			t.Fatalf("expected multi-chunk split, got %#v", chunks)
		}
		for i, ch := range chunks {
			html := markdownToTelegramHTML(ch)
			if !strings.Contains(html, `<pre><code class="language-go">`) || !strings.Contains(html, `</code></pre>`) {
				t.Fatalf("chunk %d lost go fence formatting:\nchunk=%q\nhtml=%q", i, ch, html)
			}
		}
		if !strings.Contains(chunks[1], "    line") {
			t.Fatalf("chunk 1 lost code indentation: %q", chunks[1])
		}

		// Raw HTML > 4096 runes due to <b> tags, while raw markdown & visible text <= 4096 runes.
		msg := strings.Repeat("**a** ", 650)
		if len([]rune(msg)) > maxMessageRunes {
			t.Fatalf("test setup error: raw markdown len=%d > %d", len([]rune(msg)), maxMessageRunes)
		}
		if len([]rune(markdownToTelegramHTML(msg))) <= maxMessageRunes {
			t.Fatalf("test setup error: expected raw HTML > %d runes", maxMessageRunes)
		}

		var sentParseModes []string
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path == "/sendMessage" {
				var body map[string]any
				_ = json.NewDecoder(r.Body).Decode(&body)
				pm, _ := body["parse_mode"].(string)
				sentParseModes = append(sentParseModes, pm)
			}
			_, _ = w.Write([]byte(`{"ok":true}`))
		}))
		defer srv.Close()

		bot := NewBot(Config{BotToken: "tok"}, stubHandler{}, srv.Client())
		bot.apiBase = srv.URL
		if err := bot.sendMessage(t.Context(), replyTarget{ChatID: 1}, msg); err != nil {
			t.Fatalf("sendMessage failed: %v", err)
		}
		if len(sentParseModes) != 1 || sentParseModes[0] != "HTML" {
			t.Fatalf("sentParseModes = %v, want [HTML]", sentParseModes)
		}
	})

	t.Run("editMessageText sends overflow chunks with buttons on final chunk", func(t *testing.T) {
		var mu sync.Mutex
		var edits []map[string]any
		var sends []map[string]any
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			var body map[string]any
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			switch r.URL.Path {
			case "/editMessageText":
				edits = append(edits, body)
			case "/sendMessage":
				sends = append(sends, body)
			}
			mu.Unlock()
			_, _ = w.Write([]byte(`{"ok":true}`))
		}))
		defer srv.Close()

		bot := NewBot(Config{BotToken: "tok"}, stubHandler{}, srv.Client())
		bot.apiBase = srv.URL

		longText := strings.Repeat("a", maxMessageRunes-10) + "\n\n" + strings.Repeat("b", 100)
		buttons := [][]model.ActionButton{{{Label: "Next", Data: "t:ls"}}}
		if err := bot.editMessageText(t.Context(), replyTarget{ChatID: 9, ThreadID: 3, MessageID: 44}, longText, buttons); err != nil {
			t.Fatalf("editMessageText failed: %v", err)
		}
		mu.Lock()
		defer mu.Unlock()
		if len(edits) != 1 || len(sends) != 1 {
			t.Fatalf("expected 1 edit + 1 send, got edits=%d sends=%d", len(edits), len(sends))
		}
		editKB := edits[0]["reply_markup"].(map[string]any)["inline_keyboard"].([]any)
		if len(editKB) != 0 {
			t.Fatalf("expected first edited chunk to clear buttons, got %#v", editKB)
		}
		if sends[0]["reply_markup"] == nil || sends[0]["message_thread_id"].(float64) != 3 {
			t.Fatalf("expected overflow chunk with buttons & thread_id=3, got %#v", sends[0])
		}
	})

	t.Run("nil handler still answers callbackQuery and nil Response is safe", func(t *testing.T) {
		var answered []string
		var sends int
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch r.URL.Path {
			case "/answerCallbackQuery":
				var body map[string]string
				_ = json.NewDecoder(r.Body).Decode(&body)
				answered = append(answered, body["callback_query_id"])
			case "/sendMessage":
				sends++
			}
			_, _ = w.Write([]byte(`{"ok":true}`))
		}))
		defer srv.Close()

		botNil := NewBot(Config{BotToken: "tok"}, nil, srv.Client())
		botNil.apiBase = srv.URL
		botNil.handleCallbackQuery(t.Context(), callbackCommand{
			QueryID: "cq-nil",
			Target:  replyTarget{ChatID: 1, MessageID: 2},
			Data:    "v:1",
		})
		if len(answered) != 1 || answered[0] != "cq-nil" {
			t.Fatalf("answered = %v, want [cq-nil]", answered)
		}

		botRespNil := NewBot(Config{BotToken: "tok"}, stubHandler{
			fn: func(context.Context, model.Request) (model.Response, error) {
				return nil, nil
			},
		}, srv.Client())
		botRespNil.apiBase = srv.URL
		botRespNil.HandleUpdate(t.Context(), Update{
			UpdateID: 2001,
			Message:  &Message{Chat: Chat{ID: 1, Type: "private"}, Text: "hi"},
		})
		botRespNil.Wait()
		if sends != 0 {
			t.Fatalf("expected 0 sends for nil Response, got %d", sends)
		}
	})

	t.Run("getUpdates preserves 409 Conflict JSON description", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.WriteHeader(http.StatusConflict)
			_, _ = w.Write([]byte(`{"ok":false,"error_code":409,"description":"Conflict: terminated by other getUpdates request"}`))
		}))
		defer srv.Close()

		bot := NewBot(Config{BotToken: "tok"}, stubHandler{}, srv.Client())
		bot.apiBase = srv.URL
		_, err := bot.getUpdates(t.Context(), 0, 1)
		if err == nil || !strings.Contains(err.Error(), "terminated by other getUpdates request") {
			t.Fatalf("getUpdates err = %v, expected preserved 409 description", err)
		}
	})

	t.Run("markdown inline scanner skips code spans, links, and handles ***", func(t *testing.T) {
		got := markdownToTelegramHTML("***bold italic*** **`**` bold** *`a*b` italic* **see [doc](https://example.com/a**b) here** *see [doc](https://example.com/a*b) here*")
		for _, want := range []string{
			"<b><i>bold italic</i></b>",
			"<b><code>**</code> bold</b>",
			"<i><code>a*b</code> italic</i>",
			`<b>see <a href="https://example.com/a**b">doc</a> here</b>`,
			`<i>see <a href="https://example.com/a*b">doc</a> here</i>`,
		} {
			if !strings.Contains(got, want) {
				t.Fatalf("missing %q in %q", want, got)
			}
		}
	})
}
