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
		return nil, model.ErrServiceUnavailable("未配置存储服务（Redis/KV）")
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
			return textResp("自选股/币列表为空，添加示例: /xwatch add NVDA 600519 00700 btc"), nil
		}
		queries, ok := parseMarketQuery(strings.Join(list, " "))
		if !ok {
			return nil, model.ErrBadInput("已保存的自选列表包含无效代码，请用 /xwatch clear 重置")
		}
		quotes, err := fetchMarketQuotes(ctx, d, queries, true)
		if err != nil {
			return nil, err
		}
		blocks := make([]string, len(quotes))
		for i, q := range quotes {
			blocks[i] = formatMarketQuote(q)
		}
		return textResp(strings.Join(blocks, "\n\n")), nil

	case "list", "ls":
		list, _, err := store.GetTyped(ctx, d.KV, typedList)
		if err != nil {
			return nil, err
		}
		if len(list) == 0 {
			return textResp("自选列表为空"), nil
		}
		return textResp("📋 当前自选 (" + strconv.Itoa(len(list)) + "): " + strings.Join(list, " ")), nil

	case "clear":
		if _, err := d.KV.Del(ctx, key); err != nil {
			return nil, err
		}
		return textResp("已清空自选列表"), nil

	case "add":
		tokens := normalizeWatchInputs(tail)
		if len(tokens) == 0 {
			return nil, usageError("/xwatch add <标的代码...>", "/xwatch add NVDA 600519 btc")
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
					return nil, store.OpKeep, model.ErrBadInput(fmt.Sprintf("自选列表已达上限（最多 %d 个）", maxWatchTickers))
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
		return textResp("✅ 已更新自选: " + strings.Join(updatedList, " ")), nil

	case "rm", "del", "remove":
		tokens := normalizeWatchInputs(tail)
		if len(tokens) == 0 {
			return nil, usageError("/xwatch rm <标的代码...>", "/xwatch rm btc")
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
			return textResp("已清空自选列表"), nil
		}
		return textResp("✅ 当前自选: " + strings.Join(keptList, " ")), nil

	default:
		return nil, usageError("/xwatch [add|rm|list|clear] [代码...]", "/xwatch add NVDA · /xwatch list")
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
		return nil, model.ErrServiceUnavailable("未配置存储服务（Redis/KV）")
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
				"当前没有进行中的投票\n发起示例: /xvote 今晚吃啥 | 火锅 | 烧烤 | 麦当劳",
				"No active poll right now\nStart one with: /xvote Dinner | Hotpot | BBQ | Tacos",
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
				"当前没有进行中的投票\n发起示例：/xvote 今晚吃啥 | 火锅 | 烧烤",
				"No active poll right now\nStart one with: /xvote Dinner | Hotpot | BBQ",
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
			return nil, usageError("/xvote <主题> | <选项1> | <选项2>（支持 2~8 个选项）", "/xvote 今晚吃啥 | 火锅 | 烧烤 | 麦当劳")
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
		if _, err := d.KV.Del(ctx, key); err != nil {
			return nil, err
		}
		if err := savePollMeta(ctx, d.KV, key, poll); err != nil {
			return nil, err
		}
		return model.TextResponse{
			Text:    formatPollResult(ctx, poll, false),
			Buttons: pollButtons(ctx, poll),
		}, nil

	default:
		choice, err := strconv.Atoi(trimmed)
		if err != nil {
			return nil, usageError("/xvote <编号> 或 /xvote <主题> | <选项1> | <选项2>", "/xvote 1 · /xvote 今晚吃啥 | 火锅 | 烧烤")
		}
		poll, ok, err := loadPoll(ctx, d.KV, key)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, model.ErrMissing(i18n.Pick(ctx,
				"当前没有进行中的投票\n发起示例：/xvote 今晚吃啥 | 火锅 | 烧烤",
				"No active poll right now\nStart one with: /xvote Dinner | Hotpot | BBQ",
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
		filled := min(int(pct/10+0.5), 10)
		bar := strings.Repeat("█", filled) + strings.Repeat("░", 10-filled)
		lines = append(lines, i18n.PickF(ctx, "%d. %s\n   [%s] %d票 (%.0f%%)", "%d. %s\n   [%s] %d votes (%.0f%%)", i+1, opt, bar, c, pct))
	}
	if !closed {
		lines = append(lines, "发送 `/xvote <序号>` 投票/改票，`/xvote close` 结束")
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
		return nil, model.ErrServiceUnavailable("未配置存储服务（Redis/KV）")
	}
	key := store.QuoteKey(groupScope(inv))
	sub, tail := splitArg(rest)
	subLower := strings.ToLower(sub)

	switch subLower {
	case "add":
		text := firstNonEmptyArg(tail, inv.Ref)
		if text == "" {
			return nil, usageError("/xquote add <语录文本>（或回复一条消息发 /xquote add）", "/xquote add 先跑通测试再重构")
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
		return textResp(fmt.Sprintf("💬 已收录语录 #%d: %s", id, modelTruncateSingleLine(text, 80))), nil

	case "rm", "del", "remove":
		idStr := strings.TrimPrefix(strings.TrimSpace(tail), "#")
		if _, err := strconv.Atoi(idStr); err != nil || idStr == "" {
			return nil, usageError("/xquote rm <语录编号>", "/xquote rm 3")
		}
		n, err := d.KV.HDel(ctx, key, idStr)
		if err != nil {
			return nil, err
		}
		if n == 0 {
			return nil, model.ErrMissing("未找到语录 #" + idStr)
		}
		return textResp("🗑️ 已删除语录 #" + idStr), nil
	}

	quotes, err := loadGroupQuotes(ctx, d.KV, key)
	if err != nil {
		return nil, err
	}
	if len(quotes) == 0 {
		return nil, model.ErrMissing("暂无语录，回复消息发送 `/xquote add` 即可收录")
	}

	if subLower == "list" || subLower == "ls" {
		start := max(len(quotes)-10, 0)
		var lines []string
		for _, q := range slices.Backward(quotes[start:]) {
			lines = append(lines, formatSingleQuote(q))
		}
		return textResp(strings.Join(lines, "\n─────\n")), nil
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
			return nil, model.ErrMissing("未找到包含该关键词的语录: " + kw)
		}
		return textResp(strings.Join(matched, "\n─────\n")), nil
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
