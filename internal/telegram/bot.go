// Package telegram implements the Telegram Bot API webhook and long-polling client.
package telegram

import (
	"context"
	"fmt"
	"log/slog"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"time"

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
