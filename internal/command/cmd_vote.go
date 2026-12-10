package command

import (
	"context"
	"encoding/json"
	"fmt"
	"maps"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/ui"
)

const voteTTL = 24 * time.Hour

type groupPoll struct {
	ID        string         `json:"id,omitempty"`
	Topic     string         `json:"topic"`
	Options   []string       `json:"options"`
	Votes     map[string]int `json:"votes,omitempty"` // legacy embedded map, merged with VoteVotesKey hash
	CreatedBy string         `json:"createdBy"`
	CreatedAt time.Time      `json:"createdAt"`
}

func handleVote(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if err := requireKV(ctx, d); err != nil {
		return nil, err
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
