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
	"strconv"
	"strings"
	"time"
	"unicode"

	"github.com/xqm32/rachibot/internal/bg"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

var telegramTracer = otel.Tracer("rachibot/telegram")

const (
	maxMessageRunes      = 4096
	maxTelegramRespBytes = 12 << 20 // 12 MiB
	maxBotBGJobs         = 64
	botDedupTTL          = 10 * time.Minute
	botDedupMaxEntries   = 4096
)

type botCommand interface {
	isBotCommand()
}

type cardCommand struct {
	ChatID int64
	IsCHS  bool
	Query  string
}

func (cardCommand) isBotCommand() {}

type xCommand struct {
	ChatID int64
	Req    model.Request
}

func (xCommand) isBotCommand() {}

func parseBotCommand(upd Update) (botCommand, bool) {
	if upd.Message == nil || len(upd.Message.Text) < 2 || upd.Message.Text[0] != '/' {
		return nil, false
	}
	msg := upd.Message
	rest := msg.Text[1:]
	var rawCmd, tail string
	if idx := strings.IndexFunc(rest, unicode.IsSpace); idx >= 0 {
		rawCmd = rest[:idx]
		tail = strings.TrimLeftFunc(rest[idx:], unicode.IsSpace)
	} else {
		rawCmd = rest
	}

	cmd, botMention, hasAt := strings.Cut(rawCmd, "@")
	if hasAt && botMention == "" {
		return nil, false
	}

	switch cmd {
	case "7s", "card":
		return cardCommand{
			ChatID: msg.Chat.ID,
			IsCHS:  cmd == "7s",
			Query:  strings.TrimSpace(tail),
		}, true
	case "x":
		var qq, ref string
		if msg.From != nil {
			qq = strconv.FormatInt(msg.From.ID, 10)
		}
		if msg.ReplyToMessage != nil {
			ref = msg.ReplyToMessage.Text
		}
		return xCommand{
			ChatID: msg.Chat.ID,
			Req: model.Request{
				QQ:    qq,
				Group: strconv.FormatInt(msg.Chat.ID, 10),
				Msg:   tail,
				Ref:   ref,
			},
		}, true
	default:
		return nil, false
	}
}

// Handler evaluates a rachibot Request.
type Handler interface {
	Handle(ctx context.Context, req model.Request) (model.Response, error)
}

// CardRenderer resolves and renders card preview images for /7s and /card.
type CardRenderer interface {
	RenderCard(ctx context.Context, query string, isCHS bool) (imgBytes []byte, suggestions []string, err error)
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
	BotToken    string
	Cards       CardRenderer
	BaseContext context.Context
}

// Bot handles Telegram webhook updates and long polling via the official Bot HTTP API.
type Bot struct {
	token      string
	apiBase    string
	cards      CardRenderer
	handler    Handler
	httpClient *http.Client
	pool       *bg.Pool
	dedup      *bg.Deduper
}

// NewBot constructs a Telegram Bot client.
func NewBot(cfg Config, handler Handler, httpClient *http.Client) *Bot {
	if httpClient == nil {
		httpClient = http.DefaultClient
	}
	return &Bot{
		token:      cfg.BotToken,
		apiBase:    "https://api.telegram.org/bot" + cfg.BotToken,
		cards:      cfg.Cards,
		handler:    handler,
		httpClient: httpClient,
		pool:       bg.New(cfg.BaseContext, maxBotBGJobs, 10*time.Minute),
		dedup:      bg.NewDeduper(botDedupTTL, botDedupMaxEntries),
	}
}

// Wait blocks until all in-flight asynchronous update handlers finish.
func (b *Bot) Wait() {
	b.pool.Wait()
}

// HandleUpdate routes a single Telegram Update to /7s, /card, or /x handlers,
// blocking if the worker pool is saturated (suitable for long polling).
func (b *Bot) HandleUpdate(ctx context.Context, upd Update) {
	b.dispatchUpdate(ctx, upd, false)
}

// TryHandleUpdate routes a single Telegram Update non-blockingly for HTTP webhooks,
// returning false when the worker pool is saturated so the caller can return HTTP 503.
func (b *Bot) TryHandleUpdate(ctx context.Context, upd Update) bool {
	return b.dispatchUpdate(ctx, upd, true)
}

func (b *Bot) dispatchUpdate(ctx context.Context, upd Update, nonBlocking bool) bool {
	parsed, ok := parseBotCommand(upd)
	if !ok {
		return true
	}
	var lease bg.ClaimLease
	if upd.UpdateID > 0 {
		dedupKey := strconv.FormatInt(upd.UpdateID, 10)
		var claimed bool
		lease, claimed = b.dedup.Claim(dedupKey)
		if !claimed {
			return true
		}
	}

	launch := func(name string, chatID int64, fn func(context.Context)) bool {
		if nonBlocking {
			return b.trySpawn(ctx, name, chatID, fn)
		}
		return b.spawn(ctx, name, chatID, fn) == nil
	}

	switch cmd := parsed.(type) {
	case cardCommand:
		if !launch("telegram.card", cmd.ChatID, func(bgCtx context.Context) {
			b.sendTypingAsync(bgCtx, cmd.ChatID)
			if err := b.handleCard(bgCtx, cmd.ChatID, cmd.IsCHS, cmd.Query); err != nil {
				slog.ErrorContext(bgCtx, "telegram card command failed", "chat_id", cmd.ChatID, "is_chs", cmd.IsCHS, "query", cmd.Query, "err", err)
				if sendErr := b.sendMessage(bgCtx, cmd.ChatID, model.UserErrorMessage(err)); sendErr != nil {
					slog.ErrorContext(bgCtx, "telegram send error reply failed", "chat_id", cmd.ChatID, "err", sendErr)
				}
			}
		}) {
			lease.Release()
			return false
		}
	case xCommand:
		if !launch("telegram.x", cmd.ChatID, func(bgCtx context.Context) {
			b.sendTypingAsync(bgCtx, cmd.ChatID)
			resp, err := b.handler.Handle(bgCtx, cmd.Req)
			if err != nil {
				if sendErr := b.sendMessage(bgCtx, cmd.ChatID, model.UserErrorMessage(err)); sendErr != nil {
					slog.ErrorContext(bgCtx, "telegram send error reply failed", "chat_id", cmd.ChatID, "err", sendErr)
				}
				return
			}
			switch r := resp.(type) {
			case model.ImagesResponse:
				for _, imgURL := range r.URLs {
					if imgURL != "" {
						if sendErr := b.sendPhotoURL(bgCtx, cmd.ChatID, imgURL); sendErr != nil {
							slog.ErrorContext(bgCtx, "telegram sendPhotoURL failed", "chat_id", cmd.ChatID, "err", sendErr)
						}
					}
				}
			case model.TextResponse, model.JSONResponse:
				if sendErr := b.sendMessage(bgCtx, cmd.ChatID, model.ResponseText(r)); sendErr != nil {
					slog.ErrorContext(bgCtx, "telegram sendMessage failed", "chat_id", cmd.ChatID, "err", sendErr)
				}
			}
		}) {
			lease.Release()
			return false
		}
	}
	return true
}

func (b *Bot) spawn(ctx context.Context, name string, chatID int64, fn func(context.Context)) error {
	return b.pool.Spawn(ctx, telegramTracer, name, []attribute.KeyValue{
		attribute.Int64("telegram.chat_id", chatID),
	}, fn)
}

func (b *Bot) trySpawn(ctx context.Context, name string, chatID int64, fn func(context.Context)) bool {
	return b.pool.TrySpawn(ctx, telegramTracer, name, []attribute.KeyValue{
		attribute.Int64("telegram.chat_id", chatID),
	}, fn)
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

func (b *Bot) handleCard(ctx context.Context, chatID int64, isCHS bool, args string) error {
	if b.cards == nil {
		return fmt.Errorf("card renderer is not configured")
	}
	imgBytes, suggestions, err := b.cards.RenderCard(ctx, args, isCHS)
	if err != nil {
		return err
	}
	if len(suggestions) > 0 {
		return b.sendMessage(ctx, chatID, fmt.Sprintf("did you mean %s?", strings.Join(suggestions, ", ")))
	}

	if err := b.sendChatAction(ctx, chatID, "upload_photo"); err != nil {
		slog.WarnContext(ctx, "telegram sendChatAction failed", "chat_id", chatID, "err", err)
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
		OK          bool     `json:"ok"`
		Description string   `json:"description"`
		Result      []Update `json:"result"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, maxTelegramRespBytes)).Decode(&out); err != nil {
		return nil, err
	}
	if !out.OK {
		return nil, fmt.Errorf("telegram getUpdates failed: %s", out.Description)
	}
	return out.Result, nil
}

func (b *Bot) sendTypingAsync(ctx context.Context, chatID int64) {
	if b.token == "" {
		return
	}
	typingCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	if err := b.sendChatAction(typingCtx, chatID, "typing"); err != nil {
		slog.WarnContext(ctx, "telegram sendChatAction failed", "chat_id", chatID, "err", err)
	}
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
		"text":    model.TruncateRunes(text, maxMessageRunes),
	})
}

func (b *Bot) sendPhotoURL(ctx context.Context, chatID int64, photoURL string) error {
	return b.postJSON(ctx, "sendPhoto", map[string]any{
		"chat_id": chatID,
		"photo":   photoURL,
	})
}

func (b *Bot) sendPhotoBytes(ctx context.Context, chatID int64, filename string, data []byte) (err error) {
	if b.token == "" {
		return nil
	}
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
	if urlErr, ok := errors.AsType[*url.Error](err); ok {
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
