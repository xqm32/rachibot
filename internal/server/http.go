// Package server exposes HTTP routes and webhooks for rachibot.
package server

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"mime"
	"mime/multipart"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/xqm32/rachibot/internal/bg"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telegram"
	"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

var serverTracer = otel.Tracer("rachibot/server")

const (
	maxRequestBodyBytes = 25 << 20 // 25 MiB
	proxyBufSize        = 32 * 1024
	maxServerBGJobs     = 64
)

var proxyBufPool = sync.Pool{
	New: func() any {
		b := make([]byte, proxyBufSize)
		return &b
	},
}

// PipelineHandler evaluates a rachibot Request.
type PipelineHandler interface {
	Handle(ctx context.Context, req model.Request) (model.Response, error)
}

// KVGetter defines the minimal KV lookup needed by HTTP handlers.
type KVGetter interface {
	Get(ctx context.Context, key string) (string, bool, error)
}

// HealthPinger checks dependency readiness.
type HealthPinger interface {
	Ping(ctx context.Context) error
}

// MemoCommenter defines the Memos comment operation required by webhook callbacks.
type MemoCommenter interface {
	CreateComment(ctx context.Context, name, content string) error
}

// TelegramWebhookHandler handles decoded Telegram updates.
type TelegramWebhookHandler interface {
	HandleUpdate(ctx context.Context, upd telegram.Update)
}

// Options configures an HTTP Server.
type Options struct {
	BotToken         string
	OpenRouterAPIKey string
	KV               KVGetter
	Pinger           HealthPinger
	Memos            MemoCommenter
	Pipeline         PipelineHandler
	Bot              TelegramWebhookHandler
	HTTPClient       *http.Client
	BaseContext      context.Context
}

// Server exposes the HTTP endpoints for rachibot using stdlib net/http.
type Server struct {
	botToken         string
	openRouterAPIKey string
	kv               KVGetter
	pinger           HealthPinger
	memos            MemoCommenter
	pipeline         PipelineHandler
	bot              TelegramWebhookHandler
	httpClient       *http.Client
	proxyURL         string
	pool             *bg.Pool
}

// New constructs an HTTP Server.
func New(opts Options) *Server {
	httpClient := opts.HTTPClient
	if httpClient == nil {
		httpClient = http.DefaultClient
	}
	pinger := opts.Pinger
	if pinger == nil && opts.KV != nil {
		if p, ok := opts.KV.(HealthPinger); ok {
			pinger = p
		}
	}
	return &Server{
		botToken:         opts.BotToken,
		openRouterAPIKey: opts.OpenRouterAPIKey,
		kv:               opts.KV,
		pinger:           pinger,
		memos:            opts.Memos,
		pipeline:         opts.Pipeline,
		bot:              opts.Bot,
		httpClient:       httpClient,
		proxyURL:         "https://openrouter.ai/api/v1/chat/completions",
		pool:             bg.New(opts.BaseContext, maxServerBGJobs, 10*time.Minute),
	}
}

// SetBaseContext sets the parent lifecycle context for detached webhook goroutines.
func (s *Server) SetBaseContext(ctx context.Context) {
	s.pool.SetBaseContext(ctx)
}

// Wait blocks until all detached webhook tasks complete.
func (s *Server) Wait() {
	s.pool.Wait()
}

// Handler returns the configured http.Handler with Go 1.22+ method-aware routing.
func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /{$}", s.handleHealth)
	mux.HandleFunc("GET /readyz", s.handleReady)
	mux.HandleFunc("POST /{$}", s.handleCommand)
	mux.HandleFunc("POST /api/v1/chat/completions", s.handleOpenRouterProxy)
	mux.HandleFunc("POST /memos", s.handleMemosWebhook)
	if s.botToken != "" && s.bot != nil {
		mux.HandleFunc("POST /"+s.botToken, s.handleTelegramWebhook)
	}
	return otelhttp.NewHandler(mux, "rachibot.http",
		otelhttp.WithFilter(func(r *http.Request) bool {
			if r.Method == http.MethodGet && (r.URL.Path == "/" || r.URL.Path == "/readyz") {
				return false
			}
			if s.botToken != "" && r.URL.Path == "/"+s.botToken {
				return false
			}
			return true
		}),
		otelhttp.WithSpanNameFormatter(func(_ string, r *http.Request) string {
			if r.Pattern != "" {
				return r.Pattern
			}
			return r.Method + " " + r.URL.Path
		}),
	)
}

func (s *Server) handleHealth(w http.ResponseWriter, _ *http.Request) {
	w.Header().Set("Content-Type", "text/plain; charset=utf-8")
	_, _ = w.Write([]byte("Hello rachibot"))
}

func (s *Server) handleReady(w http.ResponseWriter, r *http.Request) {
	if s.pinger != nil {
		pingCtx, cancel := context.WithTimeout(r.Context(), 2*time.Second)
		defer cancel()
		if err := s.pinger.Ping(pingCtx); err != nil {
			slog.WarnContext(r.Context(), "readiness check failed", "err", err)
			http.Error(w, "redis unavailable", http.StatusServiceUnavailable)
			return
		}
	}
	w.Header().Set("Content-Type", "text/plain; charset=utf-8")
	_, _ = w.Write([]byte("ok"))
}

func (s *Server) handleCommand(w http.ResponseWriter, r *http.Request) {
	req, bodyFormat, err := decodeCommandRequest(w, r)
	if bodyFormat != "" {
		trace.SpanFromContext(r.Context()).SetAttributes(attribute.String("http.request.body_format", bodyFormat))
	}
	if err != nil {
		slog.WarnContext(r.Context(), "decode command request failed", "format", bodyFormat, "err", err)
		var maxErr *http.MaxBytesError
		var he *model.HTTPError
		switch {
		case errors.As(err, &maxErr):
			http.Error(w, "request body too large", http.StatusRequestEntityTooLarge)
		case errors.As(err, &he):
			http.Error(w, model.UserErrorMessage(he), he.Code)
		default:
			http.Error(w, "invalid request body", http.StatusBadRequest)
		}
		return
	}

	span := trace.SpanFromContext(r.Context())
	resp, err := s.pipeline.Handle(r.Context(), req)
	if err != nil {
		code := httpStatusForError(err)
		span.SetAttributes(
			attribute.Int("rachibot.http.status", code),
			attribute.String("rachibot.response.type", "error"),
		)
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		w.Header().Set("X-Content-Type-Options", "nosniff")
		w.WriteHeader(code)
		_, _ = w.Write([]byte(model.UserErrorMessage(err))) //nolint:gosec // G705: text/plain response with X-Content-Type-Options: nosniff
		return
	}

	span.SetAttributes(
		attribute.Int("rachibot.http.status", http.StatusOK),
		attribute.Int("rachibot.response.images", resp.Images),
	)
	if resp.Images > 0 {
		w.Header().Set("X-Images", strconv.Itoa(resp.Images))
	}
	if resp.JSON != nil {
		span.SetAttributes(attribute.String("rachibot.response.type", "json"))
		w.Header().Set("Content-Type", "application/json; charset=utf-8")
		if err := json.NewEncoder(w).Encode(resp.JSON); err != nil {
			slog.ErrorContext(r.Context(), "encode json response failed", "err", err)
		}
		return
	}
	span.SetAttributes(attribute.String("rachibot.response.type", "text"))
	w.Header().Set("Content-Type", "text/plain; charset=utf-8")
	w.Header().Set("X-Content-Type-Options", "nosniff")
	_, _ = w.Write([]byte(resp.Body))
}

func (s *Server) handleOpenRouterProxy(w http.ResponseWriter, r *http.Request) {
	enabled, ok, err := s.kv.Get(r.Context(), store.Key("$/api/v1/chat/completions"))
	if err != nil {
		slog.ErrorContext(r.Context(), "openrouter proxy kv check failed", "err", err)
		http.Error(w, model.UserErrorMessage(err), http.StatusInternalServerError)
		return
	}
	if ok && enabled == "false" {
		http.Error(w, "endpoint disabled", http.StatusForbidden)
		return
	}

	upReq, err := http.NewRequestWithContext(r.Context(), http.MethodPost, s.proxyURL, io.LimitReader(r.Body, maxRequestBodyBytes))
	if err != nil {
		slog.ErrorContext(r.Context(), "openrouter proxy build request failed", "err", err)
		http.Error(w, model.UserErrorMessage(err), http.StatusInternalServerError)
		return
	}
	upReq.Header.Set("Authorization", "Bearer "+s.openRouterAPIKey)
	upReq.Header.Set("Content-Type", "application/json")

	upResp, err := s.httpClient.Do(upReq)
	if err != nil {
		slog.ErrorContext(r.Context(), "openrouter proxy upstream request failed", "err", err)
		http.Error(w, model.UserErrorMessage(err), http.StatusBadGateway)
		return
	}
	defer func() { _ = upResp.Body.Close() }()

	if ct := upResp.Header.Get("Content-Type"); ct != "" {
		w.Header().Set("Content-Type", ct)
	}
	span := trace.SpanFromContext(r.Context())
	span.SetAttributes(attribute.Int("rachibot.proxy_status", upResp.StatusCode))
	w.WriteHeader(upResp.StatusCode)

	rc := http.NewResponseController(w)
	bufPtr := proxyBufPool.Get().(*[]byte)
	defer proxyBufPool.Put(bufPtr)
	buf := *bufPtr
	var totalBytes int64
	defer func() {
		span.SetAttributes(attribute.Int64("rachibot.proxy_bytes", totalBytes))
	}()
	for {
		n, readErr := upResp.Body.Read(buf)
		if n > 0 {
			totalBytes += int64(n)
			if _, writeErr := w.Write(buf[:n]); writeErr != nil {
				return
			}
			_ = rc.Flush()
		}
		if readErr != nil {
			return
		}
	}
}

func (s *Server) handleTelegramWebhook(w http.ResponseWriter, r *http.Request) {
	ctx, span := serverTracer.Start(r.Context(), "telegram.webhook")
	defer span.End()

	var upd telegram.Update
	if err := json.NewDecoder(io.LimitReader(r.Body, maxRequestBodyBytes)).Decode(&upd); err != nil {
		slog.WarnContext(ctx, "invalid telegram webhook update", "err", err)
		http.Error(w, "invalid telegram update", http.StatusBadRequest)
		return
	}
	s.bot.HandleUpdate(ctx, upd)
	w.WriteHeader(http.StatusOK)
}

func (s *Server) handleMemosWebhook(w http.ResponseWriter, r *http.Request) {
	var payload struct {
		Creator string `json:"creator"`
		Memo    struct {
			Name    string `json:"name"`
			Content string `json:"content"`
		} `json:"memo"`
		ActivityType string `json:"activityType"`
	}
	if err := json.NewDecoder(io.LimitReader(r.Body, maxRequestBodyBytes)).Decode(&payload); err != nil {
		slog.WarnContext(r.Context(), "invalid memos webhook payload", "err", err)
		http.Error(w, "invalid memos webhook", http.StatusBadRequest)
		return
	}

	dispatched := payload.ActivityType == "memos.memo.created" && strings.HasPrefix(payload.Memo.Content, "/")
	trace.SpanFromContext(r.Context()).SetAttributes(
		attribute.String("rachibot.memo", payload.Memo.Name),
		attribute.String("rachibot.memo.activity_type", payload.ActivityType),
		attribute.Bool("rachibot.memo.dispatched", dispatched),
	)
	if dispatched {
		started := s.pool.TrySpawn(
			r.Context(),
			serverTracer,
			"memos.webhook",
			[]attribute.KeyValue{attribute.String("rachibot.memo", payload.Memo.Name)},
			func(bgCtx context.Context) {
				resp, err := s.pipeline.Handle(bgCtx, model.Request{
					QQ:  payload.Creator,
					Msg: strings.TrimPrefix(payload.Memo.Content, "/"),
				})
				var text string
				switch {
				case err != nil:
					text = model.UserErrorMessage(err)
				case resp.JSON != nil:
					if raw, mErr := json.Marshal(resp.JSON); mErr == nil {
						text = string(raw)
					}
				default:
					text = resp.Body
				}
				if s.memos != nil {
					if cErr := s.memos.CreateComment(bgCtx, payload.Memo.Name, text); cErr != nil {
						slog.ErrorContext(bgCtx, "memos comment failed", "memo", payload.Memo.Name, "err", cErr)
					}
				}
			},
		)
		if !started {
			http.Error(w, "too many concurrent webhook tasks", http.StatusServiceUnavailable)
			return
		}
	}

	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	_, _ = w.Write([]byte(`{"code":0}`))
}

func decodeCommandRequest(w http.ResponseWriter, r *http.Request) (model.Request, string, error) {
	r.Body = http.MaxBytesReader(w, r.Body, maxRequestBodyBytes)

	var (
		mediaType string
		params    map[string]string
	)
	if ct := r.Header.Get("Content-Type"); ct != "" {
		var err error
		mediaType, params, err = mime.ParseMediaType(ct)
		if err != nil {
			return model.Request{}, "", err
		}
	}

	switch {
	case mediaType == "application/x-www-form-urlencoded":
		raw, err := io.ReadAll(r.Body)
		if err != nil {
			return model.Request{}, "form-urlencoded", err
		}
		values, err := url.ParseQuery(string(raw))
		if err != nil {
			return model.Request{}, "form-urlencoded", err
		}
		return formToRequest(values), "form-urlencoded", nil
	case mediaType == "multipart/form-data":
		boundary := params["boundary"]
		if boundary == "" {
			return model.Request{}, "multipart", errors.New("missing multipart boundary")
		}
		mr := multipart.NewReader(r.Body, boundary)
		values := make(url.Values)
		for {
			part, err := mr.NextPart()
			if errors.Is(err, io.EOF) {
				break
			}
			if err != nil {
				return model.Request{}, "multipart", err
			}
			name := part.FormName()
			switch name {
			case "qq", "group", "msg", "ref", "image":
				data, readErr := io.ReadAll(io.LimitReader(part, maxRequestBodyBytes))
				_ = part.Close()
				if readErr != nil {
					return model.Request{}, "multipart", readErr
				}
				if _, exists := values[name]; !exists {
					if name == "image" && part.FileName() != "" {
						values.Set(name, encodeUploadedImageDataURL(part.Header.Get("Content-Type"), data))
					} else {
						values.Set(name, string(data))
					}
				}
			default:
				_ = part.Close()
			}
		}
		return formToRequest(values), "multipart", nil
	case mediaType == "" || mediaType == "application/json" || strings.HasSuffix(mediaType, "+json"):
		var req model.Request
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			return model.Request{}, "json", err
		}
		return req, "json", nil
	default:
		return model.Request{}, "", model.NewHTTPError(http.StatusUnsupportedMediaType, "unsupported content type")
	}
}

func encodeUploadedImageDataURL(headerCT string, data []byte) string {
	mediaType := ""
	if headerCT != "" {
		if parsed, _, err := mime.ParseMediaType(headerCT); err == nil {
			mediaType = strings.ToLower(parsed)
		}
	}
	switch mediaType {
	case "image/jpg", "image/pjpeg":
		mediaType = "image/jpeg"
	case "image/x-png":
		mediaType = "image/png"
	}
	if !strings.HasPrefix(mediaType, "image/") {
		mediaType = http.DetectContentType(data)
	}
	return "data:" + mediaType + ";base64," + base64.StdEncoding.EncodeToString(data)
}

func formToRequest(values url.Values) model.Request {
	return model.Request{
		QQ:    values.Get("qq"),
		Group: values.Get("group"),
		Msg:   values.Get("msg"),
		Ref:   values.Get("ref"),
		Image: values.Get("image"),
	}
}

func httpStatusForError(err error) int {
	if he, ok := errors.AsType[*model.HTTPError](err); ok {
		return he.Code
	}
	switch {
	case errors.Is(err, model.ErrInvalidInput):
		return http.StatusBadRequest
	case errors.Is(err, model.ErrForbidden):
		return http.StatusForbidden
	case errors.Is(err, model.ErrNotFound):
		return http.StatusNotFound
	case errors.Is(err, model.ErrUnprocessable):
		return http.StatusUnprocessableEntity
	case errors.Is(err, model.ErrUnavailable):
		return http.StatusServiceUnavailable
	default:
		return http.StatusInternalServerError
	}
}
