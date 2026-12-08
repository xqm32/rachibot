// Package telegram implements the Telegram Bot API webhook and long-polling client.
package telegram

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"mime/multipart"
	"net/http"
	"net/url"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

var telegramTracer = otel.Tracer("rachibot/telegram")

const (
	maxMessageRunes      = 4096
	maxTelegramRespBytes = 25 << 20 // 25 MiB
	maxBotBGJobs         = 64
)

var (
	xCmdRe    = regexp.MustCompile(`(?s)^/x(?:@\S+)?\s*(.*)$`)
	cardCmdRe = regexp.MustCompile(`(?s)^/(7s|card)(?:@\S+)?\s*(.*)$`)
)

// Handler evaluates a rachibot Request.
type Handler interface {
	Handle(ctx context.Context, req model.Request) (model.Response, error)
}

// Update represents an incoming Telegram Bot API update.
type Update struct {
	UpdateID int64    `json:"update_id"`
	Message  *Message `json:"message,omitempty"`
}

// Message represents a Telegram message.
type Message struct {
	MessageID      int64    `json:"message_id"`
	From           *User    `json:"from,omitempty"`
	Chat           Chat     `json:"chat"`
	Text           string   `json:"text,omitempty"`
	ReplyToMessage *Message `json:"reply_to_message,omitempty"`
}

// User represents a Telegram user.
type User struct {
	ID int64 `json:"id"`
}

// Chat represents a Telegram chat.
type Chat struct {
	ID int64 `json:"id"`
}

// Config holds settings required by the Telegram Bot client.
type Config struct {
	BotToken      string
	FuzzyMatchURL string
	CER           string
	BaseContext   context.Context
}

// Bot handles Telegram webhook updates and long polling via the official Bot HTTP API.
type Bot struct {
	token      string
	apiBase    string
	cfg        Config
	handler    Handler
	httpClient *http.Client
	baseCtx    context.Context
	sem        chan struct{}
	wg         sync.WaitGroup
}

// NewBot constructs a Telegram Bot client.
func NewBot(cfg Config, handler Handler, httpClient *http.Client) *Bot {
	if httpClient == nil {
		httpClient = http.DefaultClient
	}
	baseCtx := cfg.BaseContext
	if baseCtx == nil {
		baseCtx = context.Background()
	}
	return &Bot{
		token:      cfg.BotToken,
		apiBase:    "https://api.telegram.org/bot" + cfg.BotToken,
		cfg:        cfg,
		handler:    handler,
		httpClient: httpClient,
		baseCtx:    baseCtx,
		sem:        make(chan struct{}, maxBotBGJobs),
	}
}

// SetBaseContext sets the parent lifecycle context for spawned async handlers.
func (b *Bot) SetBaseContext(ctx context.Context) {
	if ctx != nil {
		b.baseCtx = ctx
	}
}

// Wait blocks until all in-flight asynchronous update handlers finish.
func (b *Bot) Wait() {
	b.wg.Wait()
}

// HandleUpdate routes a single Telegram Update to /7s, /card, or /x handlers.
func (b *Bot) HandleUpdate(ctx context.Context, upd Update) {
	if upd.Message == nil || upd.Message.Text == "" {
		return
	}
	msg := upd.Message
	text := msg.Text

	if m := cardCmdRe.FindStringSubmatch(text); m != nil {
		cmdName, args := m[1], strings.TrimSpace(m[2])
		if err := b.sendChatAction(ctx, msg.Chat.ID, "typing"); err != nil {
			slog.WarnContext(ctx, "telegram sendChatAction failed", "chat_id", msg.Chat.ID, "err", err)
		}
		b.spawn(ctx, "telegram.card", msg.Chat.ID, func(bgCtx context.Context) {
			if err := b.handleCard(bgCtx, msg.Chat.ID, cmdName == "7s", args); err != nil {
				if sendErr := b.sendMessage(bgCtx, msg.Chat.ID, err.Error()); sendErr != nil {
					slog.ErrorContext(bgCtx, "telegram send error reply failed", "chat_id", msg.Chat.ID, "err", sendErr)
				}
			}
		})
		return
	}

	if m := xCmdRe.FindStringSubmatch(text); m != nil {
		body := m[1]
		if err := b.sendChatAction(ctx, msg.Chat.ID, "typing"); err != nil {
			slog.WarnContext(ctx, "telegram sendChatAction failed", "chat_id", msg.Chat.ID, "err", err)
		}
		b.spawn(ctx, "telegram.x", msg.Chat.ID, func(bgCtx context.Context) {
			var qq string
			if msg.From != nil {
				qq = strconv.FormatInt(msg.From.ID, 10)
			}
			var ref string
			if msg.ReplyToMessage != nil {
				ref = msg.ReplyToMessage.Text
			}
			resp, err := b.handler.Handle(bgCtx, model.Request{
				QQ:    qq,
				Group: strconv.FormatInt(msg.Chat.ID, 10),
				Msg:   body,
				Ref:   ref,
			})
			if err != nil {
				if sendErr := b.sendMessage(bgCtx, msg.Chat.ID, err.Error()); sendErr != nil {
					slog.ErrorContext(bgCtx, "telegram send error reply failed", "chat_id", msg.Chat.ID, "err", sendErr)
				}
				return
			}
			if resp.Images > 0 {
				for _, imgURL := range strings.Split(resp.Body, "\n") {
					if imgURL != "" {
						if sendErr := b.sendPhotoURL(bgCtx, msg.Chat.ID, imgURL); sendErr != nil {
							slog.ErrorContext(bgCtx, "telegram sendPhotoURL failed", "chat_id", msg.Chat.ID, "err", sendErr)
						}
					}
				}
				return
			}
			out := resp.Body
			if resp.JSON != nil {
				if raw, mErr := json.Marshal(resp.JSON); mErr == nil {
					out = string(raw)
				}
			}
			if sendErr := b.sendMessage(bgCtx, msg.Chat.ID, out); sendErr != nil {
				slog.ErrorContext(bgCtx, "telegram sendMessage failed", "chat_id", msg.Chat.ID, "err", sendErr)
			}
		})
	}
}

func (b *Bot) spawn(ctx context.Context, name string, chatID int64, fn func(context.Context)) {
	if b.sem != nil {
		select {
		case b.sem <- struct{}{}:
		case <-ctx.Done():
			return
		}
	}
	parentLink := trace.LinkFromContext(ctx)
	base := b.baseCtx
	if base == nil {
		base = context.Background()
	}
	bgCtx, cancel := context.WithTimeout(base, 10*time.Minute)
	b.wg.Add(1)
	go func() {
		defer func() {
			if b.sem != nil {
				<-b.sem
			}
		}()
		defer b.wg.Done()
		defer cancel()
		bgCtx, span := telegramTracer.Start(bgCtx, name,
			trace.WithLinks(parentLink),
			trace.WithAttributes(attribute.Int64("telegram.chat_id", chatID)),
		)
		defer span.End()
		defer func() {
			if r := recover(); r != nil {
				slog.ErrorContext(bgCtx, "telegram handler panic", "chat_id", chatID, "panic", r)
			}
		}()
		fn(bgCtx)
	}()
}

// StartPolling runs long polling (getUpdates) until ctx is canceled.
func (b *Bot) StartPolling(ctx context.Context) error {
	if b.token == "" {
		return fmt.Errorf("BOT_TOKEN is not set")
	}
	var offset int64
	for {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		updates, err := b.getUpdates(ctx, offset, 30)
		if err != nil {
			if ctx.Err() != nil {
				return ctx.Err()
			}
			slog.ErrorContext(ctx, "telegram getUpdates failed", "err", err)
			timer := time.NewTimer(2 * time.Second)
			select {
			case <-ctx.Done():
				timer.Stop()
				return ctx.Err()
			case <-timer.C:
			}
			continue
		}
		for _, upd := range updates {
			if upd.UpdateID >= offset {
				offset = upd.UpdateID + 1
			}
			b.HandleUpdate(ctx, upd)
		}
	}
}

type cardRenderRequest struct {
	ID             int     `json:"id"`
	Version        string  `json:"version"`
	AuthorImageURL string  `json:"authorImageUrl"`
	AuthorName     string  `json:"authorName,omitempty"`
	RenderFormat   string  `json:"renderFormat"`
	RenderQuality  float64 `json:"renderQuality"`
	Language       string  `json:"language"`
	DisplayID      bool    `json:"displayId"`
}

func (b *Bot) handleCard(ctx context.Context, chatID int64, isCHS bool, args string) error {
	if b.cfg.FuzzyMatchURL == "" {
		return fmt.Errorf("FUZZY_MATCH_URL is not set")
	}
	fuzzy, err := b.fuzzyMatchCard(ctx, args)
	if err != nil {
		return err
	}
	if !fuzzy.Matched {
		if len(fuzzy.Fallback) == 0 {
			return fmt.Errorf("%s not found", args)
		}
		suggestions := make([]string, 0, len(fuzzy.Fallback))
		for _, pair := range fuzzy.Fallback {
			if isCHS && len(pair) > 0 {
				suggestions = append(suggestions, pair[0])
			} else if !isCHS && len(pair) > 1 {
				suggestions = append(suggestions, pair[1])
			}
		}
		return b.sendMessage(ctx, chatID, fmt.Sprintf("did you mean %s?", strings.Join(suggestions, ", ")))
	}

	id, err := strconv.Atoi(fuzzy.Query)
	if err != nil {
		return fmt.Errorf("invalid card id")
	}

	if err := b.sendChatAction(ctx, chatID, "upload_photo"); err != nil {
		slog.WarnContext(ctx, "telegram sendChatAction failed", "chat_id", chatID, "err", err)
	}

	imgBytes, err := b.renderCardImage(ctx, id, isCHS)
	if err != nil {
		return err
	}

	uploadCtx, uploadSpan := telegramTracer.Start(ctx, "telegram.card.upload",
		trace.WithAttributes(
			attribute.Int64("telegram.chat_id", chatID),
			attribute.Int("file.bytes", len(imgBytes)),
		),
	)
	err = b.sendPhotoBytes(uploadCtx, chatID, "card.webp", imgBytes)
	telemetry.EndSpan(uploadSpan, err)
	return err
}

type fuzzyMatchResponse struct {
	Matched  bool       `json:"matched"`
	Fallback [][]string `json:"fallback"`
	Query    string     `json:"query"`
}

func (b *Bot) fuzzyMatchCard(ctx context.Context, query string) (fuzzy fuzzyMatchResponse, err error) {
	ctx, span := telegramTracer.Start(ctx, "telegram.card.fuzzy_match", trace.WithSpanKind(trace.SpanKindClient))
	defer func() { telemetry.EndSpan(span, err) }()

	u, err := url.Parse(b.cfg.FuzzyMatchURL)
	if err != nil {
		return fuzzyMatchResponse{}, err
	}
	q := u.Query()
	q.Set("query", query)
	u.RawQuery = q.Encode()

	req, err := http.NewRequestWithContext(ctx, http.MethodGet, u.String(), nil)
	if err != nil {
		return fuzzyMatchResponse{}, err
	}
	resp, err := b.httpClient.Do(req)
	if err != nil {
		return fuzzyMatchResponse{}, err
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	if resp.StatusCode >= 400 {
		return fuzzyMatchResponse{}, fmt.Errorf("fuzzy match request failed")
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, maxTelegramRespBytes)).Decode(&fuzzy); err != nil {
		return fuzzyMatchResponse{}, err
	}
	return fuzzy, nil
}

func (b *Bot) renderCardImage(ctx context.Context, id int, isCHS bool) (imgBytes []byte, err error) {
	ctx, span := telegramTracer.Start(ctx, "telegram.card.render",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(attribute.Int("card.id", id), attribute.Bool("card.chs", isCHS)),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	version := "beta"
	authorName := "Latest Beta Version"
	if b.cfg.CER != "" {
		verReq, err := http.NewRequestWithContext(ctx, http.MethodGet, "https://beta.play.piovium.org/api/version", nil)
		if err != nil {
			return nil, err
		}
		verResp, err := b.httpClient.Do(verReq)
		if err != nil {
			return nil, err
		}
		defer func() {
			model.DrainBody(verResp.Body)
			_ = verResp.Body.Close()
		}()
		if verResp.StatusCode >= 400 {
			return nil, fmt.Errorf("version request failed: status %d", verResp.StatusCode)
		}
		var v struct {
			CurrentGameVersion string `json:"currentGameVersion"`
		}
		if err := json.NewDecoder(io.LimitReader(verResp.Body, maxTelegramRespBytes)).Decode(&v); err != nil {
			return nil, err
		}
		version = v.CurrentGameVersion
		authorName = ""
	}

	lang := "EN"
	if isCHS {
		lang = "CHS"
	}
	renderPayload, err := json.Marshal(cardRenderRequest{
		ID:             id,
		Version:        version,
		AuthorImageURL: "https://7s-1304005994.cos.ap-singapore.myqcloud.com/clezn.jpg",
		AuthorName:     authorName,
		RenderFormat:   "webp",
		RenderQuality:  0.75,
		Language:       lang,
		DisplayID:      false,
	})
	if err != nil {
		return nil, err
	}
	renderReq, err := http.NewRequestWithContext(ctx, http.MethodPost, "https://card-img-renderer.7shengzhaohuan.online/render", bytes.NewReader(renderPayload))
	if err != nil {
		return nil, err
	}
	renderReq.Header.Set("Content-Type", "application/json")
	renderResp, err := b.httpClient.Do(renderReq)
	if err != nil {
		return nil, err
	}
	defer func() {
		model.DrainBody(renderResp.Body)
		_ = renderResp.Body.Close()
	}()
	if renderResp.StatusCode >= 400 {
		return nil, fmt.Errorf("render request failed: status %d", renderResp.StatusCode)
	}
	var rendered struct {
		URL string `json:"url"`
	}
	if err := json.NewDecoder(io.LimitReader(renderResp.Body, maxTelegramRespBytes)).Decode(&rendered); err != nil {
		return nil, err
	}

	imgReq, err := http.NewRequestWithContext(ctx, http.MethodGet, rendered.URL, nil)
	if err != nil {
		return nil, err
	}
	imgResp, err := b.httpClient.Do(imgReq)
	if err != nil {
		return nil, err
	}
	defer func() {
		model.DrainBody(imgResp.Body)
		_ = imgResp.Body.Close()
	}()
	if imgResp.StatusCode >= 400 {
		return nil, fmt.Errorf("fetch rendered image failed: status %d", imgResp.StatusCode)
	}
	return io.ReadAll(io.LimitReader(imgResp.Body, maxTelegramRespBytes))
}

func (b *Bot) getUpdates(ctx context.Context, offset int64, timeoutSec int) ([]Update, error) {
	u := fmt.Sprintf("%s/getUpdates?offset=%d&timeout=%d", b.apiBase, offset, timeoutSec)
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, u, nil)
	if err != nil {
		return nil, b.redactError(err)
	}
	resp, err := b.httpClient.Do(req)
	if err != nil {
		return nil, b.redactError(err)
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	if resp.StatusCode >= 400 {
		return nil, fmt.Errorf("telegram getUpdates status %d", resp.StatusCode)
	}
	var out struct {
		OK     bool     `json:"ok"`
		Result []Update `json:"result"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, maxTelegramRespBytes)).Decode(&out); err != nil {
		return nil, err
	}
	return out.Result, nil
}

func (b *Bot) sendChatAction(ctx context.Context, chatID int64, action string) error {
	return b.postJSON(ctx, "sendChatAction", map[string]any{
		"chat_id": chatID,
		"action":  action,
	})
}

func (b *Bot) sendMessage(ctx context.Context, chatID int64, text string) error {
	return b.postJSON(ctx, "sendMessage", map[string]any{
		"chat_id": chatID,
		"text":    TruncateRunes(text, maxMessageRunes),
	})
}

func (b *Bot) sendPhotoURL(ctx context.Context, chatID int64, photoURL string) error {
	return b.postJSON(ctx, "sendPhoto", map[string]any{
		"chat_id": chatID,
		"photo":   photoURL,
	})
}

func (b *Bot) sendPhotoBytes(ctx context.Context, chatID int64, filename string, data []byte) (err error) {
	ctx, span := telegramTracer.Start(ctx, "telegram.api.sendPhoto",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(attribute.Int64("telegram.chat_id", chatID)),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	var body bytes.Buffer
	w := multipart.NewWriter(&body)
	if err := w.WriteField("chat_id", strconv.FormatInt(chatID, 10)); err != nil {
		return err
	}
	fw, err := w.CreateFormFile("photo", filename)
	if err != nil {
		return err
	}
	if _, err := fw.Write(data); err != nil {
		return err
	}
	if err := w.Close(); err != nil {
		return err
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, b.apiBase+"/sendPhoto", &body)
	if err != nil {
		return b.redactError(err)
	}
	req.Header.Set("Content-Type", w.FormDataContentType())
	resp, err := b.httpClient.Do(req)
	if err != nil {
		return b.redactError(err)
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	respBytes, _ := io.ReadAll(io.LimitReader(resp.Body, 4096))
	if resp.StatusCode >= 400 {
		return fmt.Errorf("telegram sendPhoto status %d: %s", resp.StatusCode, strings.TrimSpace(string(respBytes)))
	}
	return nil
}

func (b *Bot) postJSON(ctx context.Context, method string, payload any) (err error) {
	if b.token == "" {
		return nil
	}
	ctx, span := telegramTracer.Start(ctx, "telegram.api."+method, trace.WithSpanKind(trace.SpanKindClient))
	defer func() { telemetry.EndSpan(span, err) }()

	raw, err := json.Marshal(payload)
	if err != nil {
		return err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, b.apiBase+"/"+method, bytes.NewReader(raw))
	if err != nil {
		return b.redactError(err)
	}
	req.Header.Set("Content-Type", "application/json")
	resp, err := b.httpClient.Do(req)
	if err != nil {
		return b.redactError(err)
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	respBytes, _ := io.ReadAll(io.LimitReader(resp.Body, 4096))
	if resp.StatusCode >= 400 {
		return fmt.Errorf("telegram %s status %d: %s", method, resp.StatusCode, strings.TrimSpace(string(respBytes)))
	}
	return nil
}

func (b *Bot) redactError(err error) error {
	if err == nil || b.token == "" {
		return err
	}
	var urlErr *url.Error
	if errors.As(err, &urlErr) {
		cp := *urlErr
		cp.URL = strings.ReplaceAll(cp.URL, b.token, "[REDACTED]")
		if !strings.Contains(cp.Error(), b.token) {
			return &cp
		}
	}
	if strings.Contains(err.Error(), b.token) {
		return errors.New(strings.ReplaceAll(err.Error(), b.token, "[REDACTED]"))
	}
	return err
}

// TruncateRunes truncates s to at most maxRunes Unicode code points, never splitting UTF-8 sequences.
func TruncateRunes(s string, maxRunes int) string {
	return model.TruncateRunes(s, maxRunes)
}
