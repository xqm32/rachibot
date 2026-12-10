package command

import (
	"context"
	"encoding/json"
	"maps"
	"slices"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/ui"
)

type historyEntry struct {
	Value     string    `json:"value"`
	UpdatedAt time.Time `json:"updatedAt"`
	UpdatedBy string    `json:"updatedBy"`
}

func handleLabels(ctx context.Context, _ *Deps, inv dsl.Invocation) (model.Response, error) {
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
		return textResp(i18n.Pick(ctx, "📭 当前消息未携带任何标签", "📭 No tags on this message")), nil
	}
	return textResp(strings.Join(lines, "\n")), nil
}

func requireKV(ctx context.Context, d *Deps) error {
	if d == nil || d.KV == nil {
		return model.ErrServiceUnavailable(i18n.Pick(ctx, "未配置存储服务（Redis/KV）", "Storage backend (Redis/KV) is not configured"))
	}
	return nil
}

func handleLang(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	arg := strings.ToLower(strings.TrimSpace(rest))
	if arg == "" {
		cur := i18n.FromContext(ctx)
		return textResp(i18n.ByLocaleF(cur,
			"🌐 当前语言：%s（默认 zh）\n切换：/x lang zh | /x lang en | /x lang reset\n单次覆盖：/x#en / /x#zh",
			"🌐 Current language: %s (default zh)\nSwitch: /x lang zh | /x lang en | /x lang reset\nOne-off override: /x#en / /x#zh",
			cur.String(),
		)), nil
	}
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	prefKey := store.PrefKey(inv.QQ, inv.Group)
	if arg == "reset" || arg == "clear" || arg == "default" {
		if _, err := d.KV.HDel(ctx, prefKey, "lang"); err != nil {
			return nil, err
		}
		return textResp("🌐 已恢复默认语言：zh（中文）"), nil
	}
	loc, ok := i18n.ParseLocale(arg)
	if !ok {
		return nil, usageErrorCtx(ctx,
			"/x lang [zh|en|reset]", "/x lang en",
			"/x lang [zh|en|reset]", "/x lang en",
		)
	}
	if _, err := d.KV.HSet(ctx, prefKey, "lang", loc.String()); err != nil {
		return nil, err
	}
	return textResp(i18n.ByLocale(
		loc,
		"🌐 已切换当前会话语言为：zh（简体中文）",
		"🌐 Language switched to: en (English)",
	)), nil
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
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	key, value := splitArg(rest)
	if value == "" {
		value = inv.Ref
	}
	if key == "" || value == "" {
		return nil, usageErrorCtx(ctx,
			"/x set <键名> <内容>（或回复消息发 /x set <键名>）", "/x set /g gemini/gemini-2.5-pro",
			"/x set <key> <value> (or reply to a message with /x set <key>)", "/x set /g gemini/gemini-2.5-pro",
		)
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
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	key, _ := splitArg(rest)
	if key == "" {
		key = inv.Ref
	}
	if key == "" {
		return nil, usageErrorCtx(ctx,
			"/x get history <键名>（或回复键名）", "/x get history /g",
			"/x get history <key> (or reply to a key)", "/x get history /g",
		)
	}
	histories, err := d.KV.LRange(ctx, store.KeyHistory(key), 0, -1)
	if err != nil {
		return nil, err
	}
	if len(histories) == 0 {
		return nil, model.ErrMissing(i18n.PickF(ctx, "未找到 %s 的修改历史", "No history found for %s", key))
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
	return textResp(strings.Join(blocks, "\n"+ui.Divider+"\n")), nil
}

func handleGet(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	key, _ := splitArg(rest)
	if key == "" {
		key = inv.Ref
	}
	if key == "" {
		return nil, usageErrorCtx(ctx,
			"/x get <键名>（或回复键名）", "/x get /g",
			"/x get <key> (or reply to a key)", "/x get /g",
		)
	}
	val, ok, err := d.KV.Get(ctx, store.Key(key))
	if err != nil {
		return nil, err
	}
	if !ok {
		return nil, model.ErrMissing(i18n.PickF(ctx, "未找到键 %s", "Key %s not found", key))
	}
	return textResp(val), nil
}

func handleEcho(ctx context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if inv.Tags.Has("image") && inv.Image != "" {
		return textResp(inv.Image), nil
	}
	if inv.Tags.Has("ref") && inv.Ref != "" {
		return textResp(inv.Ref), nil
	}
	if rest == "" {
		return nil, usageErrorCtx(ctx,
			"/x echo <内容>（支持 #ref / #image）", "/x echo hello",
			"/x echo <text> (supports #ref / #image)", "/x echo hello",
		)
	}
	return textResp(rest), nil
}

func handleToggleFeature(ctx context.Context, d *Deps, inv dsl.Invocation, rest string, enable bool) (model.Response, error) {
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	val := "false"
	verbZh, verbEn := "关闭", "Disabled"
	if enable {
		val = "true"
		verbZh, verbEn = "开启", "Enabled"
	}
	feature, _ := splitArg(rest)
	featureLower := strings.ToLower(strings.TrimSpace(feature))
	if featureLower == "" {
		if enable {
			return nil, usageErrorCtx(ctx, "/x enable <功能名>", "/x enable context", "/x enable <feature>", "/x enable context")
		}
		return nil, usageErrorCtx(ctx, "/x disable <功能名>", "/x disable context", "/x disable <feature>", "/x disable context")
	}
	switch featureLower {
	case "context", "cheerio":
	default:
		return nil, model.ErrBadInput(i18n.Pick(ctx,
			"支持的功能开关：context（自动上下文）、cheerio（链接正文抓取）\n示例：/x enable context",
			"Supported toggles: context (auto context), cheerio (link fetching)\nExample: /x enable context",
		))
	}
	if _, err := d.KV.HSet(ctx, store.PrefKey(inv.QQ, inv.Group), featureLower, val); err != nil {
		return nil, err
	}
	return textResp(i18n.PickF(ctx, "✅ 已%s %s", "✅ %s %s", i18n.Pick(ctx, verbZh, verbEn), featureLower)), nil
}

func handleFeatures(ctx context.Context, d *Deps, inv dsl.Invocation) (model.Response, error) {
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	key := store.PrefKey(inv.QQ, inv.Group)
	if inv.Tags.Has("reset") {
		if _, err := d.KV.Del(ctx, key); err != nil {
			return nil, err
		}
		return textResp(i18n.Pick(ctx, "🧹 已重置当前会话偏好", "🧹 Session preferences reset")), nil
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
		return textResp(i18n.Pick(ctx, "📭 当前暂无自定义功能开关（可用 /x enable context 开启）", "📭 No custom toggles set (use /x enable context)")), nil
	}
	keys := slices.Sorted(maps.Keys(features))
	lines := make([]string, len(keys))
	for i, k := range keys {
		lines[i] = k + ": " + features[k]
	}
	return textResp(strings.Join(lines, "\n")), nil
}

func handleMigrate(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if err := requireKV(ctx, d); err != nil {
		return nil, err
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
		return nil, usageErrorCtx(ctx, "/x migrate [dry|cleanup]", "/x migrate dry", "/x migrate [dry|cleanup]", "/x migrate dry")
	}
	report, err := store.MigrateV1ToV2(ctx, d.KV, store.MigrateOptions{
		DryRun:  dryRun,
		Cleanup: cleanup,
	})
	if err != nil {
		return nil, err
	}
	return textResp(report.FormatLocale(i18n.FromContext(ctx))), nil
}
