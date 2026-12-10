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
	"maps"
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
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
	"golang.org/x/sync/singleflight"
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

func (t replyTarget) payloadMap(includeReply bool) map[string]any {
	payload := map[string]any{
		"chat_id": t.ChatID,
	}
	if t.ThreadID != 0 {
		payload["message_thread_id"] = t.ThreadID
	}
	if includeReply && t.MessageID != 0 {
		payload["reply_parameters"] = map[string]any{
			"message_id":                  t.MessageID,
			"allow_sending_without_reply": true,
		}
	}
	return payload
}

func (t replyTarget) writeMultipart(w *multipart.Writer, includeReply bool) error {
	if err := w.WriteField("chat_id", strconv.FormatInt(t.ChatID, 10)); err != nil {
		return err
	}
	if t.ThreadID != 0 {
		if err := w.WriteField("message_thread_id", strconv.FormatInt(t.ThreadID, 10)); err != nil {
			return err
		}
	}
	if includeReply && t.MessageID != 0 {
		rp, err := json.Marshal(map[string]any{
			"message_id":                  t.MessageID,
			"allow_sending_without_reply": true,
		})
		if err != nil {
			return err
		}
		if err := w.WriteField("reply_parameters", string(rp)); err != nil {
			return err
		}
	}
	return nil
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

type callbackCommand struct {
	QueryID    string
	Target     replyTarget
	ChatType   string
	FromUserID int64
	Data       string
}

func (callbackCommand) isBotCommand() {}

var compactXCommands = map[string]struct{}{
	"help":     {},
	"clear":    {},
	"context":  {},
	"lang":     {},
	"set":      {},
	"get":      {},
	"logs":     {},
	"log":      {},
	"memo":     {},
	"m":        {},
	"echo":     {},
	"ping":     {},
	"snapshot": {},
	"enable":   {},
	"disable":  {},
	"features": {},
	"rooms":    {},
	"r":        {},
	"guyu":     {},
	"gy":       {},
	"decks":    {},
	"d":        {},
	"usage":    {},
	"credits":  {},
	"ly":       {},
	"yy":       {},
	"fx":       {},
	"weather":  {},
	"time":     {},
	"roll":     {},
	"pick":     {},
	"gh":       {},
	"steam":    {},
	"jrrp":     {},
	"jwt":      {},
	"tldr":     {},
	"watch":    {},
	"w":        {},
	"todo":     {},
	"td":       {},
	"vote":     {},
	"quote":    {},
	"free":     {},
	"hoyo":     {},
	"mhy":      {},
	"bgm":      {},
	"tls":      {},
	"cert":     {},
	"pkg":      {},
	"calc":     {},
	"cidr":     {},
	"subnet":   {},
	"cron":     {},
	"b64e":     {},
	"b64d":     {},
	"hash":     {},
	"uuid":     {},
	"ip":       {},
	"resolve":  {},
	"tags":     {},
	"labels":   {},
	"news":     {},
	"match":    {},
	"lolm":     {},
	"csm":      {},
	"valm":     {},
	"lol":      {},
	"arxiv":    {},
	"bv":       {},
	"wiki":     {},
	"xkcd":     {},
}

func messageText(m *Message) string {
	if m == nil {
		return ""
	}
	if m.Text != "" {
		return m.Text
	}
	return m.Caption
}

func formatUserDisplayName(u *User) string {
	if u == nil {
		return ""
	}
	name := strings.TrimSpace(strings.TrimSpace(u.FirstName + " " + u.LastName))
	if name != "" {
		if u.Username != "" {
			return name + " (@" + u.Username + ")"
		}
		return name
	}
	if u.Username != "" {
		return "@" + u.Username
	}
	return strconv.FormatInt(u.ID, 10)
}

func pickAttachment(m *Message) (fileID, mimeHint string, ok bool) {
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
		if strings.HasPrefix(mimeType, "image/") || mimeType == "application/pdf" {
			return m.Document.FileID, mimeType, true
		}
	}
	return "", "", false
}

func chatGroup(chat Chat) string {
	if chat.Type == "private" {
		return ""
	}
	return strconv.FormatInt(chat.ID, 10)
}

func buildXCommand(msg *Message, target replyTarget, forwarded string) xCommand {
	var qq string
	if msg.From != nil {
		qq = strconv.FormatInt(msg.From.ID, 10)
	}
	fileID, fileMIME, ok := pickAttachment(msg)
	if !ok {
		fileID, fileMIME, _ = pickAttachment(msg.ReplyToMessage)
	}
	var refAuthor string
	if msg.ReplyToMessage != nil {
		refAuthor = formatUserDisplayName(msg.ReplyToMessage.From)
	}
	return xCommand{
		Target:   target,
		FileID:   fileID,
		FileMIME: fileMIME,
		Req: model.Request{
			QQ:        qq,
			Group:     chatGroup(msg.Chat),
			Msg:       forwarded,
			Ref:       messageText(msg.ReplyToMessage),
			RefAuthor: refAuthor,
		},
	}
}

func isGroupChat(chat Chat) bool {
	return chat.Type == "group" || chat.Type == "supergroup"
}

func isCompactDSLPrefix(rawCmd string) bool {
	if len(rawCmd) < 2 || (rawCmd[0] != 'x' && rawCmd[0] != 'X') {
		return false
	}
	switch rawCmd[1] {
	case '/', '#', '>', '<', '$', '\\':
		return true
	default:
		return false
	}
}

func isTelegramBotUsername(s string) bool {
	if len(s) <= 3 || !strings.EqualFold(s[len(s)-3:], "bot") {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if (c < 'a' || c > 'z') && (c < 'A' || c > 'Z') && (c < '0' || c > '9') && c != '_' {
			return false
		}
	}
	return true
}

func parseBotCommand(upd Update) (botCommand, bool) {
	return parseBotCommandWithBot(upd, "")
}

func parseBotCommandWithBot(upd Update, botUsername string) (botCommand, bool) {
	return parseBotCommandForBot(upd, botUsername, false)
}

func parseBotCommandForBot(upd Update, botUsername string, strictGroupMention bool) (botCommand, bool) {
	if cq := upd.CallbackQuery; cq != nil && cq.Message != nil && strings.TrimSpace(cq.Data) != "" {
		var fromID int64
		if cq.From != nil {
			fromID = cq.From.ID
		}
		return callbackCommand{
			QueryID: cq.ID,
			Target: replyTarget{
				ChatID:    cq.Message.Chat.ID,
				ThreadID:  cq.Message.MessageThreadID,
				MessageID: cq.Message.MessageID,
			},
			ChatType:   cq.Message.Chat.Type,
			FromUserID: fromID,
			Data:       cq.Data,
		}, true
	}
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

		// Compact DSL invocation directly after /x or /X, e.g. /x/g hi, /x#all hoyo, /x<10> hi, /x> hi, /x$NVDA, /x\clear.
		if isCompactDSLPrefix(rawCmd) {
			if lastAt := strings.LastIndexByte(rawCmd, '@'); lastAt >= 0 {
				mention := rawCmd[lastAt+1:]
				if mention == "" {
					return nil, false
				}
				switch {
				case botUsername != "" && strings.EqualFold(mention, botUsername):
					rawCmd = rawCmd[:lastAt]
				case botUsername != "" && (rawCmd[1] != '/' || isTelegramBotUsername(mention)):
					return nil, false
				case botUsername == "" && strictGroupMention && isGroupChat(msg.Chat) && (rawCmd[1] != '/' || isTelegramBotUsername(mention)):
					return nil, false
				}
			}
			forwarded := rawCmd[1:]
			if tail != "" {
				forwarded += " " + tail
			}
			return buildXCommand(msg, target, forwarded), true
		}

		cmd, botMention, hasAt := strings.Cut(rawCmd, "@")
		if hasAt {
			if botMention == "" {
				return nil, false
			}
			if botUsername != "" {
				if !strings.EqualFold(botMention, botUsername) {
					return nil, false
				}
			} else if strictGroupMention && isGroupChat(msg.Chat) {
				return nil, false
			}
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
			if tail != "" {
				forwarded += " " + tail
			}
			return buildXCommand(msg, target, forwarded), true
		case strings.EqualFold(cmd, "x"):
			return buildXCommand(msg, target, tail), true
		case len(cmd) > 1 && (cmd[0] == 'x' || cmd[0] == 'X'):
			sub := strings.ToLower(cmd[1:])
			if _, ok := compactXCommands[sub]; ok {
				forwarded := sub
				if tail != "" {
					forwarded += " " + tail
				}
				return buildXCommand(msg, target, forwarded), true
			}
			if msg.Chat.Type == "private" {
				return buildXCommand(msg, target, rawText), true
			}
			return nil, false
		case msg.Chat.Type == "private":
			return buildXCommand(msg, target, rawText), true
		default:
			return nil, false
		}
	}

	if msg.Chat.Type == "private" {
		_, _, hasAttachment := pickAttachment(msg)
		if strings.TrimSpace(rawText) != "" || hasAttachment {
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
	UpdateID      int64          `json:"update_id"`
	Message       *Message       `json:"message,omitempty"`
	CallbackQuery *CallbackQuery `json:"callback_query,omitempty"`
}

// CallbackQuery represents an inline keyboard button press.
type CallbackQuery struct {
	ID      string   `json:"id"`
	From    *User    `json:"from,omitempty"`
	Message *Message `json:"message,omitempty"`
	Data    string   `json:"data,omitempty"`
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

// Document represents a Telegram file attachment (including image and PDF documents).
type Document struct {
	FileID   string `json:"file_id"`
	FileName string `json:"file_name,omitempty"`
	MimeType string `json:"mime_type,omitempty"`
	FileSize int    `json:"file_size,omitempty"`
}

// User represents a Telegram user.
type User struct {
	ID        int64  `json:"id"`
	FirstName string `json:"first_name,omitempty"`
	LastName  string `json:"last_name,omitempty"`
	Username  string `json:"username,omitempty"`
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
	token       string
	apiBase     string
	fileBase    string
	cards       CardRenderer
	handler     Handler
	httpClient  *http.Client
	baseCtx     context.Context
	pool        *bg.Pool
	dedup       *bg.Deduper
	botMu       sync.Mutex
	botFlight   singleflight.Group
	botUsername string
}

// NewBot constructs a Telegram Bot client.
func NewBot(cfg Config, handler Handler, httpClient *http.Client) *Bot {
	if httpClient == nil {
		httpClient = &http.Client{Timeout: 60 * time.Second}
	}
	baseCtx := cfg.BaseContext
	if baseCtx == nil {
		baseCtx = context.Background()
	}
	return &Bot{
		token:      cfg.BotToken,
		apiBase:    "https://api.telegram.org/bot" + cfg.BotToken,
		fileBase:   "https://api.telegram.org/file/bot" + cfg.BotToken,
		cards:      cfg.Cards,
		handler:    handler,
		httpClient: httpClient,
		baseCtx:    baseCtx,
		pool:       bg.New(baseCtx, maxBotBGJobs, 10*time.Minute),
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
		{"command": "xtodo", "description": "智能待办清单（add/done/ai/plan/review）"},
		{"command": "xvote", "description": "群组投票（发起 / 投票 / 结束）"},
		{"command": "xhoyo", "description": "米哈游游戏日历（原神/星铁/绝区零等）"},
		{"command": "xnews", "description": "V2EX / Hacker News / GitHub 热门精选"},
		{"command": "xmatch", "description": "电竞赛事日程与 LOL 对局分析"},
		{"command": "xlang", "description": "切换输出语言（zh / en）"},
		{"command": "7s", "description": "七圣召唤卡牌查询（中文）"},
		{"command": "card", "description": "Genius Invokation TCG card lookup (EN)"},
		{"command": "help", "description": "查看命令使用指南（/help <问题> 可问 AI）"},
	}
	return b.postJSON(ctx, "setMyCommands", map[string]any{
		"commands": commands,
	})
}

// HandleUpdate routes a single Telegram Update to /7s, /card, /start, /x, or callback handlers,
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
	botUsername := b.cachedBotUsername(ctx, upd)
	parsed, ok := parseBotCommandForBot(upd, botUsername, b.token != "" && botUsername == "")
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
				"👋 欢迎使用 rachibot！/ Welcome to rachibot!",
				"• 对话 / Chat：/x/g 你好（私聊可直接发消息，支持图片、PDF 与回复上下文 / DM works without /x）",
				"• 待办与投票 / Todo & Poll：/x todo · /x todo add <内容> · /x vote <主题> | <选项1> | <选项2>",
				"• 资讯与工具 / Feeds & Tools：/x news · /x match · /x$<ticker> · /x weather <city>",
				"• 游戏与卡牌 / Gaming & TCG：/x hoyo · /7s <卡牌> · /card <card>",
				"• 语言 / Language：/x lang en | /x lang zh（单次覆盖 / one-off：/x#en / /x#zh）",
				"• 完整帮助 / Full Guide：/x help（/x help <question> 可直接问 AI）",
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

			if b.handler == nil {
				slog.ErrorContext(bgCtx, "telegram handler is not configured", "chat_id", cmd.Target.ChatID)
				return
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
				if note := strings.TrimSpace(r.Text); note != "" {
					if txtErr := b.sendMessage(bgCtx, replyTarget{ChatID: cmd.Target.ChatID, ThreadID: cmd.Target.ThreadID}, note); txtErr != nil {
						slog.ErrorContext(bgCtx, "telegram send image text note failed", "chat_id", cmd.Target.ChatID, "err", txtErr)
					}
				}
			case model.TextResponse:
				if sendErr := b.sendMessageWithButtons(bgCtx, cmd.Target, r.Text, r.Buttons); sendErr != nil {
					slog.ErrorContext(bgCtx, "telegram sendMessage failed", "chat_id", cmd.Target.ChatID, "err", sendErr)
				}
			case model.JSONResponse:
				if sendErr := b.sendMessage(bgCtx, cmd.Target, model.ResponseText(r)); sendErr != nil {
					slog.ErrorContext(bgCtx, "telegram sendMessage failed", "chat_id", cmd.Target.ChatID, "err", sendErr)
				}
			case nil:
			}
		}) {
			lease.Release()
			return false
		}
	case callbackCommand:
		if !launch("telegram.callback", cmd.Target.ChatID, func(bgCtx context.Context) {
			b.handleCallbackQuery(bgCtx, cmd)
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
		loc := i18n.En
		cbPrefix := "c:en:"
		if isCHS {
			loc = i18n.Zh
			cbPrefix = "c:zh:"
		}
		var rows [][]model.ActionButton
		var row []model.ActionButton
		for _, name := range suggestions {
			if len(cbPrefix+name) > 64 {
				continue
			}
			row = append(row, model.ActionButton{
				Label: name,
				Data:  cbPrefix + name,
			})
			if len(row) == 2 {
				rows = append(rows, row)
				row = nil
			}
			if len(rows) == 3 {
				break
			}
		}
		if len(row) > 0 {
			rows = append(rows, row)
		}
		prompt := fmt.Sprintf(i18n.ByLocaleKey(loc, i18n.KeyTelegramCardChoose), args)
		if len(rows) == 0 {
			prompt += "\n" + strings.Join(suggestions, ", ")
		}
		return b.sendMessageWithButtons(ctx, target, prompt, rows)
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

	var meta struct {
		FilePath string `json:"file_path"`
		FileSize int64  `json:"file_size"`
	}
	if err := b.getTelegramJSON(ctx, "getFile", "getFile?file_id="+url.QueryEscape(fileID), &meta); err != nil {
		return nil, "", err
	}
	if meta.FilePath == "" {
		return nil, "", fmt.Errorf("telegram getFile failed: missing file_path")
	}
	if meta.FileSize > maxTelegramFileBytes {
		return nil, "", model.ErrBadInput(i18n.Tf(ctx, i18n.KeyTelegramFileTooBig, maxTelegramFileBytes/(1<<20)))
	}

	dlURL := b.fileBase + "/" + strings.TrimLeft(meta.FilePath, "/")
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
		return nil, "", model.ErrBadInput(i18n.Tf(ctx, i18n.KeyTelegramFileTooBig, maxTelegramFileBytes/(1<<20)))
	}

	ct := model.NormalizeMIME(mimeHint)
	if ct != "application/pdf" && (ct == "" || !strings.HasPrefix(ct, "image/")) {
		ct = model.NormalizeMIME(http.DetectContentType(raw))
	}
	span.SetAttributes(attribute.Int("file.bytes", len(raw)))
	return raw, ct, nil
}

func (b *Bot) getUpdates(ctx context.Context, offset int64, timeoutSec int) ([]Update, error) {
	var updates []Update
	path := fmt.Sprintf("getUpdates?offset=%d&timeout=%d", offset, timeoutSec)
	if err := b.getTelegramJSON(ctx, "getUpdates", path, &updates); err != nil {
		return nil, err
	}
	return updates, nil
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
	payload := target.payloadMap(false)
	payload["action"] = action
	return b.postJSON(ctx, "sendChatAction", payload)
}

func splitChunkBounds(rem string, budget int) (splitAt int, chunk string) {
	byteCut := runeByteOffset(rem, budget)
	splitAt = byteCut
	halfCut := runeByteOffset(rem, max(budget/2, 1))
	if idx := strings.LastIndex(rem[:byteCut], "\n\n"); idx >= halfCut {
		splitAt = idx + 2
	} else if idx := strings.LastIndexByte(rem[:byteCut], '\n'); idx >= halfCut {
		splitAt = idx + 1
	} else if idx := strings.LastIndexFunc(rem[:byteCut], unicode.IsSpace); idx >= halfCut {
		_, w := utf8.DecodeRuneInString(rem[idx:])
		splitAt = idx + w
	}
	chunk = strings.TrimRightFunc(rem[:splitAt], unicode.IsSpace)
	return splitAt, chunk
}

func fenceStateAtEnd(s string) (inFence bool, lang string) {
	normalized := strings.ReplaceAll(s, "\r\n", "\n")
	normalized = strings.ReplaceAll(normalized, "\r", "\n")
	for line := range strings.SplitSeq(normalized, "\n") {
		if !inFence {
			if l, ok := parseFenceOpen(line); ok {
				inFence = true
				lang = l
			}
			continue
		}
		if isFenceClose(line) {
			inFence = false
			lang = ""
		}
	}
	return inFence, lang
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
		splitAt, chunk := splitChunkBounds(rem, limit)
		inFence, fenceLang := fenceStateAtEnd(chunk)
		const closeMarker = "\n```"
		openMarker := "```" + fenceLang + "\n"
		canWrapFence := inFence && limit > utf8.RuneCountInString(openMarker)+4
		if canWrapFence && utf8.RuneCountInString(chunk)+4 > limit {
			splitAt, chunk = splitChunkBounds(rem, limit-4)
			inFence, fenceLang = fenceStateAtEnd(chunk)
			openMarker = "```" + fenceLang + "\n"
			canWrapFence = inFence && limit > utf8.RuneCountInString(openMarker)+4
		}
		if canWrapFence {
			if chunk != "" {
				chunks = append(chunks, chunk+closeMarker)
			}
			after := strings.TrimLeft(rem[splitAt:], "\r\n")
			if firstNL := strings.IndexByte(after, '\n'); firstNL >= 0 {
				if isFenceClose(after[:firstNL]) {
					after = strings.TrimLeftFunc(after[firstNL+1:], unicode.IsSpace)
					inFence = false
				}
			} else if isFenceClose(after) {
				after = ""
				inFence = false
			}
			if inFence && strings.TrimSpace(after) != "" {
				rem = openMarker + after
			} else {
				rem = after
			}
			continue
		}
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
	return b.sendMessageWithButtons(ctx, target, text, nil)
}

func serializeInlineKeyboard(buttons [][]model.ActionButton) [][]map[string]string {
	keyboard := make([][]map[string]string, 0, len(buttons))
	for _, row := range buttons {
		if len(row) == 0 {
			continue
		}
		serializedRow := make([]map[string]string, 0, len(row))
		for _, btn := range row {
			if btn.Label == "" || btn.Data == "" {
				continue
			}
			serializedRow = append(serializedRow, map[string]string{
				"text":          btn.Label,
				"callback_data": btn.Data,
			})
		}
		if len(serializedRow) > 0 {
			keyboard = append(keyboard, serializedRow)
		}
	}
	return keyboard
}

func isTelegramBadRequest(err error) bool {
	apiErr, ok := errors.AsType[telegramAPIError](err)
	return ok && apiErr.Status == http.StatusBadRequest
}

func (b *Bot) sendMessageWithButtons(ctx context.Context, target replyTarget, text string, buttons [][]model.ActionButton) error {
	chunks := splitTelegramMessage(text, maxMessageRunes)
	return b.sendMessageChunks(ctx, target, chunks, buttons, true)
}

func (b *Bot) sendMessageChunks(ctx context.Context, target replyTarget, chunks []string, buttons [][]model.ActionButton, replyOnFirst bool) error {
	for i, chunk := range chunks {
		basePayload := target.payloadMap(replyOnFirst && i == 0)
		if i == len(chunks)-1 && len(buttons) > 0 {
			if kb := serializeInlineKeyboard(buttons); len(kb) > 0 {
				basePayload["reply_markup"] = map[string]any{"inline_keyboard": kb}
			}
		}
		if err := b.postFormattedText(ctx, "sendMessage", basePayload, chunk); err != nil {
			return err
		}
	}
	return nil
}

func (b *Bot) editMessageText(ctx context.Context, target replyTarget, text string, buttons [][]model.ActionButton) error {
	chunks := splitTelegramMessage(text, maxMessageRunes)
	if len(chunks) == 0 {
		return nil
	}
	editButtons := buttons
	if len(chunks) > 1 {
		editButtons = nil
	}
	basePayload := map[string]any{
		"chat_id":      target.ChatID,
		"message_id":   target.MessageID,
		"reply_markup": map[string]any{"inline_keyboard": serializeInlineKeyboard(editButtons)},
	}
	if err := b.postFormattedText(ctx, "editMessageText", basePayload, chunks[0]); err != nil {
		return err
	}
	if len(chunks) == 1 {
		return nil
	}
	followTarget := replyTarget{ChatID: target.ChatID, ThreadID: target.ThreadID}
	return b.sendMessageChunks(ctx, followTarget, chunks[1:], buttons, false)
}

func (b *Bot) postFormattedText(ctx context.Context, method string, basePayload map[string]any, plainChunk string) error {
	htmlChunk := markdownToTelegramHTML(plainChunk)
	if visibleHTMLRuneCount(htmlChunk) <= maxMessageRunes {
		htmlPayload := make(map[string]any, len(basePayload)+2)
		maps.Copy(htmlPayload, basePayload)
		htmlPayload["text"] = htmlChunk
		htmlPayload["parse_mode"] = "HTML"
		err := b.postJSON(ctx, method, htmlPayload)
		if err == nil || !isTelegramBadRequest(err) || isTelegramMessageNotModified(err) {
			return err
		}
		slog.WarnContext(ctx, "telegram HTML send rejected with 400; retrying plain text", "method", method, "err", err)
	}
	plainPayload := make(map[string]any, len(basePayload)+1)
	maps.Copy(plainPayload, basePayload)
	plainPayload["text"] = plainChunk
	return b.postJSON(ctx, method, plainPayload)
}

func (b *Bot) answerCallbackQuery(ctx context.Context, queryID, text string) error {
	if b.token == "" || queryID == "" {
		return nil
	}
	payload := map[string]any{"callback_query_id": queryID}
	if text != "" {
		payload["text"] = model.TruncateRunes(text, 200)
	}
	return b.postJSON(ctx, "answerCallbackQuery", payload)
}

func (b *Bot) handleCallbackQuery(ctx context.Context, cmd callbackCommand) {
	if b.handler == nil && !strings.HasPrefix(cmd.Data, "c:") {
		_ = b.answerCallbackQuery(ctx, cmd.QueryID, "")
		return
	}
	qq := strconv.FormatInt(cmd.FromUserID, 10)
	group := chatGroup(Chat{ID: cmd.Target.ChatID, Type: cmd.ChatType})

	switch {
	case strings.HasPrefix(cmd.Data, "c:zh:"), strings.HasPrefix(cmd.Data, "c:en:"):
		isCHS := false
		cardName, ok := strings.CutPrefix(cmd.Data, "c:zh:")
		if ok {
			isCHS = true
		} else {
			cardName, _ = strings.CutPrefix(cmd.Data, "c:en:")
		}
		if err := b.answerCallbackQuery(ctx, cmd.QueryID, ""); err != nil {
			slog.WarnContext(ctx, "answerCallbackQuery failed", "err", err)
		}
		if err := b.handleCard(ctx, replyTarget{
			ChatID:    cmd.Target.ChatID,
			ThreadID:  cmd.Target.ThreadID,
			MessageID: cmd.Target.MessageID,
		}, isCHS, cardName); err != nil {
			slog.ErrorContext(ctx, "card callback failed", "card", cardName, "err", err)
			if sendErr := b.sendMessage(ctx, cmd.Target, model.UserErrorMessage(err)); sendErr != nil {
				slog.ErrorContext(ctx, "telegram send card callback error failed", "chat_id", cmd.Target.ChatID, "err", sendErr)
			}
		}

	case strings.HasPrefix(cmd.Data, "v:"):
		arg := strings.TrimPrefix(cmd.Data, "v:")
		resp, err := b.handler.Handle(ctx, model.Request{
			QQ:    qq,
			Group: group,
			Msg:   "vote " + arg,
		})
		if err != nil {
			_ = b.answerCallbackQuery(ctx, cmd.QueryID, model.UserErrorMessage(err))
			return
		}
		var buttons [][]model.ActionButton
		if tr, ok := resp.(model.TextResponse); ok {
			buttons = tr.Buttons
		}
		if editErr := b.editMessageText(ctx, cmd.Target, model.ResponseText(resp), buttons); editErr != nil && !isTelegramMessageNotModified(editErr) {
			slog.WarnContext(ctx, "editMessageText for vote callback failed", "err", editErr)
		}
		_ = b.answerCallbackQuery(ctx, cmd.QueryID, "✅")

	case strings.HasPrefix(cmd.Data, "t:"), strings.HasPrefix(cmd.Data, "tg:"):
		todoCmd := "todo"
		restData := strings.TrimPrefix(cmd.Data, "t:")
		if strings.HasPrefix(cmd.Data, "tg:") {
			todoCmd = "todo group"
			restData = strings.TrimPrefix(cmd.Data, "tg:")
		}
		if idStr, isDone := strings.CutPrefix(restData, "d:"); isDone {
			if _, err := b.handler.Handle(ctx, model.Request{
				QQ:    qq,
				Group: group,
				Msg:   todoCmd + " done " + idStr,
			}); err != nil {
				_ = b.answerCallbackQuery(ctx, cmd.QueryID, model.UserErrorMessage(err))
				return
			}
		} else if restData != "ls" {
			_ = b.answerCallbackQuery(ctx, cmd.QueryID, "")
			return
		}
		boardResp, err := b.handler.Handle(ctx, model.Request{
			QQ:    qq,
			Group: group,
			Msg:   todoCmd,
		})
		if err != nil {
			_ = b.answerCallbackQuery(ctx, cmd.QueryID, model.UserErrorMessage(err))
			return
		}
		var buttons [][]model.ActionButton
		if tr, ok := boardResp.(model.TextResponse); ok {
			buttons = tr.Buttons
		}
		if editErr := b.editMessageText(ctx, cmd.Target, model.ResponseText(boardResp), buttons); editErr != nil && !isTelegramMessageNotModified(editErr) {
			slog.WarnContext(ctx, "editMessageText for todo callback failed", "err", editErr)
		}
		_ = b.answerCallbackQuery(ctx, cmd.QueryID, "✅")

	default:
		_ = b.answerCallbackQuery(ctx, cmd.QueryID, "")
	}
}

func isTelegramMessageNotModified(err error) bool {
	apiErr, ok := errors.AsType[telegramAPIError](err)
	return ok && apiErr.Status == http.StatusBadRequest && strings.Contains(strings.ToLower(apiErr.Description), "message is not modified")
}

func (b *Bot) cachedBotUsername(_ context.Context, upd Update) string {
	b.botMu.Lock()
	cached := b.botUsername
	b.botMu.Unlock()
	if cached != "" || b.token == "" || !messageHasAtMention(upd.Message) {
		return cached
	}
	v, err, _ := b.botFlight.Do("getMe", func() (any, error) {
		b.botMu.Lock()
		if b.botUsername != "" {
			cached := b.botUsername
			b.botMu.Unlock()
			return cached, nil
		}
		b.botMu.Unlock()

		base := b.baseCtx
		if base == nil {
			base = context.Background()
		}
		getMeCtx, cancel := context.WithTimeout(base, 2*time.Second)
		defer cancel()
		username, err := b.fetchBotUsername(getMeCtx)
		if err != nil || username == "" {
			return "", err
		}
		b.botMu.Lock()
		b.botUsername = username
		b.botMu.Unlock()
		return username, nil
	})
	if err != nil {
		return ""
	}
	username, _ := v.(string)
	return username
}

func messageHasAtMention(m *Message) bool {
	txt := messageText(m)
	if !strings.HasPrefix(txt, "/") {
		return false
	}
	firstLine := txt[1:]
	if idx := strings.IndexFunc(firstLine, unicode.IsSpace); idx >= 0 {
		firstLine = firstLine[:idx]
	}
	return strings.ContainsRune(firstLine, '@')
}

func (b *Bot) fetchBotUsername(ctx context.Context) (string, error) {
	var me struct {
		Username string `json:"username"`
	}
	if err := b.getTelegramJSON(ctx, "getMe", "getMe", &me); err != nil {
		return "", err
	}
	return strings.TrimSpace(me.Username), nil
}

func (b *Bot) sendPhotoURL(ctx context.Context, target replyTarget, photoURL string) error {
	payload := target.payloadMap(true)
	payload["photo"] = photoURL
	return b.postJSON(ctx, "sendPhoto", payload)
}

func (b *Bot) sendPhotoBytes(ctx context.Context, target replyTarget, filename string, data []byte) (err error) {
	if b.token == "" {
		return nil
	}
	var body bytes.Buffer
	w := multipart.NewWriter(&body)
	if err := target.writeMultipart(w, true); err != nil {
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
	return b.postTelegram(ctx, "sendPhoto", w.FormDataContentType(), &body, attribute.Int64("telegram.chat_id", target.ChatID))
}

func (b *Bot) postJSON(ctx context.Context, method string, payload any) error {
	if b.token == "" {
		return nil
	}
	raw, err := json.Marshal(payload)
	if err != nil {
		return err
	}
	return b.postTelegram(ctx, method, "application/json", bytes.NewReader(raw))
}

func (b *Bot) getTelegramJSON(ctx context.Context, method, pathAndQuery string, dst any) error {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, b.apiBase+"/"+pathAndQuery, nil)
	if err != nil {
		return b.redactError(err)
	}
	resp, err := b.httpClient.Do(req)
	if err != nil {
		return b.redactError(err)
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	respBytes, err := io.ReadAll(io.LimitReader(resp.Body, maxTelegramRespBytes))
	if err != nil {
		return b.redactError(err)
	}
	if err := checkTelegramAPIResponse(method, resp.StatusCode, respBytes); err != nil {
		return err
	}
	if dst != nil {
		envelope := struct {
			Result any `json:"result"`
		}{Result: dst}
		if err := json.Unmarshal(respBytes, &envelope); err != nil {
			return err
		}
	}
	return nil
}

func (b *Bot) postTelegram(ctx context.Context, method, contentType string, body io.Reader, attrs ...attribute.KeyValue) (err error) {
	if b.token == "" {
		return nil
	}
	ctx, span := telegramTracer.Start(ctx, "telegram.api."+method,
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(attrs...),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, b.apiBase+"/"+method, body)
	if err != nil {
		return b.redactError(err)
	}
	req.Header.Set("Content-Type", contentType)
	resp, err := b.httpClient.Do(req)
	if err != nil {
		return b.redactError(err)
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	respBytes, err := io.ReadAll(io.LimitReader(resp.Body, maxTelegramRespBytes))
	if err != nil {
		return b.redactError(err)
	}
	return checkTelegramAPIResponse(method, resp.StatusCode, respBytes)
}

type telegramAPIError struct {
	Method      string
	Status      int
	Description string
}

func (e telegramAPIError) Error() string {
	if e.Description != "" {
		return fmt.Sprintf("telegram %s failed (status %d): %s", e.Method, e.Status, e.Description)
	}
	return fmt.Sprintf("telegram %s status %d", e.Method, e.Status)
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
			return telegramAPIError{Method: method, Status: status, Description: desc}
		}
	}
	if status >= 400 {
		return telegramAPIError{Method: method, Status: status, Description: strings.TrimSpace(string(body))}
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
