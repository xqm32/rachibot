package command

import (
	"context"
	"encoding/json"
	"fmt"
	"maps"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

var (
	setRefRe     = regexp.MustCompile(`(?s)^set\s+(\S+)`)
	setKeyValRe  = regexp.MustCompile(`(?s)^set\s+(\S+)\s+(.+)$`)
	getHistoryRe = regexp.MustCompile(`(?s)^get history\s+(\S+)`)
	getKeyRe     = regexp.MustCompile(`(?s)^get\s+(\S+)`)
	echoRe       = regexp.MustCompile(`(?s)^echo\s*(.*)$`)
	enableRe     = regexp.MustCompile(`(?s)^enable\s+(\S+)`)
	disableRe    = regexp.MustCompile(`(?s)^disable\s+(\S+)`)
)

type historyEntry struct {
	Value     string    `json:"value"`
	UpdatedAt time.Time `json:"updatedAt"`
	UpdatedBy string    `json:"updatedBy"`
}

func handleLabels(_ context.Context, _ *Deps, inv *dsl.Invocation) (model.Response, error) {
	lines := make([]string, 0, len(inv.LabelOrder))
	for _, entry := range inv.OrderedLabels() {
		if len(entry.Values) > 0 {
			lines = append(lines, entry.Key+": "+strings.Join(entry.Values, ", "))
		} else {
			lines = append(lines, entry.Key)
		}
	}
	return textResp(strings.Join(lines, "\n")), nil
}

func handleSnapshot(_ context.Context, _ *Deps, inv *dsl.Invocation) (model.Response, error) {
	return jsonResp(map[string]any{
		"qq":    inv.QQ,
		"group": inv.Group,
		"msg":   inv.RawMsg,
		"ref":   inv.Ref,
		"image": model.TruncateRunes(inv.Image, 42),
	}), nil
}

func handleSet(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
	var key, value string
	if inv.Ref != "" {
		m := setRefRe.FindStringSubmatch(inv.Msg)
		if m == nil {
			return model.Response{}, model.ErrBadInput("invalid set command")
		}
		key, value = m[1], inv.Ref
	} else {
		m := setKeyValRe.FindStringSubmatch(inv.Msg)
		if m == nil {
			return model.Response{}, model.ErrBadInput("invalid set command")
		}
		key, value = m[1], m[2]
	}

	if err := d.KV.Set(ctx, store.Key(key), value); err != nil {
		return model.Response{}, err
	}
	entryJSON, err := json.Marshal(historyEntry{
		Value:     value,
		UpdatedAt: d.now().UTC(),
		UpdatedBy: inv.QQ,
	})
	if err != nil {
		return model.Response{}, err
	}
	histKey := store.KeyHistory(key)
	if err := d.KV.RPush(ctx, histKey, string(entryJSON)); err != nil {
		return model.Response{}, err
	}
	if err := d.KV.LTrim(ctx, histKey, -42, -1); err != nil {
		return model.Response{}, err
	}
	return textResp(key + ": " + value), nil
}

func handleGetHistory(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
	key := inv.Ref
	if key == "" {
		m := getHistoryRe.FindStringSubmatch(inv.Msg)
		if m == nil {
			return model.Response{}, model.ErrBadInput("invalid get history command")
		}
		key = m[1]
	}
	histories, err := d.KV.LRange(ctx, store.KeyHistory(key), 0, -1)
	if err != nil {
		return model.Response{}, err
	}
	if len(histories) == 0 {
		return model.Response{}, model.ErrMissing(fmt.Sprintf("key %s history not found", key))
	}
	if inv.Tags.Has("raw") {
		return jsonResp(histories), nil
	}
	blocks := make([]string, 0, len(histories))
	for i := len(histories) - 1; i >= 0; i-- {
		var entry historyEntry
		if err := json.Unmarshal([]byte(histories[i]), &entry); err != nil {
			return model.Response{}, err
		}
		blocks = append(blocks, strings.Join([]string{
			entry.Value,
			"⏱️ " + entry.UpdatedAt.In(shanghaiLoc).Format("2006-01-02 15:04:05"),
			"✍️ " + entry.UpdatedBy,
		}, "\n"))
	}
	return textResp(strings.Join(blocks, "\n=====\n")), nil
}

func handleGet(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
	key := inv.Ref
	if key == "" {
		m := getKeyRe.FindStringSubmatch(inv.Msg)
		if m == nil {
			return model.Response{}, model.ErrBadInput("invalid get command")
		}
		key = m[1]
	}
	val, ok, err := d.KV.Get(ctx, store.Key(key))
	if err != nil {
		return model.Response{}, err
	}
	if !ok {
		return model.Response{}, model.ErrMissing(fmt.Sprintf("key %s not found", key))
	}
	return textResp(val), nil
}

func handleEcho(inv *dsl.Invocation) (model.Response, error) {
	if inv.Tags.Has("image") && inv.Image != "" {
		return textResp(inv.Image), nil
	}
	if inv.Tags.Has("ref") && inv.Ref != "" {
		return textResp(inv.Ref), nil
	}
	m := echoRe.FindStringSubmatch(inv.Msg)
	if m == nil {
		return model.Response{}, model.ErrBadInput("invalid echo command")
	}
	return textResp(m[1]), nil
}

func handleToggleFeature(ctx context.Context, d *Deps, inv *dsl.Invocation, enable bool) (model.Response, error) {
	re, verb, val := disableRe, "disable", "false"
	if enable {
		re, verb, val = enableRe, "enable", "true"
	}
	m := re.FindStringSubmatch(inv.Msg)
	if m == nil {
		return model.Response{}, model.ErrBadInput("invalid " + verb + " command")
	}
	n, err := d.KV.HSet(ctx, store.FeatureKey(inv.QQ), m[1], val)
	if err != nil {
		return model.Response{}, err
	}
	return textResp(strconv.FormatInt(n, 10)), nil
}

func handleFeatures(ctx context.Context, d *Deps, inv *dsl.Invocation) (model.Response, error) {
	key := store.FeatureKey(inv.QQ)
	if inv.Tags.Has("reset") {
		n, err := d.KV.Del(ctx, key)
		if err != nil {
			return model.Response{}, err
		}
		return textResp(strconv.FormatInt(n, 10)), nil
	}
	features, err := d.KV.HGetAll(ctx, key)
	if err != nil {
		return model.Response{}, err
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
