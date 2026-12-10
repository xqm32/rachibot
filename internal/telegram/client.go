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
	"strings"
	"sync"
	"time"

	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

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

func (b *Bot) sendMessage(ctx context.Context, target replyTarget, text string) error {
	return b.sendMessageWithButtons(ctx, target, text, nil)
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
