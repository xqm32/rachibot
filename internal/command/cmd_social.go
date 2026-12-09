package command

import (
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
	sub, tail := splitArg(rest)
	subLower := strings.ToLower(sub)

	switch subLower {
	case "":
		list, err := loadStringSlice(ctx, d.KV, key)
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
		list, err := loadStringSlice(ctx, d.KV, key)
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
		if err := d.KV.UpdateScalar(ctx, key, 0, func(cur string, exists bool) (string, bool, error) {
			list, decErr := decodeStringSlice(cur, exists)
			if decErr != nil {
				return "", false, decErr
			}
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
					return "", false, model.ErrBadInput(fmt.Sprintf("自选列表已达上限（最多 %d 个）", maxWatchTickers))
				}
				seen[upper] = struct{}{}
				list = append(list, tok)
				changed = true
			}
			updatedList = list
			if !changed {
				return "", false, nil
			}
			raw, encErr := json.Marshal(list)
			if encErr != nil {
				return "", false, encErr
			}
			return string(raw), true, nil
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
		if err := d.KV.UpdateScalar(ctx, key, 0, func(cur string, exists bool) (string, bool, error) {
			list, decErr := decodeStringSlice(cur, exists)
			if decErr != nil {
				return "", false, decErr
			}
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
			if !changed || len(kept) == 0 {
				return "", false, nil
			}
			raw, encErr := json.Marshal(kept)
			if encErr != nil {
				return "", false, encErr
			}
			return string(raw), true, nil
		}); err != nil {
			return nil, err
		}
		if len(keptList) == 0 {
			if _, err := d.KV.Del(ctx, key); err != nil {
				return nil, err
			}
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

func decodeStringSlice(raw string, exists bool) ([]string, error) {
	if !exists || raw == "" {
		return nil, nil
	}
	var out []string
	if err := json.Unmarshal([]byte(raw), &out); err != nil {
		return nil, err
	}
	return out, nil
}

func loadStringSlice(ctx context.Context, kv store.KVReader, key store.ScalarKey) ([]string, error) {
	raw, ok, err := kv.Get(ctx, key)
	if err != nil || !ok || raw == "" {
		return nil, err
	}
	return decodeStringSlice(raw, true)
}

// ---------- Group Polls (vote) ----------

type groupPoll struct {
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
	scope := groupScope(inv)
	key := store.VoteKey(scope)
	votesKey := store.VoteVotesKey(scope)
	trimmed := strings.TrimSpace(rest)
	lower := strings.ToLower(trimmed)

	switch {
	case trimmed == "" || lower == "status":
		poll, ok, err := loadPollWithVotes(ctx, d.KV, key, votesKey)
		if err != nil {
			return nil, err
		}
		if !ok {
			return textResp("当前没有进行中的投票\n发起示例: /xvote 今晚吃啥 | 火锅 | 烧烤 | 麦当劳"), nil
		}
		return textResp(formatPollResult(poll, false)), nil

	case lower == "close" || lower == "clear" || lower == "end":
		poll, ok, err := loadPollWithVotes(ctx, d.KV, key, votesKey)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, model.ErrMissing("当前没有进行中的投票\n发起示例：/xvote 今晚吃啥 | 火锅 | 烧烤")
		}
		if _, err := d.KV.Del(ctx, key); err != nil {
			return nil, err
		}
		_, _ = d.KV.Del(ctx, votesKey)
		return textResp(formatPollResult(poll, true)), nil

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
		poll := groupPoll{
			Topic:     topic,
			Options:   options,
			CreatedBy: watchOwner(inv),
			CreatedAt: d.now().UTC(),
		}
		if _, err := d.KV.Del(ctx, votesKey); err != nil {
			return nil, err
		}
		if err := savePollMeta(ctx, d.KV, key, poll); err != nil {
			return nil, err
		}
		return textResp(formatPollResult(poll, false)), nil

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
			return nil, model.ErrMissing("当前没有进行中的投票\n发起示例：/xvote 今晚吃啥 | 火锅 | 烧烤")
		}
		if choice < 1 || choice > len(poll.Options) {
			return nil, model.ErrBadInput(fmt.Sprintf("选项编号需在 1~%d 之间", len(poll.Options)))
		}
		if _, err := d.KV.HSet(ctx, votesKey, watchOwner(inv), strconv.Itoa(choice-1)); err != nil {
			return nil, err
		}
		_ = d.KV.Expire(ctx, votesKey, voteTTL)
		pollWithVotes, ok, err := loadPollWithVotes(ctx, d.KV, key, votesKey)
		if err != nil {
			return nil, err
		}
		if ok {
			poll = pollWithVotes
		}
		return textResp(formatPollResult(poll, false)), nil
	}
}

func loadPoll(ctx context.Context, kv store.KVReader, key store.ScalarKey) (groupPoll, bool, error) {
	raw, ok, err := kv.Get(ctx, key)
	if err != nil || !ok {
		return groupPoll{}, false, err
	}
	var poll groupPoll
	if err := json.Unmarshal([]byte(raw), &poll); err != nil {
		return groupPoll{}, false, err
	}
	return poll, true, nil
}

func loadPollWithVotes(ctx context.Context, kv store.KVReader, key store.ScalarKey, votesKey store.HashKey) (groupPoll, bool, error) {
	poll, ok, err := loadPoll(ctx, kv, key)
	if err != nil || !ok {
		return groupPoll{}, false, err
	}
	rawVotes, err := kv.HGetAll(ctx, votesKey)
	if err != nil {
		return groupPoll{}, false, err
	}
	merged := make(map[string]int, len(poll.Votes)+len(rawVotes))
	maps.Copy(merged, poll.Votes)
	for voter, idxStr := range rawVotes {
		if idx, convErr := strconv.Atoi(idxStr); convErr == nil {
			merged[voter] = idx
		}
	}
	poll.Votes = merged
	return poll, true, nil
}

func savePollMeta(ctx context.Context, kv store.KVStore, key store.ScalarKey, poll groupPoll) error {
	raw, err := json.Marshal(poll)
	if err != nil {
		return err
	}
	return kv.SetEX(ctx, key, string(raw), voteTTL)
}

func formatPollResult(poll groupPoll, closed bool) string {
	counts := make([]int, len(poll.Options))
	total := 0
	for _, idx := range poll.Votes {
		if idx >= 0 && idx < len(counts) {
			counts[idx]++
			total++
		}
	}

	header := fmt.Sprintf("📊 投票: %s (共 %d 票)", poll.Topic, total)
	if closed {
		header = fmt.Sprintf("🏁 投票已结束: %s (共 %d 票)", poll.Topic, total)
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
		lines = append(lines, fmt.Sprintf("%d. %s\n   [%s] %d票 (%.0f%%)", i+1, opt, bar, c, pct))
	}
	if !closed {
		lines = append(lines, "发送 `/xvote <序号>` 投票/改票，`/xvote close` 结束")
	}
	return strings.Join(lines, "\n")
}

// ---------- Group Quote Board (quote) ----------

type groupQuote struct {
	Text    string    `json:"text"`
	AddedBy string    `json:"addedBy"`
	AddedAt time.Time `json:"addedAt"`
}

func handleQuote(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if d == nil || d.KV == nil {
		return nil, model.ErrServiceUnavailable("未配置存储服务（Redis/KV）")
	}
	key := store.QuotesKey(groupScope(inv))
	sub, tail := splitArg(rest)
	subLower := strings.ToLower(sub)

	if subLower == "add" {
		text := firstNonEmptyArg(tail, inv.Ref)
		if text == "" {
			return nil, usageError("/xquote add <语录文本>（或回复一条消息发 /xquote add）", "/xquote add 先跑通测试再重构")
		}
		raw, err := json.Marshal(groupQuote{
			Text:    text,
			AddedBy: watchOwner(inv),
			AddedAt: d.now().UTC(),
		})
		if err != nil {
			return nil, err
		}
		if err := d.KV.AppendCappedList(ctx, key, maxSavedQuotes, 0, string(raw)); err != nil {
			return nil, err
		}
		return textResp("💬 已收录语录: " + modelTruncateSingleLine(text, 80)), nil
	}

	rawItems, err := d.KV.LRange(ctx, key, 0, -1)
	if err != nil {
		return nil, err
	}
	quotes := make([]groupQuote, 0, len(rawItems))
	for _, raw := range rawItems {
		var q groupQuote
		if err := json.Unmarshal([]byte(raw), &q); err == nil && q.Text != "" {
			quotes = append(quotes, q)
		}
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

func formatSingleQuote(q groupQuote) string {
	return fmt.Sprintf("💬 「%s」\n✍️ %s · %s",
		q.Text, q.AddedBy, q.AddedAt.In(shanghaiLoc).Format("2006-01-02"))
}
