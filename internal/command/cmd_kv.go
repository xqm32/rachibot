package command

import (
	"context"
	"encoding/json"
	"fmt"
	"maps"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

type historyEntry struct {
	Value     string    `json:"value"`
	UpdatedAt time.Time `json:"updatedAt"`
	UpdatedBy string    `json:"updatedBy"`
}

func handleLabels(_ context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
	entries := inv.Tags.Entries()
	lines := make([]string, 0, len(entries))
	for _, entry := range entries {
		if len(entry.Values) > 0 {
			lines = append(lines, entry.Key+": "+strings.Join(entry.Values, ", "))
		} else {
			lines = append(lines, entry.Key)
		}
	}
	return textResp(strings.Join(lines, "\n")), nil
}

func handleSnapshot(_ context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
	return jsonResp(map[string]any{
		"qq":    inv.QQ,
		"group": inv.Group,
		"msg":   inv.RawMsg,
		"ref":   inv.Ref,
		"image": model.TruncateRunes(inv.Image, 42),
	}), nil
}

func handleSet(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	key, value := splitArg(rest)
	if value == "" {
		value = inv.Ref
	}
	if key == "" || value == "" {
		return nil, usageError("/xset <键名> <内容>（或回复消息发 /xset <键名>）", "/xset /g gemini/gemini-2.5-pro")
	}

	if err := d.KV.Set(ctx, store.Key(key), value); err != nil {
		return nil, err
	}
	entryJSON, err := json.Marshal(historyEntry{
		Value:     value,
		UpdatedAt: d.now().UTC(),
		UpdatedBy: inv.QQ,
	})
	if err != nil {
		return nil, err
	}
	if err := d.KV.AppendCappedList(ctx, store.KeyHistory(key), 42, 0, string(entryJSON)); err != nil {
		return nil, err
	}
	return textResp(key + ": " + value), nil
}

func handleGetHistory(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	key, _ := splitArg(rest)
	if key == "" {
		key = inv.Ref
	}
	if key == "" {
		return nil, usageError("/xget history <键名>（或回复键名）", "/xget history /g")
	}
	histories, err := d.KV.LRange(ctx, store.KeyHistory(key), 0, -1)
	if err != nil {
		return nil, err
	}
	if len(histories) == 0 {
		return nil, model.ErrMissing(fmt.Sprintf("未找到 %s 的修改历史", key))
	}
	if inv.Tags.Has("raw") {
		return jsonResp(histories), nil
	}
	blocks := make([]string, 0, len(histories))
	for _, raw := range slices.Backward(histories) {
		var entry historyEntry
		if err := json.Unmarshal([]byte(raw), &entry); err != nil {
			return nil, err
		}
		blocks = append(blocks, strings.Join([]string{
			entry.Value,
			"⏱️ " + entry.UpdatedAt.In(shanghaiLoc).Format("2006-01-02 15:04:05"),
			"✍️ " + entry.UpdatedBy,
		}, "\n"))
	}
	return textResp(strings.Join(blocks, "\n=====\n")), nil
}

func handleGet(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	key, _ := splitArg(rest)
	if key == "" {
		key = inv.Ref
	}
	if key == "" {
		return nil, usageError("/xget <键名>（或回复键名）", "/xget /g")
	}
	val, ok, err := d.KV.Get(ctx, store.Key(key))
	if err != nil {
		return nil, err
	}
	if !ok {
		return nil, model.ErrMissing(fmt.Sprintf("未找到键 %s", key))
	}
	return textResp(val), nil
}

func handleEcho(_ context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if inv.Tags.Has("image") && inv.Image != "" {
		return textResp(inv.Image), nil
	}
	if inv.Tags.Has("ref") && inv.Ref != "" {
		return textResp(inv.Ref), nil
	}
	return textResp(rest), nil
}

func handleToggleFeature(ctx context.Context, d *Deps, inv dsl.Invocation, rest string, enable bool) (model.Response, error) {
	val := "false"
	if enable {
		val = "true"
	}
	feature, _ := splitArg(rest)
	if feature == "" {
		if enable {
			return nil, usageError("/xenable <功能名>", "/xenable context")
		}
		return nil, usageError("/xdisable <功能名>", "/xdisable context")
	}
	n, err := d.KV.HSet(ctx, store.FeatureKey(inv.QQ), feature, val)
	if err != nil {
		return nil, err
	}
	return textResp(strconv.FormatInt(n, 10)), nil
}

func handleFeatures(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	key := store.FeatureKey(inv.QQ)
	if inv.Tags.Has("reset") {
		n, err := d.KV.Del(ctx, key)
		if err != nil {
			return nil, err
		}
		return textResp(strconv.FormatInt(n, 10)), nil
	}
	features, err := d.KV.HGetAll(ctx, key)
	if err != nil {
		return nil, err
	}
	if inv.Tags.Has("raw") {
		return jsonResp(features), nil
	}
	keys := slices.Sorted(maps.Keys(features))
	lines := make([]string, len(keys))
	for i, k := range keys {
		lines[i] = k + ": " + features[k]
	}
	return textResp(strings.Join(lines, "\n")), nil
}
