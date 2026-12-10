// Package server exposes HTTP routes and webhooks for rachibot.
package server

import (
	"context"
	"crypto/subtle"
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
	"time"
	"unicode"

	"github.com/xqm32/rachibot/internal/bg"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/telegram"
	"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

var serverTracer = otel.Tracer("rachibot/server")

const (
	maxRequestBodyBytes = 12 << 20 // 12 MiB
	maxServerBGJobs     = 64
	webhookDedupTTL     = 10 * time.Minute
	webhookDedupMaxKeys = 4096
)

// PipelineHandler evaluates a rachibot Request.
type PipelineHandler interface {
	Handle(ctx context.Context, req model.Request) (model.Response, error)
}

// HealthPinger checks dependency readiness.
type HealthPinger interface {
	Ping(ctx context.Context) error
}

// MemoCommenter defines the Memos comment operation required by webhook callbacks.
type MemoCommenter interface {
	CreateComment(ctx context.Context, name, content string) error
}

// TelegramWebhookHandler handles decoded Telegram updates non-blockingly.
type TelegramWebhookHandler interface {
	TryHandleUpdate(ctx context.Context, upd telegram.Update) bool
}

// Options configures an HTTP Server.
type Options struct {
	BotToken              string
	APIToken              string
	TelegramWebhookSecret string
	MemosWebhookSecret    string
	Pinger                HealthPinger
	Memos                 MemoCommenter
	Pipeline              PipelineHandler
	Bot                   TelegramWebhookHandler
	BaseContext           context.Context
}

// Server exposes the HTTP endpoints for rachibot using stdlib net/http.
type Server struct {
	botToken              string
	apiToken              string
	telegramWebhookSecret string
	memosWebhookSecret    string
	pinger                HealthPinger
	memos                 MemoCommenter
	pipeline              PipelineHandler
	bot                   TelegramWebhookHandler
	pool                  *bg.Pool
	dedup                 *bg.Deduper
}

// New constructs an HTTP Server.
func New(opts Options) *Server {
	return &Server{
		botToken:              opts.BotToken,
		apiToken:              opts.APIToken,
		telegramWebhookSecret: opts.TelegramWebhookSecret,
		memosWebhookSecret:    opts.MemosWebhookSecret,
		pinger:                opts.Pinger,
		memos:                 opts.Memos,
		pipeline:              opts.Pipeline,
		bot:                   opts.Bot,
		pool:                  bg.New(opts.BaseContext, maxServerBGJobs, 10*time.Minute),
		dedup:                 bg.NewDeduper(webhookDedupTTL, webhookDedupMaxKeys),
	}
}

// Close stops admitting new detached webhook tasks.
func (s *Server) Close() {
	s.pool.Close()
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
	mux.HandleFunc("POST /memos", s.handleMemosWebhook)
	if s.botToken != "" && s.bot != nil {
		if isValidBotWebhookToken(s.botToken) {
			mux.HandleFunc("POST /"+s.botToken, s.handleTelegramWebhook)
		} else {
			slog.Warn("skipping invalid telegram webhook bot token route")
		}
	}
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("X-Content-Type-Options", "nosniff")
		mux.ServeHTTP(w, r)
	})
	return otelhttp.NewHandler(handler, "rachibot.http",
		otelhttp.WithFilter(func(r *http.Request) bool {
			if r.Method == http.MethodGet && (r.URL.Path == "/" || r.URL.Path == "/readyz") {
				return false
			}
			if s.botToken != "" && strings.Contains(r.URL.Path, s.botToken) {
				return false
			}
			return true
		}),
		otelhttp.WithSpanNameFormatter(func(_ string, r *http.Request) string {
			if r.Pattern != "" {
				return r.Pattern
			}
			return r.Method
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
	if !authorizeBearer(r, s.apiToken) {
		http.Error(w, "unauthorized", http.StatusUnauthorized)
		return
	}

	req, bodyFormat, err := decodeCommandRequest(w, r)
	if bodyFormat != "" {
		trace.SpanFromContext(r.Context()).SetAttributes(attribute.String("http.request.body_format", bodyFormat))
	}
	if err != nil {
		slog.WarnContext(r.Context(), "decode command request failed", "format", bodyFormat, "err", err)
		switch {
		case isMaxBytesError(err):
			http.Error(w, "request body too large", http.StatusRequestEntityTooLarge)
		default:
			if he, ok := errors.AsType[*model.HTTPError](err); ok {
				http.Error(w, model.UserErrorMessage(he), he.Code)
				return
			}
			http.Error(w, "invalid request body", http.StatusBadRequest)
		}
		return
	}

	span := trace.SpanFromContext(r.Context())
	if s.pipeline == nil {
		http.Error(w, "pipeline unavailable", http.StatusServiceUnavailable)
		return
	}
	resp, err := s.pipeline.Handle(r.Context(), req)
	if err != nil {
		code := httpStatusForError(err)
		span.SetAttributes(
			attribute.Int("rachibot.http.status", code),
			attribute.String("rachibot.response.type", "error"),
		)
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		w.WriteHeader(code)
		_, _ = w.Write([]byte(model.UserErrorMessage(err))) //nolint:gosec // G705: text/plain response with X-Content-Type-Options: nosniff set by middleware
		return
	}

	span.SetAttributes(attribute.Int("rachibot.http.status", http.StatusOK))
	switch res := resp.(type) {
	case model.JSONResponse:
		span.SetAttributes(attribute.String("rachibot.response.type", "json"))
		w.Header().Set("Content-Type", "application/json; charset=utf-8")
		if err := json.NewEncoder(w).Encode(res.Value); err != nil {
			slog.ErrorContext(r.Context(), "encode json response failed", "err", err)
		}
	case model.ImagesResponse:
		span.SetAttributes(
			attribute.String("rachibot.response.type", "images"),
			attribute.Int("rachibot.response.images", len(res.URLs)),
		)
		if len(res.URLs) > 0 {
			w.Header().Set("X-Images", strconv.Itoa(len(res.URLs)))
		}
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		_, _ = w.Write([]byte(strings.Join(res.URLs, "\n")))
	case model.TextResponse:
		span.SetAttributes(attribute.String("rachibot.response.type", "text"))
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		_, _ = w.Write([]byte(res.Text)) //nolint:gosec // G705: text/plain response with X-Content-Type-Options: nosniff set by middleware
	case nil:
		span.SetAttributes(attribute.String("rachibot.response.type", "empty"))
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
	}
}

func (s *Server) handleTelegramWebhook(w http.ResponseWriter, r *http.Request) {
	if s.telegramWebhookSecret != "" && !secretEquals(r.Header.Get("X-Telegram-Bot-Api-Secret-Token"), s.telegramWebhookSecret) {
		http.Error(w, "unauthorized", http.StatusUnauthorized)
		return
	}

	ctx, span := serverTracer.Start(r.Context(), "telegram.webhook", trace.WithSpanKind(trace.SpanKindServer))
	defer span.End()

	upd, err := decodeJSONBody[telegram.Update](w, r, maxRequestBodyBytes)
	if err != nil {
		slog.WarnContext(ctx, "invalid telegram webhook update", "err", err)
		if isMaxBytesError(err) {
			http.Error(w, "request body too large", http.StatusRequestEntityTooLarge)
			return
		}
		http.Error(w, "invalid telegram update", http.StatusBadRequest)
		return
	}
	if !s.bot.TryHandleUpdate(ctx, upd) {
		http.Error(w, "too many concurrent webhook tasks", http.StatusServiceUnavailable)
		return
	}
	w.WriteHeader(http.StatusOK)
}

type memosWebhookPayload struct {
	Creator string `json:"creator"`
	Memo    struct {
		Name    string `json:"name"`
		Content string `json:"content"`
	} `json:"memo"`
	ActivityType string `json:"activityType"`
}

func (s *Server) handleMemosWebhook(w http.ResponseWriter, r *http.Request) {
	if s.memosWebhookSecret != "" &&
		!authorizeBearer(r, s.memosWebhookSecret) &&
		!secretEquals(r.Header.Get("X-Memos-Secret"), s.memosWebhookSecret) {
		http.Error(w, "unauthorized", http.StatusUnauthorized)
		return
	}

	payload, err := decodeJSONBody[memosWebhookPayload](w, r, maxRequestBodyBytes)
	if err != nil {
		slog.WarnContext(r.Context(), "invalid memos webhook payload", "err", err)
		if isMaxBytesError(err) {
			http.Error(w, "request body too large", http.StatusRequestEntityTooLarge)
			return
		}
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
		if strings.TrimSpace(payload.Memo.Name) == "" {
			http.Error(w, "missing memo name", http.StatusBadRequest)
			return
		}
		dedupKey := payload.ActivityType + ":" + payload.Memo.Name
		lease, claimed := s.dedup.Claim(dedupKey)
		if !claimed {
			trace.SpanFromContext(r.Context()).SetAttributes(attribute.Bool("rachibot.memo.duplicate", true))
			w.Header().Set("Content-Type", "application/json; charset=utf-8")
			_, _ = w.Write([]byte(`{"code":0}`))
			return
		}
		if s.pipeline == nil {
			lease.Release()
			http.Error(w, "pipeline unavailable", http.StatusServiceUnavailable)
			return
		}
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
				text := model.ResponseText(resp)
				if err != nil {
					text = model.UserErrorMessage(err)
				}
				if s.memos != nil {
					if cErr := s.memos.CreateComment(bgCtx, payload.Memo.Name, text); cErr != nil {
						slog.ErrorContext(bgCtx, "memos comment failed", "memo", payload.Memo.Name, "err", cErr)
					}
				}
			},
		)
		if !started {
			lease.Release()
			http.Error(w, "too many concurrent webhook tasks", http.StatusServiceUnavailable)
			return
		}
	}

	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	_, _ = w.Write([]byte(`{"code":0}`))
}

func decodeJSONBody[T any](w http.ResponseWriter, r *http.Request, maxBytes int64) (T, error) {
	r.Body = http.MaxBytesReader(w, r.Body, maxBytes)
	var v T
	if err := json.NewDecoder(r.Body).Decode(&v); err != nil {
		return v, err
	}
	return v, nil
}

func isValidBotWebhookToken(token string) bool {
	if token == "" || token == "memos" {
		return false
	}
	if strings.ContainsAny(token, "/{}") {
		return false
	}
	return !strings.ContainsFunc(token, unicode.IsSpace)
}

func authorizeBearer(r *http.Request, want string) bool {
	if want == "" {
		return true
	}
	auth := r.Header.Get("Authorization")
	const prefix = "Bearer "
	if len(auth) <= len(prefix) || !strings.EqualFold(auth[:len(prefix)], prefix) {
		return false
	}
	return secretEquals(strings.TrimSpace(auth[len(prefix):]), want)
}

func secretEquals(got, want string) bool {
	if len(got) != len(want) {
		return false
	}
	return subtle.ConstantTimeCompare([]byte(got), []byte(want)) == 1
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
		var imageData []byte
		var imageMIME string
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
			case "qq", "group", "msg", "ref", "ref_author", "image":
				data, readErr := io.ReadAll(io.LimitReader(part, maxRequestBodyBytes))
				_ = part.Close()
				if readErr != nil {
					return model.Request{}, "multipart", readErr
				}
				if name == "image" && part.FileName() != "" {
					if len(imageData) == 0 {
						imageData = data
						imageMIME = detectImageMIME(part.Header.Get("Content-Type"), data)
					}
				} else if _, exists := values[name]; !exists {
					values.Set(name, string(data))
				}
			default:
				_ = part.Close()
			}
		}
		req := formToRequest(values)
		req.ImageData = imageData
		req.ImageMIME = imageMIME
		return req, "multipart", nil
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

func detectImageMIME(headerCT string, data []byte) string {
	mediaType := model.NormalizeMIME(headerCT)
	if !strings.HasPrefix(mediaType, "image/") {
		return http.DetectContentType(data)
	}
	return mediaType
}

func isMaxBytesError(err error) bool {
	_, ok := errors.AsType[*http.MaxBytesError](err)
	return ok
}

func formToRequest(values url.Values) model.Request {
	return model.Request{
		QQ:        values.Get("qq"),
		Group:     values.Get("group"),
		Msg:       values.Get("msg"),
		Ref:       values.Get("ref"),
		RefAuthor: values.Get("ref_author"),
		Image:     values.Get("image"),
	}
}

func httpStatusForError(err error) int {
	return model.ClassifyError(err).HTTPStatus
}
