package telegram

import (
	"slices"
	"strconv"
	"strings"
	"unicode"

	"github.com/xqm32/rachibot/internal/model"
)

var compactXCommands = map[string]struct{}{
	"help":     {},
	"clear":    {},
	"context":  {},
	"chain":    {},
	"name":     {},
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

// CompactCommands returns the sorted list of command names accepted in compact /x<cmd> form.
func CompactCommands() []string {
	out := make([]string, 0, len(compactXCommands))
	for k := range compactXCommands {
		out = append(out, k)
	}
	slices.Sort(out)
	return out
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
