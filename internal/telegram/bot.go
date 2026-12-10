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
	"sync"
	"time"
	"unicode"
	"unicode/utf8"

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
	maxTelegramFileBytes = 12 << 20 // 12 MiB
	maxBotBGJobs         = 64
	botDedupTTL          = 10 * time.Minute
	botDedupMaxEntries   = 4096
	typingRefreshEvery   = 4 * time.Second
)

type replyTarget struct {
	ChatID    int64
	ThreadID  int64
	MessageID int64
}

type botCommand interface {
	isBotCommand()
}

type cardCommand struct {
	Target replyTarget
	IsCHS  bool
	Query  string
}

func (cardCommand) isBotCommand() {}

type xCommand struct {
	Target   replyTarget
	Req      model.Request
	FileID   string
	FileMIME string
}

func (xCommand) isBotCommand() {}

type startCommand struct {
	Target replyTarget
}

func (startCommand) isBotCommand() {}

func messageText(m *Message) string {
	if m == nil {
		return ""
	}
	if m.Text != "" {
		return m.Text
	}
	return m.Caption
}

func pickImageAttachment(m *Message) (fileID, mimeHint string, ok bool) {
	if m == nil {
		return "", "", false
	}
	if len(m.Photo) > 0 {
		best := m.Photo[0]
		bestArea := best.Width * best.Height
		for _, ps := range m.Photo[1:] {
			area := ps.Width * ps.Height
			if area > bestArea || (area == bestArea && ps.FileSize > best.FileSize) {
				best = ps
				bestArea = area
			}
		}
		if best.FileID != "" {
			return best.FileID, "image/jpeg", true
		}
	}
	if m.Document != nil && m.Document.FileID != "" {
		mimeType := model.NormalizeMIME(m.Document.MimeType)
		if strings.HasPrefix(mimeType, "image/") {
			return m.Document.FileID, mimeType, true
		}
	}
	return "", "", false
}

func buildXCommand(msg *Message, target replyTarget, forwarded string) xCommand {
	var qq string
	if msg.From != nil {
		qq = strconv.FormatInt(msg.From.ID, 10)
	}
	fileID, fileMIME, ok := pickImageAttachment(msg)
	if !ok {
		fileID, fileMIME, _ = pickImageAttachment(msg.ReplyToMessage)
	}
	return xCommand{
		Target:   target,
		FileID:   fileID,
		FileMIME: fileMIME,
		Req: model.Request{
			QQ:    qq,
			Group: strconv.FormatInt(msg.Chat.ID, 10),
			Msg:   forwarded,
			Ref:   messageText(msg.ReplyToMessage),
		},
	}
}

func parseBotCommand(upd Update) (botCommand, bool) {
	if upd.Message == nil {
		return nil, false
	}
	msg := upd.Message
	target := replyTarget{
		ChatID:    msg.Chat.ID,
		ThreadID:  msg.MessageThreadID,
		MessageID: msg.MessageID,
	}
	rawText := messageText(msg)

	if strings.HasPrefix(rawText, "/") {
		rest := rawText[1:]
		var rawCmd, tail string
		if idx := strings.IndexFunc(rest, unicode.IsSpace); idx >= 0 {
			rawCmd = rest[:idx]
			tail = strings.TrimLeftFunc(rest[idx:], unicode.IsSpace)
		} else {
			rawCmd = rest
		}

		// Compact DSL invocation directly after /x, e.g. /x/g hi, /x#all hoyo, /x<10> hi, /x> hi.
		if strings.HasPrefix(rawCmd, "x/") || strings.HasPrefix(rawCmd, "x#") ||
			strings.HasPrefix(rawCmd, "x>") || strings.HasPrefix(rawCmd, "x<") {
			forwarded := rawCmd[1:]
			if tail != "" {
				forwarded += " " + tail
			}
			return buildXCommand(msg, target, forwarded), true
		}

		cmd, botMention, hasAt := strings.Cut(rawCmd, "@")
		if hasAt && botMention == "" {
			return nil, false
		}

		switch {
		case cmd == "7s" || cmd == "card":
			return cardCommand{
				Target: target,
				IsCHS:  cmd == "7s",
				Query:  strings.TrimSpace(tail),
			}, true
		case cmd == "start":
			return startCommand{Target: target}, true
		case cmd == "help":
			forwarded := "help"
			if strings.HasPrefix(tail, "#") {
				tagHead := tail
				after := ""
				if idx := strings.IndexFunc(tail, unicode.IsSpace); idx >= 0 {
					tagHead = tail[:idx]
					after = strings.TrimLeftFunc(tail[idx:], unicode.IsSpace)
				}
				forwarded = tagHead + " help"
				if after != "" {
					forwarded += " " + after
				}
			} else if tail != "" {
				forwarded += " " + tail
			}
			return buildXCommand(msg, target, forwarded), true
		case cmd == "x":
			return buildXCommand(msg, target, tail), true
		case strings.HasPrefix(cmd, "x") && len(cmd) > 1:
			// Compact subcommand form: /xhoyo, /xtodo, /xping, /xset, etc.
			forwarded := cmd[1:]
			if tail != "" {
				forwarded += " " + tail
			}
			return buildXCommand(msg, target, forwarded), true
		case msg.Chat.Type == "private":
			return buildXCommand(msg, target, rawText), true
		default:
			return nil, false
		}
	}

	if msg.Chat.Type == "private" {
		_, _, hasImg := pickImageAttachment(msg)
		if strings.TrimSpace(rawText) != "" || hasImg {
			return buildXCommand(msg, target, rawText), true
		}
	}
	return nil, false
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

// Message represents a Telegram message, including caption, topic thread, and media attachments.
type Message struct {
	MessageID       int64       `json:"message_id"`
	MessageThreadID int64       `json:"message_thread_id,omitempty"`
	From            *User       `json:"from,omitempty"`
	Chat            Chat        `json:"chat"`
	Text            string      `json:"text,omitempty"`
	Caption         string      `json:"caption,omitempty"`
	Photo           []PhotoSize `json:"photo,omitempty"`
	Document        *Document   `json:"document,omitempty"`
	ReplyToMessage  *Message    `json:"reply_to_message,omitempty"`
}

// PhotoSize represents one resolution variant of a Telegram photo attachment.
type PhotoSize struct {
	FileID   string `json:"file_id"`
	Width    int    `json:"width"`
	Height   int    `json:"height"`
	FileSize int    `json:"file_size,omitempty"`
}

// Document represents a Telegram file attachment (including uncompressed image documents).
type Document struct {
	FileID   string `json:"file_id"`
	FileName string `json:"file_name,omitempty"`
	MimeType string `json:"mime_type,omitempty"`
	FileSize int    `json:"file_size,omitempty"`
}

// User represents a Telegram user.
type User struct {
	ID int64 `json:"id"`
}

// Chat represents a Telegram chat or private conversation.
type Chat struct {
	ID   int64  `json:"id"`
	Type string `json:"type,omitempty"`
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
	fileBase   string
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
		fileBase:   "https://api.telegram.org/file/bot" + cfg.BotToken,
		cards:      cfg.Cards,
		handler:    handler,
		httpClient: httpClient,
		pool:       bg.New(cfg.BaseContext, maxBotBGJobs, 10*time.Minute),
		dedup:      bg.NewDeduper(botDedupTTL, botDedupMaxEntries),
	}
}

// Close stops admitting new asynchronous update handlers.
func (b *Bot) Close() {
	b.pool.Close()
}

// Wait blocks until all in-flight asynchronous update handlers finish.
func (b *Bot) Wait() {
	b.pool.Wait()
}

// SetMyCommands registers the default bot command menu with Telegram.
func (b *Bot) SetMyCommands(ctx context.Context) error {
	commands := []map[string]string{
		{"command": "x", "description": "运行 rachibot 命令或调用模型（如 /x/g 你好）"},
		{"command": "xtodo", "description": "智能待办清单（add/done/ai/plan/model）"},
		{"command": "xhoyo", "description": "米哈游游戏日历（原神/星铁/绝区零/星布谷地/崩坏3）"},
		{"command": "7s", "description": "七圣召唤卡牌查询（中文）"},
		{"command": "card", "description": "Genius Invokation TCG card lookup (EN)"},
		{"command": "help", "description": "生成高清命令速查图（/help text 查看文字版）"},
	}
	return b.postJSON(ctx, "setMyCommands", map[string]any{
		"commands": commands,
	})
}

// HandleUpdate routes a single Telegram Update to /7s, /card, /start, or /x handlers,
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
	case startCommand:
		if !launch("telegram.start", cmd.Target.ChatID, func(bgCtx context.Context) {
			welcome := strings.Join([]string{
				"👋 欢迎使用 rachibot！",
				"• 对话 / 模型：/x/g 你好 或 /x/<provider/model> 提问（私聊可直接发消息，支持直接传图/回复消息）",
				"• 智能待办：/xtodo、/xtodo add <内容>、/xtodo ai <指令>、/xtodo plan、/xtodo model <模型>",
				"• 游戏与工具：/xhoyo（米哈游日历）、/x$<代码>（行情）、/x天气 <城市>、/7s <卡牌>、/card <card>",
				"• 完整帮助：发送 /help 生成高清速查图（/help text 看文字版）",
			}, "\n")
			if sendErr := b.sendMessage(bgCtx, cmd.Target, welcome); sendErr != nil {
				slog.ErrorContext(bgCtx, "telegram send start reply failed", "chat_id", cmd.Target.ChatID, "err", sendErr)
			}
		}) {
			lease.Release()
			return false
		}
	case cardCommand:
		if !launch("telegram.card", cmd.Target.ChatID, func(bgCtx context.Context) {
			stopTyping := b.startTypingLoop(bgCtx, cmd.Target)
			defer stopTyping()
			if err := b.handleCard(bgCtx, cmd.Target, cmd.IsCHS, cmd.Query); err != nil {
				slog.ErrorContext(bgCtx, "telegram card command failed", "chat_id", cmd.Target.ChatID, "is_chs", cmd.IsCHS, "query", cmd.Query, "err", err)
				if sendErr := b.sendMessage(bgCtx, cmd.Target, model.UserErrorMessage(err)); sendErr != nil {
					slog.ErrorContext(bgCtx, "telegram send error reply failed", "chat_id", cmd.Target.ChatID, "err", sendErr)
				}
			}
		}) {
			lease.Release()
			return false
		}
	case xCommand:
		if !launch("telegram.x", cmd.Target.ChatID, func(bgCtx context.Context) {
			stopTyping := b.startTypingLoop(bgCtx, cmd.Target)
			defer stopTyping()

			req := cmd.Req
			if cmd.FileID != "" {
				imgData, imgMIME, dlErr := b.downloadFile(bgCtx, cmd.FileID, cmd.FileMIME)
				if dlErr != nil {
					if sendErr := b.sendMessage(bgCtx, cmd.Target, model.UserErrorMessage(dlErr)); sendErr != nil {
						slog.ErrorContext(bgCtx, "telegram send download error failed", "chat_id", cmd.Target.ChatID, "err", sendErr)
					}
					return
				}
				req.ImageData = imgData
				req.ImageMIME = imgMIME
			}

			resp, err := b.handler.Handle(bgCtx, req)
			if err != nil {
				if sendErr := b.sendMessage(bgCtx, cmd.Target, model.UserErrorMessage(err)); sendErr != nil {
					slog.ErrorContext(bgCtx, "telegram send error reply failed", "chat_id", cmd.Target.ChatID, "err", sendErr)
				}
				return
			}
			switch r := resp.(type) {
			case model.ImagesResponse:
				stopTyping()
				if len(r.URLs) > 0 {
					if actErr := b.sendChatAction(bgCtx, cmd.Target, "upload_photo"); actErr != nil {
						slog.WarnContext(bgCtx, "telegram sendChatAction failed", "chat_id", cmd.Target.ChatID, "err", actErr)
					}
				}
				for i, imgURL := range r.URLs {
					if imgURL == "" {
						continue
					}
					var replyTo replyTarget
					if i == 0 {
						replyTo = cmd.Target
					} else {
						replyTo = replyTarget{ChatID: cmd.Target.ChatID, ThreadID: cmd.Target.ThreadID}
					}
					if sendErr := b.sendPhotoURL(bgCtx, replyTo, imgURL); sendErr != nil {
						slog.WarnContext(bgCtx, "telegram sendPhotoURL failed; falling back to URL text", "chat_id", cmd.Target.ChatID, "err", sendErr)
						if txtErr := b.sendMessage(bgCtx, replyTo, imgURL); txtErr != nil {
							slog.ErrorContext(bgCtx, "telegram fallback text send failed", "chat_id", cmd.Target.ChatID, "err", txtErr)
						}
					}
				}
			case model.TextResponse, model.JSONResponse:
				if sendErr := b.sendMessage(bgCtx, cmd.Target, model.ResponseText(r)); sendErr != nil {
					slog.ErrorContext(bgCtx, "telegram sendMessage failed", "chat_id", cmd.Target.ChatID, "err", sendErr)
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
	var pollRetryDelay time.Duration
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
			pollRetryDelay = bg.DecorrelatedJitter(time.Second, 30*time.Second, pollRetryDelay)
			timer := time.NewTimer(pollRetryDelay)
			select {
			case <-ctx.Done():
				timer.Stop()
				return ctx.Err()
			case <-timer.C:
			}
			continue
		}
		pollRetryDelay = 0
		for _, upd := range updates {
			if upd.UpdateID >= offset {
				offset = upd.UpdateID + 1
			}
			b.HandleUpdate(ctx, upd)
		}
	}
}

func (b *Bot) handleCard(ctx context.Context, target replyTarget, isCHS bool, args string) error {
	if b.cards == nil {
		return fmt.Errorf("card renderer is not configured")
	}
	imgBytes, suggestions, err := b.cards.RenderCard(ctx, args, isCHS)
	if err != nil {
		return err
	}
	if len(suggestions) > 0 {
		return b.sendMessage(ctx, target, fmt.Sprintf("did you mean %s?", strings.Join(suggestions, ", ")))
	}

	if err := b.sendChatAction(ctx, target, "upload_photo"); err != nil {
		slog.WarnContext(ctx, "telegram sendChatAction failed", "chat_id", target.ChatID, "err", err)
	}

	uploadCtx, uploadSpan := telegramTracer.Start(ctx, "telegram.card.upload",
		trace.WithAttributes(
			attribute.Int64("telegram.chat_id", target.ChatID),
			attribute.Int("file.bytes", len(imgBytes)),
		),
	)
	err = b.sendPhotoBytes(uploadCtx, target, "card.webp", imgBytes)
	telemetry.EndSpan(uploadSpan, err)
	return err
}

func (b *Bot) downloadFile(ctx context.Context, fileID, mimeHint string) (data []byte, mimeType string, err error) {
	ctx, span := telegramTracer.Start(ctx, "telegram.api.getFile",
		trace.WithSpanKind(trace.SpanKindClient),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	getFileURL := b.apiBase + "/getFile?file_id=" + url.QueryEscape(fileID)
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, getFileURL, nil)
	if err != nil {
		return nil, "", b.redactError(err)
	}
	resp, err := b.httpClient.Do(req)
	if err != nil {
		return nil, "", b.redactError(err)
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	if resp.StatusCode >= 400 {
		return nil, "", fmt.Errorf("telegram getFile status %d", resp.StatusCode)
	}

	var meta struct {
		OK          bool   `json:"ok"`
		Description string `json:"description"`
		Result      struct {
			FilePath string `json:"file_path"`
			FileSize int64  `json:"file_size"`
		} `json:"result"`
	}
	if err := json.NewDecoder(io.LimitReader(resp.Body, maxTelegramRespBytes)).Decode(&meta); err != nil {
		return nil, "", err
	}
	if !meta.OK || meta.Result.FilePath == "" {
		return nil, "", fmt.Errorf("telegram getFile failed: %s", meta.Description)
	}
	if meta.Result.FileSize > maxTelegramFileBytes {
		return nil, "", model.ErrBadInput("图片体积超过 12 MiB 上限")
	}

	dlURL := b.fileBase + "/" + strings.TrimLeft(meta.Result.FilePath, "/")
	dlReq, err := http.NewRequestWithContext(ctx, http.MethodGet, dlURL, nil)
	if err != nil {
		return nil, "", b.redactError(err)
	}
	dlResp, err := b.httpClient.Do(dlReq)
	if err != nil {
		return nil, "", b.redactError(err)
	}
	defer func() {
		model.DrainBody(dlResp.Body)
		_ = dlResp.Body.Close()
	}()
	if dlResp.StatusCode >= 400 {
		return nil, "", fmt.Errorf("telegram download file status %d", dlResp.StatusCode)
	}
	raw, err := io.ReadAll(io.LimitReader(dlResp.Body, maxTelegramFileBytes+1))
	if err != nil {
		return nil, "", b.redactError(err)
	}
	if len(raw) > maxTelegramFileBytes {
		return nil, "", model.ErrBadInput("图片体积超过 12 MiB 上限")
	}

	ct := model.NormalizeMIME(mimeHint)
	if ct == "" || !strings.HasPrefix(ct, "image/") {
		ct = model.NormalizeMIME(http.DetectContentType(raw))
	}
	span.SetAttributes(attribute.Int("file.bytes", len(raw)))
	return raw, ct, nil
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

func (b *Bot) startTypingLoop(ctx context.Context, target replyTarget) func() {
	if b.token == "" {
		return func() {}
	}
	typingCtx, cancel := context.WithCancel(ctx)
	var wg sync.WaitGroup
	wg.Go(func() {
		sendOnce := func() {
			callCtx, callCancel := context.WithTimeout(typingCtx, 5*time.Second)
			err := b.sendChatAction(callCtx, target, "typing")
			callCancel()
			if err != nil && typingCtx.Err() == nil {
				slog.WarnContext(typingCtx, "telegram sendChatAction failed", "chat_id", target.ChatID, "err", err)
			}
		}
		sendOnce()
		ticker := time.NewTicker(typingRefreshEvery)
		defer ticker.Stop()
		for {
			select {
			case <-typingCtx.Done():
				return
			case <-ticker.C:
				sendOnce()
			}
		}
	})
	var once sync.Once
	return func() {
		once.Do(func() {
			cancel()
			wg.Wait()
		})
	}
}

func (b *Bot) sendChatAction(ctx context.Context, target replyTarget, action string) error {
	payload := map[string]any{
		"chat_id": target.ChatID,
		"action":  action,
	}
	if target.ThreadID != 0 {
		payload["message_thread_id"] = target.ThreadID
	}
	return b.postJSON(ctx, "sendChatAction", payload)
}

func splitTelegramMessage(text string, limit int) []string {
	if strings.TrimSpace(text) == "" {
		return nil
	}
	if limit <= 0 {
		limit = maxMessageRunes
	}
	if utf8.RuneCountInString(text) <= limit {
		return []string{text}
	}

	var chunks []string
	rem := text
	for utf8.RuneCountInString(rem) > limit {
		byteCut := runeByteOffset(rem, limit)
		splitAt := byteCut
		halfCut := runeByteOffset(rem, max(limit/2, 1))
		if idx := strings.LastIndex(rem[:byteCut], "\n\n"); idx >= halfCut {
			splitAt = idx + 2
		} else if idx := strings.LastIndexByte(rem[:byteCut], '\n'); idx >= halfCut {
			splitAt = idx + 1
		} else if idx := strings.LastIndexFunc(rem[:byteCut], unicode.IsSpace); idx >= halfCut {
			_, w := utf8.DecodeRuneInString(rem[idx:])
			splitAt = idx + w
		}
		chunk := strings.TrimRightFunc(rem[:splitAt], unicode.IsSpace)
		if chunk != "" {
			chunks = append(chunks, chunk)
		}
		rem = strings.TrimLeftFunc(rem[splitAt:], unicode.IsSpace)
	}
	if strings.TrimSpace(rem) != "" {
		chunks = append(chunks, rem)
	}
	return chunks
}

func runeByteOffset(s string, maxRunes int) int {
	if maxRunes <= 0 {
		return 0
	}
	count := 0
	for i := range s {
		if count == maxRunes {
			return i
		}
		count++
	}
	return len(s)
}

func (b *Bot) sendMessage(ctx context.Context, target replyTarget, text string) error {
	chunks := splitTelegramMessage(text, maxMessageRunes)
	for i, chunk := range chunks {
		payload := map[string]any{
			"chat_id": target.ChatID,
			"text":    chunk,
		}
		if target.ThreadID != 0 {
			payload["message_thread_id"] = target.ThreadID
		}
		if i == 0 && target.MessageID != 0 {
			payload["reply_parameters"] = map[string]any{
				"message_id":                  target.MessageID,
				"allow_sending_without_reply": true,
			}
		}
		if err := b.postJSON(ctx, "sendMessage", payload); err != nil {
			return err
		}
	}
	return nil
}

func (b *Bot) sendPhotoURL(ctx context.Context, target replyTarget, photoURL string) error {
	payload := map[string]any{
		"chat_id": target.ChatID,
		"photo":   photoURL,
	}
	if target.ThreadID != 0 {
		payload["message_thread_id"] = target.ThreadID
	}
	if target.MessageID != 0 {
		payload["reply_parameters"] = map[string]any{
			"message_id":                  target.MessageID,
			"allow_sending_without_reply": true,
		}
	}
	return b.postJSON(ctx, "sendPhoto", payload)
}

func (b *Bot) sendPhotoBytes(ctx context.Context, target replyTarget, filename string, data []byte) (err error) {
	if b.token == "" {
		return nil
	}
	ctx, span := telegramTracer.Start(ctx, "telegram.api.sendPhoto",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(attribute.Int64("telegram.chat_id", target.ChatID)),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	var body bytes.Buffer
	w := multipart.NewWriter(&body)
	if err := w.WriteField("chat_id", strconv.FormatInt(target.ChatID, 10)); err != nil {
		return err
	}
	if target.ThreadID != 0 {
		if err := w.WriteField("message_thread_id", strconv.FormatInt(target.ThreadID, 10)); err != nil {
			return err
		}
	}
	if target.MessageID != 0 {
		rp, err := json.Marshal(map[string]any{
			"message_id":                  target.MessageID,
			"allow_sending_without_reply": true,
		})
		if err != nil {
			return err
		}
		if err := w.WriteField("reply_parameters", string(rp)); err != nil {
			return err
		}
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
	return checkTelegramAPIResponse("sendPhoto", resp.StatusCode, respBytes)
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
	return checkTelegramAPIResponse(method, resp.StatusCode, respBytes)
}

func checkTelegramAPIResponse(method string, status int, body []byte) error {
	trimmed := bytes.TrimSpace(body)
	if len(trimmed) > 0 && trimmed[0] == '{' {
		var envelope struct {
			OK          bool   `json:"ok"`
			Description string `json:"description"`
		}
		if err := json.Unmarshal(trimmed, &envelope); err == nil && !envelope.OK {
			desc := envelope.Description
			if desc == "" {
				desc = string(trimmed)
			}
			return fmt.Errorf("telegram %s failed (status %d): %s", method, status, desc)
		}
	}
	if status >= 400 {
		return fmt.Errorf("telegram %s status %d: %s", method, status, strings.TrimSpace(string(body)))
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
