package command

import (
	"cmp"
	"context"
	"encoding/json"
	"fmt"
	"math/rand/v2"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/ui"
)

const maxSavedQuotes = 100

type groupQuote struct {
	ID      int       `json:"id,omitempty"`
	Text    string    `json:"text"`
	Author  string    `json:"author,omitempty"`
	AddedBy string    `json:"addedBy"`
	AddedAt time.Time `json:"addedAt"`
}

func handleQuote(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	key := store.QuoteKey(groupScope(inv))
	sub, tail := splitArg(rest)
	subLower := strings.ToLower(sub)

	switch subLower {
	case "add":
		text := firstNonEmptyArg(tail, inv.Ref)
		if text == "" {
			return nil, usageErrorCtx(ctx,
				"/x quote add <语录文本>（或回复一条消息发 /x quote add）", "/x quote add 先跑通测试再重构",
				"/x quote add <text> (or reply to a message with /x quote add)", "/x quote add Ship early",
			)
		}
		seq, err := d.KV.HIncrBy(ctx, key, "_seq", 1)
		if err != nil {
			return nil, err
		}
		id := int(seq)
		var author string
		if strings.TrimSpace(tail) == "" && inv.Ref != "" {
			author = inv.RefAuthor
		}
		q := groupQuote{
			ID:      id,
			Text:    text,
			Author:  author,
			AddedBy: watchOwner(inv),
			AddedAt: d.now().UTC(),
		}
		raw, err := json.Marshal(q)
		if err != nil {
			return nil, err
		}
		if _, err := d.KV.HSet(ctx, key, strconv.Itoa(id), string(raw)); err != nil {
			return nil, err
		}
		if quotes, lErr := loadGroupQuotes(ctx, d.KV, key); lErr == nil && len(quotes) > maxSavedQuotes {
			excess := len(quotes) - maxSavedQuotes
			oldIDs := make([]string, excess)
			for i := range excess {
				oldIDs[i] = strconv.Itoa(quotes[i].ID)
			}
			_, _ = d.KV.HDel(ctx, key, oldIDs...)
		}
		return textResp(i18n.PickF(ctx,
			"💬 已收录语录 #%d：%s",
			"💬 Saved quote #%d: %s",
			id, modelTruncateSingleLine(text, 80),
		)), nil

	case "rm", "del", "remove":
		idStr := strings.TrimPrefix(strings.TrimSpace(tail), "#")
		if _, err := strconv.Atoi(idStr); err != nil || idStr == "" {
			return nil, usageErrorCtx(ctx,
				"/x quote rm <语录编号>", "/x quote rm 3",
				"/x quote rm <quote id>", "/x quote rm 3",
			)
		}
		n, err := d.KV.HDel(ctx, key, idStr)
		if err != nil {
			return nil, err
		}
		if n == 0 {
			return nil, model.ErrMissing(i18n.Pick(ctx, "未找到语录 #", "Quote not found: #") + idStr)
		}
		return textResp(i18n.Pick(ctx, "🗑️ 已删除语录 #", "🗑️ Deleted quote #") + idStr), nil
	}

	quotes, err := loadGroupQuotes(ctx, d.KV, key)
	if err != nil {
		return nil, err
	}
	if len(quotes) == 0 {
		return nil, model.ErrMissing(i18n.Pick(ctx,
			"暂无语录，回复消息发送 /x quote add 即可收录",
			"No quotes saved yet; reply to a message with /x quote add to save one",
		))
	}

	if subLower == "list" || subLower == "ls" {
		start := max(len(quotes)-10, 0)
		var lines []string
		for _, q := range slices.Backward(quotes[start:]) {
			lines = append(lines, formatSingleQuote(q))
		}
		return textResp(strings.Join(lines, "\n"+ui.Divider+"\n")), nil
	}

	if subLower == "random" || subLower == "rand" || subLower == "随机" {
		picked := quotes[rand.IntN(len(quotes))] //nolint:gosec // Non-cryptographic random quote pick
		return textResp(formatSingleQuote(picked)), nil
	}

	if kw := strings.TrimSpace(rest); kw != "" {
		lowerKW := strings.ToLower(kw)
		var matched []string
		for _, q := range slices.Backward(quotes) {
			if strings.Contains(strings.ToLower(q.Text), lowerKW) {
				matched = append(matched, formatSingleQuote(q))
				if len(matched) >= 5 {
					break
				}
			}
		}
		if len(matched) == 0 {
			return nil, model.ErrMissing(i18n.Pick(ctx, "未找到包含该关键词的语录：", "No quotes matching: ") + kw)
		}
		return textResp(strings.Join(matched, "\n"+ui.Divider+"\n")), nil
	}

	picked := quotes[rand.IntN(len(quotes))] //nolint:gosec // Non-cryptographic random quote pick
	return textResp(formatSingleQuote(picked)), nil
}

func loadGroupQuotes(ctx context.Context, kv store.KVReader, key store.HashKey) ([]groupQuote, error) {
	fields, err := kv.HGetAll(ctx, key)
	if err != nil {
		return nil, err
	}
	quotes := make([]groupQuote, 0, len(fields))
	for field, raw := range fields {
		if field == "_seq" {
			continue
		}
		var q groupQuote
		if err := json.Unmarshal([]byte(raw), &q); err != nil || q.Text == "" {
			continue
		}
		if q.ID == 0 {
			if parsedID, convErr := strconv.Atoi(field); convErr == nil {
				q.ID = parsedID
			}
		}
		quotes = append(quotes, q)
	}
	slices.SortFunc(quotes, func(a, b groupQuote) int {
		if a.ID != b.ID {
			return cmp.Compare(a.ID, b.ID)
		}
		return a.AddedAt.Compare(b.AddedAt)
	})
	return quotes, nil
}

func formatSingleQuote(q groupQuote) string {
	who := q.Author
	if who == "" {
		who = q.AddedBy
	}
	if q.ID > 0 {
		return fmt.Sprintf("#%d 💬 「%s」\n✍️ %s · %s",
			q.ID, q.Text, who, q.AddedAt.In(shanghaiLoc).Format("2006-01-02"))
	}
	return fmt.Sprintf("💬 「%s」\n✍️ %s · %s",
		q.Text, who, q.AddedAt.In(shanghaiLoc).Format("2006-01-02"))
}
