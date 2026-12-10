package telegram

import (
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/xqm32/rachibot/internal/model"
)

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
