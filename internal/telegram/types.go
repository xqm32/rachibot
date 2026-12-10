package telegram

import (
	"context"
	"encoding/json"
	"mime/multipart"
	"strconv"

	"github.com/xqm32/rachibot/internal/model"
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
