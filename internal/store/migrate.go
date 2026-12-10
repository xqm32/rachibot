package store

import (
	"cmp"
	"context"
	"encoding/json"
	"fmt"
	"maps"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/i18n"
)

const (
	contextDefaultTTL = 2 * time.Hour
	usageDefaultTTL   = 30 * 24 * time.Hour
	voteDefaultTTL    = 24 * time.Hour
	logsDefaultTTL    = time.Hour
)

// MigrateOptions controls V1 -> V2 Redis keyspace migration.
type MigrateOptions struct {
	DryRun  bool
	Cleanup bool
}

// MigrateReport summarizes a V1 -> V2 Redis migration pass.
type MigrateReport struct {
	DryRun     bool
	Cleanup    bool
	Scanned    int
	Migrated   int
	Skipped    int
	Cleaned    int
	ByCategory map[string]int
	Unmatched  []string
	Collisions []string
	Warnings   []string
}

// Format renders r as a human-readable simplified Chinese report.
func (r MigrateReport) Format() string {
	return r.FormatLocale(i18n.Zh)
}

// FormatLocale renders r as a clean, proportional-font friendly report in loc (keys only, never values).
func (r MigrateReport) FormatLocale(loc i18n.Locale) string {
	mode := i18n.ByLocale(loc, "正式迁移", "Live Migration")
	if r.DryRun {
		mode = i18n.ByLocale(loc, "预演（Dry-Run，未写入）", "Dry-Run (no writes)")
	}
	var b strings.Builder
	fmt.Fprintf(&b, "📦 Redis Schema v2 · %s\n", mode)
	fmt.Fprintf(&b, i18n.ByLocale(loc,
		"• 扫描旧键：%d\n• 迁移成功：%d\n• 幂等跳过：%d\n",
		"• Scanned legacy keys: %d\n• Migrated: %d\n• Skipped (idempotent): %d\n",
	), r.Scanned, r.Migrated, r.Skipped)
	if r.Cleanup {
		fmt.Fprintf(&b, i18n.ByLocale(loc, "• 清理旧键：%d\n", "• Cleaned legacy keys: %d\n"), r.Cleaned)
	}
	if len(r.ByCategory) > 0 {
		b.WriteString(i18n.ByLocale(loc, "• 分类明细：", "• By category: "))
		cats := slices.Sorted(maps.Keys(r.ByCategory))
		parts := make([]string, len(cats))
		for i, c := range cats {
			parts[i] = fmt.Sprintf("%s=%d", c, r.ByCategory[c])
		}
		b.WriteString(strings.Join(parts, ", "))
		b.WriteByte('\n')
	}
	for _, w := range r.Warnings {
		fmt.Fprintf(&b, "⚠️ %s\n", w)
	}
	if len(r.Unmatched) > 0 {
		const maxShow = 50
		shown := r.Unmatched
		suffix := ""
		if len(shown) > maxShow {
			suffix = fmt.Sprintf(" ... (+%d)", len(shown)-maxShow)
			shown = shown[:maxShow]
		}
		fmt.Fprintf(&b, i18n.ByLocale(loc,
			"• 未匹配旧键（%d，不会清理）：%s%s\n",
			"• Unmatched keys (%d, preserved): %s%s\n",
		), len(r.Unmatched), strings.Join(shown, ", "), suffix)
	}
	if len(r.Collisions) > 0 {
		const maxShow = 50
		shown := r.Collisions
		if len(shown) > maxShow {
			shown = shown[:maxShow]
		}
		fmt.Fprintf(&b, i18n.ByLocale(loc,
			"• 重名冲突键（%d，映射到同一 v2 键）：\n",
			"• Key collisions (%d, mapped to same v2 key):\n",
		), len(r.Collisions))
		for _, entry := range shown {
			fmt.Fprintf(&b, "  - %s\n", entry)
		}
		if len(r.Collisions) > maxShow {
			fmt.Fprintf(&b, "  - ... (+%d)\n", len(r.Collisions)-maxShow)
		}
	}
	return strings.TrimSpace(b.String())
}

var legacyScanPatterns = []string{
	"key:*",
	"feature:*",
	"context:*",
	"usage:*",
	"watch:*",
	"vote:*",
	"quotes:*",
	"todo:*",
	"logs:*",
}

// DryRunMigrateV1ToV2 previews a V1 -> V2 Redis migration using only read-only KVReadScanner
// operations, making dry-run passes statically incapable of mutating Redis.
func DryRunMigrateV1ToV2(ctx context.Context, kv KVReadScanner, opts MigrateOptions) (MigrateReport, error) {
	opts.DryRun = true
	return runMigrateV1ToV2(ctx, kv, nil, opts)
}

// MigrateV1ToV2 idempotently copies legacy V1 Redis keys into the rb:v2: schema.
// Unless Cleanup is true (and DryRun is false), legacy V1 keys are left intact for instant rollback.
func MigrateV1ToV2(ctx context.Context, kv KVStore, opts MigrateOptions) (MigrateReport, error) {
	if opts.DryRun {
		return DryRunMigrateV1ToV2(ctx, kv, opts)
	}
	return runMigrateV1ToV2(ctx, kv, kv, opts)
}

func runMigrateV1ToV2(ctx context.Context, reader KVReadScanner, writer KVStore, opts MigrateOptions) (MigrateReport, error) {
	report := MigrateReport{
		DryRun:     opts.DryRun,
		Cleanup:    opts.Cleanup,
		ByCategory: make(map[string]int),
	}

	seen := make(map[string]struct{})
	var legacyKeys []string
	for _, pat := range legacyScanPatterns {
		batch, err := reader.Scan(ctx, pat, 256)
		if err != nil {
			return report, err
		}
		for _, k := range batch {
			if strings.HasPrefix(k, "rb:v2:") {
				continue
			}
			if _, ok := seen[k]; ok {
				continue
			}
			seen[k] = struct{}{}
			legacyKeys = append(legacyKeys, k)
		}
	}
	slices.SortFunc(legacyKeys, compareLegacyKeyOrder)
	report.Scanned = len(legacyKeys)

	type cleanupCandidate struct {
		dstSlot string
		v1Key   RedisKey
	}
	var candidates []cleanupCandidate
	dstSources := make(map[string][]string)
	for _, rawKey := range legacyKeys {
		res, err := migrateSingleV1Key(ctx, reader, writer, rawKey)
		if err != nil {
			return report, fmt.Errorf("migrate key %q: %w", rawKey, err)
		}
		if res.warning != "" {
			report.Warnings = append(report.Warnings, res.warning)
		}
		if res.cat == "" {
			report.Unmatched = append(report.Unmatched, rawKey)
		} else {
			if res.dstSlot != "" {
				dstSources[res.dstSlot] = append(dstSources[res.dstSlot], rawKey)
			}
			if res.migrated {
				report.Migrated++
				report.ByCategory[res.cat]++
			} else {
				report.Skipped++
			}
		}
		if res.v1Key != nil && res.v2Exists {
			candidates = append(candidates, cleanupCandidate{dstSlot: res.dstSlot, v1Key: res.v1Key})
		}
	}
	collidedSlots := make(map[string]struct{})
	for _, dstSlot := range slices.Sorted(maps.Keys(dstSources)) {
		srcs := dstSources[dstSlot]
		if len(srcs) > 1 {
			collidedSlots[dstSlot] = struct{}{}
			report.Collisions = append(report.Collisions, fmt.Sprintf("%s <= %s", dstSlot, strings.Join(srcs, ", ")))
		}
	}
	cleanupKeys := make([]RedisKey, 0, len(candidates))
	for _, cand := range candidates {
		if _, collided := collidedSlots[cand.dstSlot]; collided {
			continue
		}
		cleanupKeys = append(cleanupKeys, cand.v1Key)
	}

	if writer != nil {
		if _, err := writer.HSet(ctx, MetaKey(), "version", "2"); err != nil {
			return report, err
		}
		if _, err := writer.HSet(ctx, MetaKey(), "migrated_at", time.Now().UTC().Format(time.RFC3339)); err != nil {
			return report, err
		}
		if report.Migrated > 0 {
			if _, err := writer.HSet(ctx, MetaKey(), "migrated_keys", strconv.Itoa(report.Migrated)); err != nil {
				return report, err
			}
		}
	}

	if opts.Cleanup {
		if writer == nil {
			report.Cleaned = len(cleanupKeys)
		} else {
			for _, k := range cleanupKeys {
				n, err := writer.Del(ctx, k)
				if err != nil {
					return report, err
				}
				report.Cleaned += int(n)
			}
		}
	}

	return report, nil
}

type migrateKeyResult struct {
	cat      string
	dstSlot  string
	migrated bool
	v2Exists bool
	v1Key    RedisKey
	warning  string
}

func migrateSingleV1Key(
	ctx context.Context,
	reader KVReadScanner,
	writer KVStore,
	rawKey string,
) (migrateKeyResult, error) {
	switch {
	case strings.HasPrefix(rawKey, "key:") && strings.HasSuffix(rawKey, ":history") && len(rawKey) > len("key::history"):
		name := strings.TrimSuffix(strings.TrimPrefix(rawKey, "key:"), ":history")
		_, _, dst := ParseConfigKey(name)
		v1 := rawListKey(rawKey)
		mig, exists, mErr := mergeHistoryListKey(ctx, reader, writer, v1, dst, 42)
		return migrateKeyResult{cat: "audit", dstSlot: dst.String(), migrated: mig, v2Exists: exists, v1Key: v1}, mErr

	case strings.HasPrefix(rawKey, "key:"):
		name := strings.TrimPrefix(rawKey, "key:")
		if name == "" {
			return migrateKeyResult{}, nil
		}
		kind, dst, _ := ParseConfigKey(name)
		var warn string
		if name == "$lol" {
			warn = i18n.Pick(ctx,
				"检测到旧配置 key:$lol，已迁移至 rb:v2:cfg:lol，建议长期改用环境变量配置秘钥",
				"Legacy key:$lol migrated to rb:v2:cfg:lol; consider moving secrets to environment variables",
			)
		}
		v1 := rawScalarKey(rawKey)
		mig, exists, mErr := migrateScalarKey(ctx, reader, writer, v1, dst, 0)
		return migrateKeyResult{cat: kind.String(), dstSlot: dst.String(), migrated: mig, v2Exists: exists, v1Key: v1, warning: warn}, mErr

	case strings.HasPrefix(rawKey, "feature:"):
		qq := strings.TrimPrefix(rawKey, "feature:")
		if qq == "" {
			return migrateKeyResult{}, nil
		}
		v1 := rawHashKey(rawKey)
		dst := PrefGlobalKey(qq)
		mig, exists, mErr := migrateHashFields(ctx, reader, writer, v1, dst, "", 0)
		return migrateKeyResult{cat: "pref", dstSlot: dst.String(), migrated: mig, v2Exists: exists, v1Key: v1}, mErr

	case strings.HasPrefix(rawKey, "context:"):
		rest := strings.TrimPrefix(rawKey, "context:")
		if rest == "" {
			return migrateKeyResult{}, nil
		}
		qq, group, _ := strings.Cut(rest, ":")
		v1 := rawListKey(rawKey)
		dst := ContextKey(qq, group)
		mig, exists, mErr := migrateListKey(ctx, reader, writer, v1, dst, 42, contextDefaultTTL)
		return migrateKeyResult{cat: "context", dstSlot: dst.String(), migrated: mig, v2Exists: exists, v1Key: v1}, mErr

	case strings.HasPrefix(rawKey, "usage:") && strings.HasSuffix(rawKey, ":last"):
		rest := strings.TrimSuffix(strings.TrimPrefix(rawKey, "usage:"), ":last")
		if rest == "" {
			return migrateKeyResult{}, nil
		}
		qq, group, _ := strings.Cut(rest, ":")
		v1 := rawScalarKey(rawKey)
		val, found, getErr := reader.Get(ctx, v1)
		if getErr != nil || !found {
			return migrateKeyResult{cat: "usage", dstSlot: UsageKey(qq, group).String(), v1Key: v1}, getErr
		}
		dst := UsageKey(qq, group)
		_, hasLast, hErr := reader.HGet(ctx, dst, "last")
		if hErr != nil {
			return migrateKeyResult{cat: "usage", dstSlot: dst.String(), v1Key: v1}, hErr
		}
		if hasLast {
			return migrateKeyResult{cat: "usage", dstSlot: dst.String(), v2Exists: true, v1Key: v1}, nil
		}
		if writer == nil {
			return migrateKeyResult{cat: "usage", dstSlot: dst.String(), migrated: true, v2Exists: true, v1Key: v1}, nil
		}
		ttl := resolveTTL(ctx, reader, v1, usageDefaultTTL)
		if _, setErr := writer.HSet(ctx, dst, "last", val); setErr != nil {
			return migrateKeyResult{cat: "usage", dstSlot: dst.String(), v1Key: v1}, setErr
		}
		_ = writer.Expire(ctx, dst, ttl)
		return migrateKeyResult{cat: "usage", dstSlot: dst.String(), migrated: true, v2Exists: true, v1Key: v1}, nil

	case strings.HasPrefix(rawKey, "watch:"):
		qq := strings.TrimPrefix(rawKey, "watch:")
		if qq == "" {
			return migrateKeyResult{}, nil
		}
		v1 := rawScalarKey(rawKey)
		dst := WatchKey(qq)
		mig, exists, mErr := migrateScalarKey(ctx, reader, writer, v1, dst, 0)
		return migrateKeyResult{cat: "watch", dstSlot: dst.String(), migrated: mig, v2Exists: exists, v1Key: v1}, mErr

	case strings.HasPrefix(rawKey, "quotes:"):
		group := strings.TrimPrefix(rawKey, "quotes:")
		if group == "" {
			return migrateKeyResult{}, nil
		}
		v1 := rawListKey(rawKey)
		dst := QuoteKey(group)
		items, lErr := reader.LRange(ctx, v1, 0, -1)
		if lErr != nil || len(items) == 0 {
			return migrateKeyResult{cat: "quote", dstSlot: dst.String(), v1Key: v1}, lErr
		}
		existing, hErr := reader.HGetAll(ctx, dst)
		if hErr != nil {
			return migrateKeyResult{cat: "quote", dstSlot: dst.String(), v1Key: v1}, hErr
		}
		if _, hasSeq := existing["_seq"]; hasSeq {
			return migrateKeyResult{cat: "quote", dstSlot: dst.String(), v2Exists: true, v1Key: v1}, nil
		}
		if writer == nil {
			return migrateKeyResult{cat: "quote", dstSlot: dst.String(), migrated: true, v2Exists: true, v1Key: v1}, nil
		}
		for i, raw := range items {
			field := strconv.Itoa(i + 1)
			if _, ok := existing[field]; ok {
				continue
			}
			if _, err := writer.HSet(ctx, dst, field, raw); err != nil {
				return migrateKeyResult{cat: "quote", dstSlot: dst.String(), v1Key: v1}, err
			}
		}
		if _, err := writer.HSet(ctx, dst, "_seq", strconv.Itoa(len(items))); err != nil {
			return migrateKeyResult{cat: "quote", dstSlot: dst.String(), v1Key: v1}, err
		}
		return migrateKeyResult{cat: "quote", dstSlot: dst.String(), migrated: true, v2Exists: true, v1Key: v1}, nil

	case strings.HasPrefix(rawKey, "vote:") && strings.HasSuffix(rawKey, ":votes"):
		group := strings.TrimSuffix(strings.TrimPrefix(rawKey, "vote:"), ":votes")
		if group == "" {
			return migrateKeyResult{}, nil
		}
		v1 := rawHashKey(rawKey)
		dst := VoteKey(group)
		mig, exists, mErr := migrateHashFields(ctx, reader, writer, v1, dst, "v:", 0)
		if mErr == nil && mig && writer != nil {
			_ = writer.Expire(ctx, dst, resolveVoteTTL(ctx, reader, group, dst))
		}
		return migrateKeyResult{cat: "vote_choices", dstSlot: dst.String() + "#votes", migrated: mig, v2Exists: exists, v1Key: v1}, mErr

	case strings.HasPrefix(rawKey, "vote:"):
		group := strings.TrimPrefix(rawKey, "vote:")
		if group == "" {
			return migrateKeyResult{}, nil
		}
		v1 := rawScalarKey(rawKey)
		dst := VoteKey(group)
		slot := dst.String() + "#meta"
		metaJSON, found, getErr := reader.Get(ctx, v1)
		if getErr != nil || !found {
			return migrateKeyResult{cat: "vote", dstSlot: slot, v1Key: v1}, getErr
		}
		_, hasMeta, hErr := reader.HGet(ctx, dst, "_meta")
		if hErr != nil {
			return migrateKeyResult{cat: "vote", dstSlot: slot, v1Key: v1}, hErr
		}
		if hasMeta {
			return migrateKeyResult{cat: "vote", dstSlot: slot, v2Exists: true, v1Key: v1}, nil
		}
		if writer == nil {
			return migrateKeyResult{cat: "vote", dstSlot: slot, migrated: true, v2Exists: true, v1Key: v1}, nil
		}
		ttl := resolveVoteTTL(ctx, reader, group, dst)
		if _, err := writer.HSet(ctx, dst, "_meta", metaJSON); err != nil {
			return migrateKeyResult{cat: "vote", dstSlot: slot, v1Key: v1}, err
		}
		_ = writer.Expire(ctx, dst, ttl)
		return migrateKeyResult{cat: "vote", dstSlot: slot, migrated: true, v2Exists: true, v1Key: v1}, nil

	case strings.HasPrefix(rawKey, "todo:model:"):
		return migrateKeyResult{}, nil

	case strings.HasPrefix(rawKey, "todo:"):
		scope := strings.TrimPrefix(rawKey, "todo:")
		if scope == "" {
			return migrateKeyResult{}, nil
		}
		v1 := rawScalarKey(rawKey)
		dst := TodoKey(scope)
		mig, exists, mErr := migrateScalarKey(ctx, reader, writer, v1, dst, 0)
		return migrateKeyResult{cat: "todo", dstSlot: dst.String(), migrated: mig, v2Exists: exists, v1Key: v1}, mErr

	case strings.HasPrefix(rawKey, "logs:"):
		group := strings.TrimPrefix(rawKey, "logs:")
		if group == "" {
			return migrateKeyResult{}, nil
		}
		v1 := rawScalarKey(rawKey)
		dst := LogsKey(group)
		mig, exists, mErr := migrateScalarKey(ctx, reader, writer, v1, dst, logsDefaultTTL)
		return migrateKeyResult{cat: "logs", dstSlot: dst.String(), migrated: mig, v2Exists: exists, v1Key: v1}, mErr

	default:
		return migrateKeyResult{}, nil
	}
}

func resolveOptionalTTL(ctx context.Context, kv KVReadScanner, key RedisKey) time.Duration {
	if kv == nil {
		return 0
	}
	ttl, err := kv.TTL(ctx, key)
	if err == nil && ttl > 0 {
		return ttl
	}
	return 0
}

func resolveTTL(ctx context.Context, kv KVReadScanner, key RedisKey, fallback time.Duration) time.Duration {
	if fallback <= 0 {
		return fallback
	}
	if ttl := resolveOptionalTTL(ctx, kv, key); ttl > 0 {
		return ttl
	}
	return fallback
}

func resolveVoteTTL(ctx context.Context, kv KVReadScanner, group string, dst HashKey) time.Duration {
	best := max(
		resolveOptionalTTL(ctx, kv, rawScalarKey("vote:"+group)),
		resolveOptionalTTL(ctx, kv, rawHashKey("vote:"+group+":votes")),
		resolveOptionalTTL(ctx, kv, dst),
	)
	if best > 0 {
		return best
	}
	return voteDefaultTTL
}

func migrateScalarKey(ctx context.Context, reader KVReadScanner, writer KVStore, src, dst ScalarKey, defaultTTL time.Duration) (migrated, exists bool, err error) {
	val, srcFound, err := reader.Get(ctx, src)
	if err != nil || !srcFound {
		return false, false, err
	}
	_, dstFound, err := reader.Get(ctx, dst)
	if err != nil {
		return false, false, err
	}
	if dstFound {
		return false, true, nil
	}
	if writer == nil {
		return true, true, nil
	}
	ttl := resolveTTL(ctx, reader, src, defaultTTL)
	if ttl > 0 {
		err = writer.SetEX(ctx, dst, val, ttl)
	} else {
		err = writer.Set(ctx, dst, val)
	}
	return err == nil, err == nil, err
}

func migrateListKey(ctx context.Context, reader KVReadScanner, writer KVStore, src, dst ListKey, capLen int64, defaultTTL time.Duration) (migrated, exists bool, err error) {
	items, err := reader.LRange(ctx, src, 0, -1)
	if err != nil || len(items) == 0 {
		return false, false, err
	}
	dstItems, err := reader.LRange(ctx, dst, 0, 0)
	if err != nil {
		return false, false, err
	}
	if len(dstItems) > 0 {
		return false, true, nil
	}
	if writer == nil {
		return true, true, nil
	}
	ttl := resolveTTL(ctx, reader, src, defaultTTL)
	err = writer.AppendCappedList(ctx, dst, capLen, ttl, items...)
	return err == nil, err == nil, err
}

func migrateHashFields(ctx context.Context, reader KVReadScanner, writer KVStore, src, dst HashKey, fieldPrefix string, defaultTTL time.Duration) (migrated, exists bool, err error) {
	srcMap, err := reader.HGetAll(ctx, src)
	if err != nil || len(srcMap) == 0 {
		return false, false, err
	}
	dstMap, err := reader.HGetAll(ctx, dst)
	if err != nil {
		return false, false, err
	}
	var toCopy []string
	for k := range srcMap {
		dstField := fieldPrefix + k
		if _, ok := dstMap[dstField]; !ok {
			toCopy = append(toCopy, k)
		}
	}
	if len(toCopy) == 0 {
		return false, len(dstMap) > 0, nil
	}
	if writer == nil {
		return true, true, nil
	}
	slices.Sort(toCopy)
	for _, k := range toCopy {
		if _, err := writer.HSet(ctx, dst, fieldPrefix+k, srcMap[k]); err != nil {
			return false, false, err
		}
	}
	if defaultTTL > 0 {
		_ = writer.Expire(ctx, dst, resolveTTL(ctx, reader, src, defaultTTL))
	}
	return true, true, nil
}

func canonicalLegacyPriority(rawKey string) int {
	if !strings.HasPrefix(rawKey, "key:") {
		return 0
	}
	name := strings.TrimSuffix(strings.TrimPrefix(rawKey, "key:"), ":history")
	switch {
	case strings.HasPrefix(name, "//"), name == "/default":
		return 1
	default:
		return 0
	}
}

func compareLegacyKeyOrder(a, b string) int {
	if p := cmp.Compare(canonicalLegacyPriority(a), canonicalLegacyPriority(b)); p != 0 {
		return p
	}
	return cmp.Compare(a, b)
}

func mergeHistoryListKey(ctx context.Context, reader KVReadScanner, writer KVStore, src, dst ListKey, capLen int64) (migrated, exists bool, err error) {
	srcItems, err := reader.LRange(ctx, src, 0, -1)
	if err != nil || len(srcItems) == 0 {
		return false, false, err
	}
	dstItems, err := reader.LRange(ctx, dst, 0, -1)
	if err != nil {
		return false, false, err
	}
	if len(dstItems) == 0 {
		if writer == nil {
			return true, true, nil
		}
		err = writer.AppendCappedList(ctx, dst, capLen, 0, srcItems...)
		return err == nil, err == nil, err
	}

	seen := make(map[string]struct{}, len(dstItems)+len(srcItems))
	merged := make([]string, 0, len(dstItems)+len(srcItems))
	for _, item := range dstItems {
		if _, ok := seen[item]; ok {
			continue
		}
		seen[item] = struct{}{}
		merged = append(merged, item)
	}
	added := false
	for _, item := range srcItems {
		if _, ok := seen[item]; ok {
			continue
		}
		seen[item] = struct{}{}
		merged = append(merged, item)
		added = true
	}
	if !added {
		return false, true, nil
	}
	if writer == nil {
		return true, true, nil
	}

	type parsedHistoryTime struct {
		has bool
		ts  time.Time
	}
	parseTime := func(raw string) parsedHistoryTime {
		var obj struct {
			UpdatedAt string `json:"updatedAt"`
		}
		if json.Unmarshal([]byte(raw), &obj) == nil && obj.UpdatedAt != "" {
			if ts, parseErr := time.Parse(time.RFC3339Nano, obj.UpdatedAt); parseErr == nil {
				return parsedHistoryTime{has: true, ts: ts}
			}
		}
		return parsedHistoryTime{}
	}
	hasOrder := func(has bool) int {
		if has {
			return 1
		}
		return 0
	}
	slices.SortStableFunc(merged, func(a, b string) int {
		ta, tb := parseTime(a), parseTime(b)
		if c := cmp.Compare(hasOrder(ta.has), hasOrder(tb.has)); c != 0 {
			return c
		}
		if ta.has {
			return ta.ts.Compare(tb.ts)
		}
		return 0
	})
	if int64(len(merged)) > capLen {
		merged = merged[int64(len(merged))-capLen:]
	}
	err = writer.ReplaceCappedList(ctx, dst, capLen, 0, merged...)
	return err == nil, err == nil, err
}
