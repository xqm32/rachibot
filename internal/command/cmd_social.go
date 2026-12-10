package command

import (
	"cmp"
	"context"
	"encoding/json"
	"fmt"
	"maps"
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

const (
	maxWatchTickers = 12
	voteTTL         = 24 * time.Hour
	maxSavedQuotes  = 100
)

func watchOwner(inv dsl.Invocation) string {
	if inv.QQ != "" {
		return inv.QQ
	}
	return "_default"
}

func groupScope(inv dsl.Invocation) string {
	if inv.Group != "" {
		return inv.Group
	}
	if inv.QQ != "" {
		return inv.QQ
	}
	return "_global"
}

// ---------- Personal Market Watchlist (watch / w) ----------

func handleWatch(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if d == nil || d.KV == nil {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
	}
	key := store.WatchKey(watchOwner(inv))
	typedList := store.NewJSONScalar[[]string](key)
	sub, tail := splitArg(rest)
	subLower := strings.ToLower(sub)

	switch subLower {
	case "":
		list, _, err := store.GetTyped(ctx, d.KV, typedList)
		if err != nil {
			return nil, err
		}
		if len(list) == 0 {
			return textResp(i18n.Pick(ctx,
				"📋 自选股/币列表为空\n💡 添加示例：/x watch add NVDA 600519 00700 btc",
				"📋 Watchlist is empty\n💡 Example: /x watch add NVDA 600519 00700 btc",
			)), nil
		}
		queries, ok := parseMarketQuery(strings.Join(list, " "))
		if !ok {
			return nil, model.ErrBadInput(i18n.Pick(ctx,
				"已保存的自选列表包含无效代码，请用 /x watch clear 重置",
				"Saved watchlist contains invalid symbols; reset with /x watch clear",
			))
		}
		quotes, err := fetchMarketQuotes(ctx, d, queries, true)
		if err != nil {
			return nil, err
		}
		loc := i18n.FromContext(ctx)
		blocks := make([]string, len(quotes))
		for i, q := range quotes {
			blocks[i] = formatMarketQuoteLocale(loc, q)
		}
		return textResp(strings.Join(blocks, "\n\n")), nil

	case "list", "ls":
		list, _, err := store.GetTyped(ctx, d.KV, typedList)
		if err != nil {
			return nil, err
		}
		if len(list) == 0 {
			return textResp(i18n.Pick(ctx, "📋 自选列表为空", "📋 Watchlist is empty")), nil
		}
		return textResp(i18n.PickF(ctx,
			"📋 当前自选 (%d)：%s",
			"📋 Watchlist (%d): %s",
			len(list), strings.Join(list, " "),
		)), nil

	case "clear":
		if _, err := d.KV.Del(ctx, key); err != nil {
			return nil, err
		}
		return textResp(i18n.Pick(ctx, "🧹 已清空自选列表", "🧹 Watchlist cleared")), nil

	case "add":
		tokens := normalizeWatchInputs(tail)
		if len(tokens) == 0 {
			return nil, usageErrorCtx(ctx,
				"/x watch add <标的代码...>", "/x watch add NVDA 600519 btc",
				"/x watch add <tickers...>", "/x watch add NVDA btc",
			)
		}
		var updatedList []string
		if err := store.UpdateTyped(ctx, d.KV, typedList, 0, func(list []string, _ bool) ([]string, store.ScalarOp, error) {
			seen := make(map[string]struct{}, len(list))
			for _, item := range list {
				seen[strings.ToUpper(item)] = struct{}{}
			}
			changed := false
			for _, tok := range tokens {
				upper := strings.ToUpper(tok)
				if _, ok := seen[upper]; ok {
					continue
				}
				if len(list) >= maxWatchTickers {
					return nil, store.OpKeep, model.ErrBadInput(i18n.PickF(ctx,
						"自选列表已达上限（最多 %d 个）",
						"Watchlist reached max capacity (%d items)",
						maxWatchTickers,
					))
				}
				seen[upper] = struct{}{}
				list = append(list, tok)
				changed = true
			}
			updatedList = list
			if !changed {
				return nil, store.OpKeep, nil
			}
			return list, store.OpWrite, nil
		}); err != nil {
			return nil, err
		}
		return textResp(i18n.Pick(ctx, "✅ 已更新自选：", "✅ Watchlist updated: ") + strings.Join(updatedList, " ")), nil

	case "rm", "del", "remove":
		tokens := normalizeWatchInputs(tail)
		if len(tokens) == 0 {
			return nil, usageErrorCtx(ctx,
				"/x watch rm <标的代码...>", "/x watch rm btc",
				"/x watch rm <tickers...>", "/x watch rm btc",
			)
		}
		drop := make(map[string]struct{}, len(tokens))
		for _, tok := range tokens {
			drop[strings.ToUpper(tok)] = struct{}{}
		}
		var keptList []string
		if err := store.UpdateTyped(ctx, d.KV, typedList, 0, func(list []string, _ bool) ([]string, store.ScalarOp, error) {
			kept := make([]string, 0, len(list))
			changed := false
			for _, item := range list {
				if _, rm := drop[strings.ToUpper(item)]; !rm {
					kept = append(kept, item)
				} else {
					changed = true
				}
			}
			keptList = kept
			if !changed {
				return nil, store.OpKeep, nil
			}
			if len(kept) == 0 {
				return nil, store.OpDelete, nil
			}
			return kept, store.OpWrite, nil
		}); err != nil {
			return nil, err
		}
		if len(keptList) == 0 {
			return textResp(i18n.Pick(ctx, "🧹 已清空自选列表", "🧹 Watchlist cleared")), nil
		}
		return textResp(i18n.Pick(ctx, "✅ 当前自选：", "✅ Watchlist: ") + strings.Join(keptList, " ")), nil

	default:
		return nil, usageErrorCtx(ctx,
			"/x watch [add|rm|list|clear] [代码...]", "/x watch add NVDA · /x watch list",
			"/x watch [add|rm|list|clear] [tickers...]", "/x watch add NVDA · /x watch list",
		)
	}
}

func normalizeWatchInputs(raw string) []string {
	var out []string
	for field := range strings.FieldsSeq(raw) {
		tok := strings.TrimSpace(field)
		if tok == "" {
			continue
		}
		if !strings.HasPrefix(tok, "$") {
			tok = "$" + tok
		}
		if _, ok := parseMarketQuery(tok); ok {
			out = append(out, tok)
		}
	}
	return out
}

// ---------- Group Polls (vote) ----------

type groupPoll struct {
	ID        string         `json:"id,omitempty"`
	Topic     string         `json:"topic"`
	Options   []string       `json:"options"`
	Votes     map[string]int `json:"votes,omitempty"` // legacy embedded map, merged with VoteVotesKey hash
	CreatedBy string         `json:"createdBy"`
	CreatedAt time.Time      `json:"createdAt"`
}

func handleVote(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if d == nil || d.KV == nil {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
	}
	key := store.VoteKey(groupScope(inv))
	trimmed := strings.TrimSpace(rest)
	lower := strings.ToLower(trimmed)

	switch {
	case trimmed == "" || lower == "status":
		poll, ok, err := loadPollWithVotes(ctx, d.KV, key)
		if err != nil {
			return nil, err
		}
		if !ok {
			return textResp(i18n.Pick(ctx,
				"当前没有进行中的投票\n发起示例: /x vote 今晚吃啥 | 火锅 | 烧烤 | 麦当劳",
				"No active poll right now\nStart one with: /x vote Dinner | Hotpot | BBQ | Tacos",
			)), nil
		}
		return model.TextResponse{
			Text:    formatPollResult(ctx, poll, false),
			Buttons: pollButtons(ctx, poll),
		}, nil

	case lower == "close" || lower == "clear" || lower == "end":
		poll, ok, err := loadPollWithVotes(ctx, d.KV, key)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, model.ErrMissing(i18n.Pick(ctx,
				"当前没有进行中的投票\n发起示例：/x vote 今晚吃啥 | 火锅 | 烧烤",
				"No active poll right now\nStart one with: /x vote Dinner | Hotpot | BBQ",
			))
		}
		if _, err := d.KV.Del(ctx, key); err != nil {
			return nil, err
		}
		return textResp(formatPollResult(ctx, poll, true)), nil

	case strings.ContainsAny(trimmed, "|｜"):
		normalized := strings.ReplaceAll(trimmed, "｜", "|")
		parts := strings.Split(normalized, "|")
		topic := strings.TrimSpace(parts[0])
		var options []string
		for _, p := range parts[1:] {
			if opt := strings.TrimSpace(p); opt != "" {
				options = append(options, opt)
			}
		}
		if topic == "" || len(options) < 2 || len(options) > 8 {
			return nil, usageErrorCtx(ctx,
				"/x vote <主题> | <选项1> | <选项2>（支持 2~8 个选项）", "/x vote 今晚吃啥 | 火锅 | 烧烤 | 麦当劳",
				"/x vote <topic> | <option1> | <option2> (2-8 options)", "/x vote Dinner | Ramen | Tacos | Pizza",
			)
		}
		pollID, idErr := model.UUIDv7()
		if idErr != nil {
			pollID = strconv.FormatInt(d.now().UnixNano(), 10)
		}
		poll := groupPoll{
			ID:        pollID,
			Topic:     topic,
			Options:   options,
			CreatedBy: watchOwner(inv),
			CreatedAt: d.now().UTC(),
		}
		if err := savePollMeta(ctx, d.KV, key, poll); err != nil {
			return nil, err
		}
		pruneStalePollVotes(ctx, d.KV, key, poll.ID)
		return model.TextResponse{
			Text:    formatPollResult(ctx, poll, false),
			Buttons: pollButtons(ctx, poll),
		}, nil

	default:
		choice, err := strconv.Atoi(trimmed)
		if err != nil {
			return nil, usageErrorCtx(ctx,
				"/x vote <编号> 或 /x vote <主题> | <选项1> | <选项2>", "/x vote 1 · /x vote 今晚吃啥 | 火锅 | 烧烤",
				"/x vote <index> or /x vote <topic> | <option1> | <option2>", "/x vote 1 · /x vote Dinner | Ramen | Tacos",
			)
		}
		poll, ok, err := loadPoll(ctx, d.KV, key)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, model.ErrMissing(i18n.Pick(ctx,
				"当前没有进行中的投票\n发起示例：/x vote 今晚吃啥 | 火锅 | 烧烤",
				"No active poll right now\nStart one with: /x vote Dinner | Hotpot | BBQ",
			))
		}
		if choice < 1 || choice > len(poll.Options) {
			return nil, model.ErrBadInput(i18n.PickF(ctx, "选项编号需在 1~%d 之间", "Option number must be between 1 and %d", len(poll.Options)))
		}
		if _, err := d.KV.HSet(ctx, key, "v:"+watchOwner(inv), encodePollVote(poll.ID, choice-1)); err != nil {
			return nil, err
		}
		_ = d.KV.Expire(ctx, key, voteTTL)
		pollWithVotes, ok, err := loadPollWithVotes(ctx, d.KV, key)
		if err != nil {
			return nil, err
		}
		if ok {
			poll = pollWithVotes
		}
		return model.TextResponse{
			Text:    formatPollResult(ctx, poll, false),
			Buttons: pollButtons(ctx, poll),
		}, nil
	}
}

func pollButtons(ctx context.Context, poll groupPoll) [][]model.ActionButton {
	var rows [][]model.ActionButton
	var cur []model.ActionButton
	for i, opt := range poll.Options {
		cur = append(cur, model.ActionButton{
			Label: fmt.Sprintf("%d. %s", i+1, model.TruncateRunes(opt, 14)),
			Data:  fmt.Sprintf("v:%d", i+1),
		})
		if len(cur) == 2 {
			rows = append(rows, cur)
			cur = nil
		}
	}
	if len(cur) > 0 {
		rows = append(rows, cur)
	}
	rows = append(rows, []model.ActionButton{{
		Label: i18n.T(ctx, i18n.KeyVoteBtnClose),
		Data:  "v:close",
	}})
	return rows
}

func encodePollVote(pollID string, idx int) string {
	if pollID == "" {
		return strconv.Itoa(idx)
	}
	return pollID + ":" + strconv.Itoa(idx)
}

func decodePollVote(raw, expectedPollID string) (int, bool) {
	if epoch, idxStr, hasEpoch := strings.Cut(raw, ":"); hasEpoch {
		if expectedPollID == "" || epoch != expectedPollID {
			return 0, false
		}
		idx, err := strconv.Atoi(idxStr)
		return idx, err == nil
	}
	// Legacy un-epoch'd vote entries are accepted only for legacy polls without an ID.
	if expectedPollID != "" {
		return 0, false
	}
	idx, err := strconv.Atoi(raw)
	return idx, err == nil
}

func loadPoll(ctx context.Context, kv store.KVReader, key store.HashKey) (groupPoll, bool, error) {
	rawMeta, ok, err := kv.HGet(ctx, key, "_meta")
	if err != nil || !ok || rawMeta == "" {
		return groupPoll{}, false, err
	}
	var poll groupPoll
	if err := json.Unmarshal([]byte(rawMeta), &poll); err != nil {
		return groupPoll{}, false, err
	}
	return poll, true, nil
}

func loadPollWithVotes(ctx context.Context, kv store.KVReader, key store.HashKey) (groupPoll, bool, error) {
	fields, err := kv.HGetAll(ctx, key)
	if err != nil {
		return groupPoll{}, false, err
	}
	rawMeta := fields["_meta"]
	if rawMeta == "" {
		return groupPoll{}, false, nil
	}
	var poll groupPoll
	if err := json.Unmarshal([]byte(rawMeta), &poll); err != nil {
		return groupPoll{}, false, err
	}
	merged := make(map[string]int, len(poll.Votes)+len(fields))
	maps.Copy(merged, poll.Votes)
	for field, raw := range fields {
		voter, isVote := strings.CutPrefix(field, "v:")
		if !isVote {
			continue
		}
		if idx, valid := decodePollVote(raw, poll.ID); valid {
			merged[voter] = idx
		}
	}
	poll.Votes = merged
	return poll, true, nil
}

func savePollMeta(ctx context.Context, kv store.KVStore, key store.HashKey, poll groupPoll) error {
	raw, err := json.Marshal(poll)
	if err != nil {
		return err
	}
	if _, err := kv.HSet(ctx, key, "_meta", string(raw)); err != nil {
		return err
	}
	return kv.Expire(ctx, key, voteTTL)
}

func pruneStalePollVotes(ctx context.Context, kv store.KVStore, key store.HashKey, activePollID string) {
	fields, err := kv.HGetAll(ctx, key)
	if err != nil {
		return
	}
	var stale []string
	for field, raw := range fields {
		if !strings.HasPrefix(field, "v:") {
			continue
		}
		if _, valid := decodePollVote(raw, activePollID); !valid {
			stale = append(stale, field)
		}
	}
	if len(stale) > 0 {
		_, _ = kv.HDel(ctx, key, stale...)
	}
}

func formatPollResult(ctx context.Context, poll groupPoll, closed bool) string {
	counts := make([]int, len(poll.Options))
	total := 0
	for _, idx := range poll.Votes {
		if idx >= 0 && idx < len(counts) {
			counts[idx]++
			total++
		}
	}

	header := i18n.PickF(ctx, "📊 投票: %s (共 %d 票)", "📊 Poll: %s (%d votes)", poll.Topic, total)
	if closed {
		header = i18n.PickF(ctx, "🏁 投票已结束: %s (共 %d 票)", "🏁 Poll Closed: %s (%d votes)", poll.Topic, total)
	}
	lines := []string{header}
	for i, opt := range poll.Options {
		c := counts[i]
		pct := 0.0
		if total > 0 {
			pct = float64(c) / float64(total) * 100
		}
		bar := ui.Bar(pct/100, 8)
		lines = append(lines, i18n.PickF(ctx, "%d. %s\n   [%s] %d票 (%.0f%%)", "%d. %s\n   [%s] %d votes (%.0f%%)", i+1, opt, bar, c, pct))
	}
	if !closed {
		lines = append(lines, i18n.Pick(ctx,
			"\n💡 发送 /x vote <序号> 投票 · /x vote close 结束",
			"\n💡 Send /x vote <N> to vote · /x vote close to end",
		))
	}
	return strings.Join(lines, "\n")
}

// ---------- Group Quote Board (quote) ----------

type groupQuote struct {
	ID      int       `json:"id,omitempty"`
	Text    string    `json:"text"`
	Author  string    `json:"author,omitempty"`
	AddedBy string    `json:"addedBy"`
	AddedAt time.Time `json:"addedAt"`
}

func handleQuote(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if d == nil || d.KV == nil {
		return nil, model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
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
