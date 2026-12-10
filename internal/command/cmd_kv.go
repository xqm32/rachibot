package command

import (
	"context"
	"encoding/json"
	"fmt"
	"maps"
	"slices"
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
	if len(lines) == 0 {
		return textResp("📭 当前消息未携带任何标签"), nil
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
	if rest == "" {
		return nil, usageError("/xecho <内容>（支持 #ref / #image）", "/xecho hello")
	}
	return textResp(rest), nil
}

func handleToggleFeature(ctx context.Context, d *Deps, inv dsl.Invocation, rest string, enable bool) (model.Response, error) {
	val := "false"
	verb := "关闭"
	if enable {
		val = "true"
		verb = "开启"
	}
	feature, _ := splitArg(rest)
	featureLower := strings.ToLower(strings.TrimSpace(feature))
	if featureLower == "" {
		if enable {
			return nil, usageError("/xenable <功能名>", "/xenable context")
		}
		return nil, usageError("/xdisable <功能名>", "/xdisable context")
	}
	switch featureLower {
	case "context", "cheerio":
	default:
		return nil, model.ErrBadInput("支持的功能开关：context（自动上下文）、cheerio（链接正文抓取）\n示例：/xenable context")
	}
	if _, err := d.KV.HSet(ctx, store.PrefKey(inv.QQ, inv.Group), featureLower, val); err != nil {
		return nil, err
	}
	return textResp(fmt.Sprintf("✅ 已%s %s", verb, featureLower)), nil
}

func handleFeatures(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	key := store.PrefKey(inv.QQ, inv.Group)
	if inv.Tags.Has("reset") {
		if _, err := d.KV.Del(ctx, key); err != nil {
			return nil, err
		}
		return textResp("🧹 已重置当前会话偏好"), nil
	}
	features := make(map[string]string)
	if inv.Group != "" {
		if global, err := d.KV.HGetAll(ctx, store.PrefGlobalKey(inv.QQ)); err != nil {
			return nil, err
		} else {
			maps.Copy(features, global)
		}
	}
	scoped, err := d.KV.HGetAll(ctx, key)
	if err != nil {
		return nil, err
	}
	maps.Copy(features, scoped)
	if inv.Tags.Has("raw") {
		return jsonResp(features), nil
	}
	if len(features) == 0 {
		return textResp("📭 当前暂无自定义功能开关（可用 /xenable context 开启）"), nil
	}
	keys := slices.Sorted(maps.Keys(features))
	lines := make([]string, len(keys))
	for i, k := range keys {
		lines[i] = k + ": " + features[k]
	}
	return textResp(strings.Join(lines, "\n")), nil
}

func handleMigrate(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if d == nil || d.KV == nil {
		return nil, model.ErrServiceUnavailable("未配置存储服务（Redis/KV）")
	}
	arg := strings.ToLower(strings.TrimSpace(rest))
	dryRun := inv.Tags.Has("dry") || inv.Tags.Has("dry-run")
	cleanup := inv.Tags.Has("cleanup")
	switch arg {
	case "":
	case "dry", "dry-run":
		dryRun = true
	case "cleanup":
		cleanup = true
	default:
		return nil, usageError("/xmigrate [dry|cleanup]", "/xmigrate dry")
	}
	report, err := store.MigrateV1ToV2(ctx, d.KV, store.MigrateOptions{
		DryRun:  dryRun,
		Cleanup: cleanup,
	})
	if err != nil {
		return nil, err
	}
	return textResp(report.Format()), nil
}
