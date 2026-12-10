package server

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"mime/multipart"
	"net/http"
	"net/http/httptest"
	"net/url"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/memos"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/telegram"
	"go.opentelemetry.io/otel"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
)

type stubPinger struct {
	pingErr error
}

func (s *stubPinger) Ping(context.Context) error { return s.pingErr }

type stubPipeline struct {
	fn func(ctx context.Context, req model.Request) (model.Response, error)
}

func (s *stubPipeline) Handle(ctx context.Context, req model.Request) (model.Response, error) {
	return s.fn(ctx, req)
}

func TestServerRoutes(t *testing.T) {
	var mu sync.Mutex
	var commentPosted string
	commentDone := make(chan struct{})

	memosSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/api/memos/m1/comments" {
			var body struct {
				Content string `json:"content"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			mu.Lock()
			commentPosted = body.Content
			mu.Unlock()
			close(commentDone)
			w.WriteHeader(http.StatusOK)
			return
		}
		w.WriteHeader(http.StatusNotFound)
	}))
	defer memosSrv.Close()

	pinger := &stubPinger{}
	mc := memos.NewClient(memosSrv.URL, "tok", memosSrv.Client())
	pipe := &stubPipeline{
		fn: func(_ context.Context, req model.Request) (model.Response, error) {
			switch req.Msg {
			case "err":
				return nil, model.NewHTTPError(404, "not found")
			case "json-err":
				return nil, model.WrapDomainError(model.ErrUnavailable, `{"error":{"message":"upstream busy"}}`, errors.New("raw cause"))
			case "img":
				return model.ImagesResponse{URLs: []string{"https://example.com/a.png"}}, nil
			default:
				return model.TextResponse{Text: "reply:" + req.Msg}, nil
			}
		},
	}
	bot := telegram.NewBot(telegram.Config{BotToken: "123456:ABC-token"}, pipe, http.DefaultClient)
	srv := New(Options{
		BotToken: "123456:ABC-token",
		Pinger:   pinger,
		Memos:    mc,
		Pipeline: pipe,
		Bot:      bot,
	})
	h := srv.Handler()

	// GET /
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/", nil))
	if rec.Code != 200 || rec.Body.String() != "Hello rachibot" {
		t.Fatalf("GET / = (%d, %q)", rec.Code, rec.Body.String())
	}

	// POST / with X-Images
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader(`{"msg":"img"}`)))
	if rec.Code != 200 || rec.Header().Get("X-Images") != "1" {
		t.Fatalf("POST / img = (%d, X-Images=%q)", rec.Code, rec.Header().Get("X-Images"))
	}

	// POST / with HTTPError
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader(`{"msg":"err"}`)))
	if rec.Code != 404 || rec.Body.String() != "not found" {
		t.Fatalf("POST / err = (%d, %q)", rec.Code, rec.Body.String())
	}

	// POST / with JSON-wrapped error returns plain text, never JSON
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader(`{"msg":"json-err"}`)))
	if rec.Code != 503 || rec.Body.String() != "upstream busy" || !strings.HasPrefix(rec.Header().Get("Content-Type"), "text/plain") {
		t.Fatalf("POST / json-err = (%d, ct=%q, body=%q)", rec.Code, rec.Header().Get("Content-Type"), rec.Body.String())
	}

	// POST /<BOT_TOKEN> with colon in path
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/123456:ABC-token", strings.NewReader(`{"update_id":1}`)))
	if rec.Code != 200 {
		t.Fatalf("telegram webhook = %d, want 200", rec.Code)
	}

	// POST /memos async comment
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/memos", strings.NewReader(`{
		"creator":"u1",
		"activityType":"memos.memo.created",
		"memo":{"name":"memos/m1","content":"/ping"}
	}`)))
	if rec.Code != 200 {
		t.Fatalf("memos webhook = %d, want 200", rec.Code)
	}

	select {
	case <-commentDone:
	case <-time.After(time.Second):
		t.Fatal("timed out waiting for memos webhook comment")
	}
	srv.Wait()

	mu.Lock()
	defer mu.Unlock()
	if commentPosted != "reply:ping" {
		t.Fatalf("commentPosted = %q, want %q", commentPosted, "reply:ping")
	}
}

func TestServerCommandBodyFormats(t *testing.T) {
	var got model.Request
	pipe := &stubPipeline{
		fn: func(_ context.Context, req model.Request) (model.Response, error) {
			got = req
			return model.TextResponse{Text: "ok"}, nil
		},
	}
	srv := New(Options{
		Pipeline: pipe,
	})
	h := srv.Handler()

	want := model.Request{
		QQ:    "10001",
		Group: "20002",
		Msg:   "/gpt 你好 world",
		Ref:   "quoted text",
		Image: "https://example.com/pic.png",
	}

	// application/x-www-form-urlencoded
	formVals := url.Values{
		"qq":    {want.QQ},
		"group": {want.Group},
		"msg":   {want.Msg},
		"ref":   {want.Ref},
		"image": {want.Image},
	}
	req := httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader(formVals.Encode()))
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded; charset=utf-8")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || rec.Body.String() != "ok" || !reflect.DeepEqual(got, want) {
		t.Fatalf("urlencoded = (%d, %q, req=%+v), want 200 ok %+v", rec.Code, rec.Body.String(), got, want)
	}

	// multipart/form-data
	got = model.Request{}
	var mpBuf bytes.Buffer
	mw := multipart.NewWriter(&mpBuf)
	for k, v := range map[string]string{
		"qq":    want.QQ,
		"group": want.Group,
		"msg":   want.Msg,
		"ref":   want.Ref,
		"image": want.Image,
	} {
		if err := mw.WriteField(k, v); err != nil {
			t.Fatal(err)
		}
	}
	if err := mw.Close(); err != nil {
		t.Fatal(err)
	}
	req = httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", &mpBuf)
	req.Header.Set("Content-Type", mw.FormDataContentType())
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || rec.Body.String() != "ok" || !reflect.DeepEqual(got, want) {
		t.Fatalf("multipart = (%d, %q, req=%+v), want 200 ok %+v", rec.Code, rec.Body.String(), got, want)
	}

	// application/json; charset=utf-8
	got = model.Request{}
	jsonPayload, err := json.Marshal(want)
	if err != nil {
		t.Fatal(err)
	}
	req = httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", bytes.NewReader(jsonPayload))
	req.Header.Set("Content-Type", "application/json; charset=utf-8")
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || rec.Body.String() != "ok" || !reflect.DeepEqual(got, want) {
		t.Fatalf("json = (%d, %q, req=%+v), want 200 ok %+v", rec.Code, rec.Body.String(), got, want)
	}

	// Unsupported media type
	req = httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader("plain"))
	req.Header.Set("Content-Type", "text/plain")
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusUnsupportedMediaType {
		t.Fatalf("text/plain status = %d, want 415", rec.Code)
	}

	// Invalid JSON
	req = httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader("{bad"))
	req.Header.Set("Content-Type", "application/json")
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusBadRequest {
		t.Fatalf("invalid json status = %d, want 400", rec.Code)
	}

	// multipart/form-data binary image file upload -> raw ImageData + ImageMIME (no base64 round-trip)
	got = model.Request{}
	var fileBuf bytes.Buffer
	fmw := multipart.NewWriter(&fileBuf)
	if err := fmw.WriteField("msg", "/g describe"); err != nil {
		t.Fatal(err)
	}
	fw, err := fmw.CreateFormFile("image", "pic.png")
	if err != nil {
		t.Fatal(err)
	}
	pngBytes := []byte{0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A}
	if _, err := fw.Write(pngBytes); err != nil {
		t.Fatal(err)
	}
	if err := fmw.Close(); err != nil {
		t.Fatal(err)
	}
	req = httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", &fileBuf)
	req.Header.Set("Content-Type", fmw.FormDataContentType())
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK || !bytes.Equal(got.ImageData, pngBytes) || got.ImageMIME != "image/png" {
		t.Fatalf("multipart file upload = (%d, len=%d, mime=%q), want 200 png", rec.Code, len(got.ImageData), got.ImageMIME)
	}
}

func TestServerOptionalAuth(t *testing.T) {
	pipe := &stubPipeline{
		fn: func(_ context.Context, _ model.Request) (model.Response, error) {
			return model.TextResponse{Text: "ok"}, nil
		},
	}
	bot := telegram.NewBot(telegram.Config{BotToken: "123:tok"}, pipe, http.DefaultClient)
	srv := New(Options{
		BotToken:              "123:tok",
		APIToken:              "secret-api",
		TelegramWebhookSecret: "secret-tg",
		MemosWebhookSecret:    "secret-memo",
		Pipeline:              pipe,
		Bot:                   bot,
	})
	h := srv.Handler()

	// POST / requires Bearer token when APIToken is configured.
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader(`{"msg":"ping"}`)))
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("unauthed POST / = %d, want 401", rec.Code)
	}

	req := httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader(`{"msg":"ping"}`))
	req.Header.Set("Authorization", "Bearer secret-api")
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("authed POST / = %d, want 200", rec.Code)
	}

	// Telegram webhook validates X-Telegram-Bot-Api-Secret-Token.
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/123:tok", strings.NewReader(`{"update_id":1}`)))
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("unauthed telegram webhook = %d, want 401", rec.Code)
	}

	// Memos webhook validates X-Memos-Secret or Bearer.
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/memos", strings.NewReader(`{"activityType":"noop"}`)))
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("unauthed memos webhook = %d, want 401", rec.Code)
	}
}

func TestServerReadyz(t *testing.T) {
	pinger := &stubPinger{}
	pipe := &stubPipeline{}
	srv := New(Options{
		Pinger:   pinger,
		Pipeline: pipe,
	})
	h := srv.Handler()

	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/readyz", nil))
	if rec.Code != http.StatusOK || rec.Body.String() != "ok" {
		t.Fatalf("healthy /readyz = (%d, %q), want 200 ok", rec.Code, rec.Body.String())
	}

	pinger.pingErr = errors.New("connection refused")
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/readyz", nil))
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("unhealthy /readyz = %d, want 503", rec.Code)
	}
}

func TestHTTPStatusForError(t *testing.T) {
	cases := []struct {
		name string
		err  error
		want int
	}{
		{name: "http error", err: model.NewHTTPError(http.StatusTeapot, "teapot"), want: http.StatusTeapot},
		{name: "invalid input", err: model.ErrBadInput("bad"), want: http.StatusBadRequest},
		{name: "forbidden", err: model.ErrDenied("denied"), want: http.StatusForbidden},
		{name: "not found", err: model.ErrMissing("missing"), want: http.StatusNotFound},
		{name: "unprocessable", err: model.ErrUnprocessableEntity("compile"), want: http.StatusUnprocessableEntity},
		{name: "unavailable", err: model.ErrServiceUnavailable("down"), want: http.StatusServiceUnavailable},
		{name: "generic", err: errors.New("boom"), want: http.StatusInternalServerError},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := httpStatusForError(tc.err); got != tc.want {
				t.Fatalf("httpStatusForError(%v) = %d, want %d", tc.err, got, tc.want)
			}
		})
	}
}

func TestMemosWebhookIdempotentDeduplication(t *testing.T) {
	var calls atomic.Int32
	pipe := &stubPipeline{
		fn: func(context.Context, model.Request) (model.Response, error) {
			calls.Add(1)
			return model.TextResponse{Text: "ok"}, nil
		},
	}
	srv := New(Options{Pipeline: pipe})
	h := srv.Handler()

	send := func(name string) {
		body := `{"creator":"users/1","activityType":"memos.memo.created","memo":{"name":"` + name + `","content":"//g hello"}}`
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/memos", strings.NewReader(body)))
		if rec.Code != http.StatusOK {
			t.Fatalf("memos webhook status = %d, want 200", rec.Code)
		}
	}

	send("memos/101")
	send("memos/101")
	send("memos/102")
	srv.Wait()

	if got := calls.Load(); got != 2 {
		t.Fatalf("pipeline Handle calls = %d, want 2 (duplicate memos/101 suppressed)", got)
	}
}

func TestServerOTelFilterAndLowCardinalitySpans(t *testing.T) {
	exp := tracetest.NewInMemoryExporter()
	tp := sdktrace.NewTracerProvider(sdktrace.WithSyncer(exp))
	prevTP := otel.GetTracerProvider()
	otel.SetTracerProvider(tp)
	defer func() {
		otel.SetTracerProvider(prevTP)
		_ = tp.Shutdown(context.Background())
	}()

	bot := telegram.NewBot(telegram.Config{BotToken: "123456:SECRET_BOT_TOKEN"}, &stubPipeline{}, http.DefaultClient)
	srv := New(Options{
		BotToken: "123456:SECRET_BOT_TOKEN",
		Pipeline: &stubPipeline{},
		Bot:      bot,
	})
	h := srv.Handler()

	// Near-miss bot token path must NOT create any OTel span or leak token.
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/123456:SECRET_BOT_TOKEN/extra", nil))

	// Arbitrary unmatched 404 probe path must use low-cardinality method-only span name.
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodGet, "/wp-login.php", nil))

	spans := exp.GetSpans()
	if len(spans) != 1 {
		t.Fatalf("expected exactly 1 recorded span (token path filtered), got %d", len(spans))
	}
	if spans[0].Name != http.MethodGet {
		t.Fatalf("span name = %q, want %q (no raw path cardinality)", spans[0].Name, http.MethodGet)
	}
}

func TestServerSecurityHeadersAndWebhookBodyBounds(t *testing.T) {
	bot := telegram.NewBot(telegram.Config{BotToken: "123:tok"}, &stubPipeline{}, &http.Client{Timeout: time.Second})
	srv := New(Options{
		BotToken: "123:tok",
		Pipeline: &stubPipeline{},
		Bot:      bot,
	})
	h := srv.Handler()

	// Uniform X-Content-Type-Options: nosniff on health and webhook responses.
	for _, tc := range []struct {
		method string
		path   string
		body   string
	}{
		{http.MethodGet, "/", ""},
		{http.MethodGet, "/readyz", ""},
		{http.MethodPost, "/memos", `{"activityType":"noop"}`},
	} {
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), tc.method, tc.path, strings.NewReader(tc.body)))
		if got := rec.Header().Get("X-Content-Type-Options"); got != "nosniff" {
			t.Fatalf("%s %s X-Content-Type-Options = %q, want nosniff", tc.method, tc.path, got)
		}
	}

	// Oversized webhook payloads (>12 MiB) must return 413 Request Entity Too Large.
	oversized := `{"memo":{"content":"` + strings.Repeat("a", maxRequestBodyBytes) + `"}}`
	for _, path := range []string{"/memos", "/123:tok"} {
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, path, strings.NewReader(oversized)))
		if rec.Code != http.StatusRequestEntityTooLarge {
			t.Fatalf("POST %s oversized status = %d, want 413", path, rec.Code)
		}
	}
}

func TestServerFormRefAuthorAndImagesProtocol(t *testing.T) {
	var captured []model.Request
	pipe := &stubPipeline{
		fn: func(_ context.Context, req model.Request) (model.Response, error) {
			captured = append(captured, req)
			if req.Msg == "draw" {
				return model.ImagesResponse{
					URLs: []string{"https://img.example/1.png"},
					Text: "ignored over HTTP",
				}, nil
			}
			return model.TextResponse{Text: "ok"}, nil
		},
	}
	srv := New(Options{Pipeline: pipe})
	h := srv.Handler()

	// 1. urlencoded form preserves ref_author
	formReq := httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader("qq=1&msg=hi&ref=orig&ref_author=Alice"))
	formReq.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, formReq)
	if rec.Code != http.StatusOK {
		t.Fatalf("form status = %d, want 200", rec.Code)
	}

	// 2. multipart form preserves ref_author and ImagesResponse stays pure URLs + X-Images
	body := "--b1\r\nContent-Disposition: form-data; name=\"msg\"\r\n\r\ndraw\r\n" +
		"--b1\r\nContent-Disposition: form-data; name=\"ref_author\"\r\n\r\nBob\r\n--b1--\r\n"
	mpReq := httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader(body))
	mpReq.Header.Set("Content-Type", "multipart/form-data; boundary=b1")
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, mpReq)
	if rec.Code != http.StatusOK || rec.Header().Get("X-Images") != "1" || rec.Body.String() != "https://img.example/1.png" {
		t.Fatalf("multipart ImagesResponse = (%d, X-Images=%q, body=%q)", rec.Code, rec.Header().Get("X-Images"), rec.Body.String())
	}

	if len(captured) != 2 || captured[0].RefAuthor != "Alice" || captured[1].RefAuthor != "Bob" {
		t.Fatalf("unexpected captured RefAuthors: %+v", captured)
	}
}

func TestWave2ServerEdgeFixes(t *testing.T) {
	t.Run("nil pipeline and nil Response are guarded", func(t *testing.T) {
		srvNilPipe := New(Options{})
		hNilPipe := srvNilPipe.Handler()

		rec := httptest.NewRecorder()
		hNilPipe.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader(`{"msg":"hi"}`)))
		if rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("nil pipeline POST / = %d, want 503", rec.Code)
		}

		rec = httptest.NewRecorder()
		hNilPipe.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/memos", strings.NewReader(`{"activityType":"memos.memo.created","memo":{"name":"memos/1","content":"/ping"}}`)))
		if rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("nil pipeline dispatched POST /memos = %d, want 503", rec.Code)
		}

		rec = httptest.NewRecorder()
		hNilPipe.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/memos", strings.NewReader(`{"activityType":"noop"}`)))
		if rec.Code != http.StatusOK {
			t.Fatalf("nil pipeline noop POST /memos = %d, want 200", rec.Code)
		}

		srvNilResp := New(Options{
			Pipeline: &stubPipeline{
				fn: func(context.Context, model.Request) (model.Response, error) {
					return nil, nil
				},
			},
		})
		rec = httptest.NewRecorder()
		srvNilResp.Handler().ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/", strings.NewReader(`{"msg":"hi"}`)))
		if rec.Code != http.StatusOK || rec.Body.Len() != 0 || !strings.HasPrefix(rec.Header().Get("Content-Type"), "text/plain") {
			t.Fatalf("nil Response POST / = (%d, ct=%q, body=%q)", rec.Code, rec.Header().Get("Content-Type"), rec.Body.String())
		}
	})

	t.Run("invalid bot tokens do not panic Handler and preserve /memos route", func(t *testing.T) {
		bot := telegram.NewBot(telegram.Config{}, &stubPipeline{}, http.DefaultClient)
		for _, tok := range []string{"memos", "has space", "has\ttab", "has/slash", "has{brace", "has}brace"} {
			srv := New(Options{BotToken: tok, Bot: bot, Pipeline: &stubPipeline{}})
			h := srv.Handler()
			rec := httptest.NewRecorder()
			h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/memos", strings.NewReader(`{"activityType":"noop"}`)))
			if rec.Code != http.StatusOK {
				t.Fatalf("token %q broke /memos route: status=%d", tok, rec.Code)
			}
		}
	})

	t.Run("dispatched memos webhook requires non-empty memo name", func(t *testing.T) {
		var calls atomic.Int32
		srv := New(Options{
			Pipeline: &stubPipeline{
				fn: func(context.Context, model.Request) (model.Response, error) {
					calls.Add(1)
					return model.TextResponse{Text: "ok"}, nil
				},
			},
		})
		h := srv.Handler()
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, httptest.NewRequestWithContext(t.Context(), http.MethodPost, "/memos", strings.NewReader(`{"activityType":"memos.memo.created","memo":{"name":"","content":"/ping"}}`)))
		if rec.Code != http.StatusBadRequest {
			t.Fatalf("empty memo.name status = %d, want 400", rec.Code)
		}
		srv.Wait()
		if calls.Load() != 0 {
			t.Fatalf("expected 0 pipeline calls for empty memo.name, got %d", calls.Load())
		}
	})
}
