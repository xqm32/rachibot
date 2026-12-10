package store

import (
	"context"
	"fmt"
	"maps"
	"slices"
	"strconv"
	"strings"
	"time"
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
	Warnings   []string
}

// Format renders r as a human-readable Chinese report.
func (r MigrateReport) Format() string {
	mode := "正式迁移"
	if r.DryRun {
		mode = "预演（Dry-Run，未写入）"
	}
	var b strings.Builder
	fmt.Fprintf(&b, "📦 Redis Schema v2 %s\n", mode)
	fmt.Fprintf(&b, "• 扫描旧键：%d\n• 迁移成功：%d\n• 幂等跳过：%d\n", r.Scanned, r.Migrated, r.Skipped)
	if r.Cleanup {
		fmt.Fprintf(&b, "• 清理旧键：%d\n", r.Cleaned)
	}
	if len(r.ByCategory) > 0 {
		b.WriteString("• 分类明细：")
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

// MigrateV1ToV2 idempotently copies legacy V1 Redis keys into the rb:v2: schema.
// Unless Cleanup is true (and DryRun is false), legacy V1 keys are left intact for instant rollback.
func MigrateV1ToV2(ctx context.Context, kv KVStore, opts MigrateOptions) (MigrateReport, error) {
	report := MigrateReport{
		DryRun:     opts.DryRun,
		Cleanup:    opts.Cleanup,
		ByCategory: make(map[string]int),
	}

	seen := make(map[string]struct{})
	var legacyKeys []string
	for _, pat := range legacyScanPatterns {
		batch, err := kv.Scan(ctx, pat, 256)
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
	slices.Sort(legacyKeys)
	report.Scanned = len(legacyKeys)

	var cleanupKeys []RedisKey
	for _, rawKey := range legacyKeys {
		cat, migrated, v2Exists, v1TypedKey, warn, err := migrateSingleV1Key(ctx, kv, rawKey, opts.DryRun)
		if err != nil {
			return report, fmt.Errorf("migrate key %q: %w", rawKey, err)
		}
		if warn != "" {
			report.Warnings = append(report.Warnings, warn)
		}
		if cat != "" {
			if migrated {
				report.Migrated++
				report.ByCategory[cat]++
			} else {
				report.Skipped++
			}
		}
		if v1TypedKey != nil && v2Exists {
			cleanupKeys = append(cleanupKeys, v1TypedKey)
		}
	}

	if !opts.DryRun {
		if _, err := kv.HSet(ctx, MetaKey(), "version", "2"); err != nil {
			return report, err
		}
		if _, err := kv.HSet(ctx, MetaKey(), "migrated_at", time.Now().UTC().Format(time.RFC3339)); err != nil {
			return report, err
		}
		if _, err := kv.HSet(ctx, MetaKey(), "migrated_keys", strconv.Itoa(report.Migrated)); err != nil {
			return report, err
		}
	}

	if opts.Cleanup {
		if opts.DryRun {
			report.Cleaned = len(cleanupKeys)
		} else {
			for _, k := range cleanupKeys {
				n, err := kv.Del(ctx, k)
				if err != nil {
					return report, err
				}
				report.Cleaned += int(n)
			}
		}
	}

	return report, nil
}

func migrateSingleV1Key(
	ctx context.Context,
	kv KVStore,
	rawKey string,
	dryRun bool,
) (cat string, migrated bool, v2Exists bool, v1Key RedisKey, warning string, err error) {
	switch {
	case strings.HasPrefix(rawKey, "key:") && strings.HasSuffix(rawKey, ":history") && len(rawKey) > len("key::history"):
		name := strings.TrimSuffix(strings.TrimPrefix(rawKey, "key:"), ":history")
		_, _, dst := ParseConfigKey(name)
		v1 := rawListKey(rawKey)
		mig, exists, mErr := migrateListKey(ctx, kv, v1, dst, 42, 0, dryRun)
		return "audit", mig, exists, v1, "", mErr

	case strings.HasPrefix(rawKey, "key:"):
		name := strings.TrimPrefix(rawKey, "key:")
		kind, dst, _ := ParseConfigKey(name)
		var warn string
		if name == "$lol" {
			warn = "检测到旧配置 key:$lol，已迁移至 rb:v2:cfg:lol，建议长期改用环境变量配置秘钥"
		}
		v1 := rawScalarKey(rawKey)
		mig, exists, mErr := migrateScalarKey(ctx, kv, v1, dst, 0, dryRun)
		return kind, mig, exists, v1, warn, mErr

	case strings.HasPrefix(rawKey, "feature:"):
		qq := strings.TrimPrefix(rawKey, "feature:")
		v1 := rawHashKey(rawKey)
		mig, exists, mErr := migrateHashFields(ctx, kv, v1, PrefGlobalKey(qq), "", 0, dryRun)
		return "pref", mig, exists, v1, "", mErr

	case strings.HasPrefix(rawKey, "context:"):
		rest := strings.TrimPrefix(rawKey, "context:")
		qq, group, ok := strings.Cut(rest, ":")
		if !ok {
			return "", false, false, nil, "", nil
		}
		v1 := rawListKey(rawKey)
		mig, exists, mErr := migrateListKey(ctx, kv, v1, ContextKey(qq, group), 42, contextDefaultTTL, dryRun)
		return "context", mig, exists, v1, "", mErr

	case strings.HasPrefix(rawKey, "usage:") && strings.HasSuffix(rawKey, ":last"):
		rest := strings.TrimSuffix(strings.TrimPrefix(rawKey, "usage:"), ":last")
		qq, group, ok := strings.Cut(rest, ":")
		if !ok {
			return "", false, false, nil, "", nil
		}
		v1 := rawScalarKey(rawKey)
		val, found, getErr := kv.Get(ctx, v1)
		if getErr != nil || !found {
			return "usage", false, false, v1, "", getErr
		}
		dst := UsageKey(qq, group)
		_, hasLast, hErr := kv.HGet(ctx, dst, "last")
		if hErr != nil {
			return "usage", false, false, v1, "", hErr
		}
		if hasLast {
			return "usage", false, true, v1, "", nil
		}
		if dryRun {
			return "usage", true, true, v1, "", nil
		}
		ttl := resolveTTL(ctx, kv, v1, usageDefaultTTL)
		if _, setErr := kv.HSet(ctx, dst, "last", val); setErr != nil {
			return "usage", false, false, v1, "", setErr
		}
		_ = kv.Expire(ctx, dst, ttl)
		return "usage", true, true, v1, "", nil

	case strings.HasPrefix(rawKey, "watch:"):
		qq := strings.TrimPrefix(rawKey, "watch:")
		v1 := rawScalarKey(rawKey)
		mig, exists, mErr := migrateScalarKey(ctx, kv, v1, WatchKey(qq), 0, dryRun)
		return "watch", mig, exists, v1, "", mErr

	case strings.HasPrefix(rawKey, "quotes:"):
		group := strings.TrimPrefix(rawKey, "quotes:")
		v1 := rawListKey(rawKey)
		items, lErr := kv.LRange(ctx, v1, 0, -1)
		if lErr != nil || len(items) == 0 {
			return "quote", false, false, v1, "", lErr
		}
		dst := QuoteKey(group)
		existing, hErr := kv.HGetAll(ctx, dst)
		if hErr != nil {
			return "quote", false, false, v1, "", hErr
		}
		if len(existing) > 0 {
			return "quote", false, true, v1, "", nil
		}
		if dryRun {
			return "quote", true, true, v1, "", nil
		}
		for i, raw := range items {
			if _, err := kv.HSet(ctx, dst, strconv.Itoa(i+1), raw); err != nil {
				return "quote", false, false, v1, "", err
			}
		}
		if _, err := kv.HSet(ctx, dst, "_seq", strconv.Itoa(len(items))); err != nil {
			return "quote", false, false, v1, "", err
		}
		return "quote", true, true, v1, "", nil

	case strings.HasPrefix(rawKey, "vote:") && strings.HasSuffix(rawKey, ":votes"):
		group := strings.TrimSuffix(strings.TrimPrefix(rawKey, "vote:"), ":votes")
		v1 := rawHashKey(rawKey)
		mig, exists, mErr := migrateHashFields(ctx, kv, v1, VoteKey(group), "v:", voteDefaultTTL, dryRun)
		return "vote_choices", mig, exists, v1, "", mErr

	case strings.HasPrefix(rawKey, "vote:"):
		group := strings.TrimPrefix(rawKey, "vote:")
		v1 := rawScalarKey(rawKey)
		metaJSON, found, getErr := kv.Get(ctx, v1)
		if getErr != nil || !found {
			return "vote", false, false, v1, "", getErr
		}
		dst := VoteKey(group)
		_, hasMeta, hErr := kv.HGet(ctx, dst, "_meta")
		if hErr != nil {
			return "vote", false, false, v1, "", hErr
		}
		if hasMeta {
			return "vote", false, true, v1, "", nil
		}
		if dryRun {
			return "vote", true, true, v1, "", nil
		}
		ttl := resolveTTL(ctx, kv, v1, voteDefaultTTL)
		if _, err := kv.HSet(ctx, dst, "_meta", metaJSON); err != nil {
			return "vote", false, false, v1, "", err
		}
		_ = kv.Expire(ctx, dst, ttl)
		return "vote", true, true, v1, "", nil

	case strings.HasPrefix(rawKey, "todo:model:"):
		scope := strings.TrimPrefix(rawKey, "todo:model:")
		v1 := rawScalarKey(rawKey)
		mig, exists, mErr := migrateScalarKey(ctx, kv, v1, TodoModelKey(scope), 0, dryRun)
		return "todo_model", mig, exists, v1, "", mErr

	case strings.HasPrefix(rawKey, "todo:"):
		scope := strings.TrimPrefix(rawKey, "todo:")
		v1 := rawScalarKey(rawKey)
		mig, exists, mErr := migrateScalarKey(ctx, kv, v1, TodoKey(scope), 0, dryRun)
		return "todo", mig, exists, v1, "", mErr

	case strings.HasPrefix(rawKey, "logs:"):
		group := strings.TrimPrefix(rawKey, "logs:")
		v1 := rawScalarKey(rawKey)
		mig, exists, mErr := migrateScalarKey(ctx, kv, v1, LogsKey(group), logsDefaultTTL, dryRun)
		return "logs", mig, exists, v1, "", mErr

	default:
		return "", false, false, nil, "", nil
	}
}

func resolveTTL(ctx context.Context, kv KVStore, key RedisKey, fallback time.Duration) time.Duration {
	if kv == nil || fallback <= 0 {
		return fallback
	}
	ttl, err := kv.TTL(ctx, key)
	if err == nil && ttl > 0 {
		return ttl
	}
	return fallback
}

func migrateScalarKey(ctx context.Context, kv KVStore, src, dst ScalarKey, defaultTTL time.Duration, dryRun bool) (migrated, exists bool, err error) {
	val, srcFound, err := kv.Get(ctx, src)
	if err != nil || !srcFound {
		return false, false, err
	}
	_, dstFound, err := kv.Get(ctx, dst)
	if err != nil {
		return false, false, err
	}
	if dstFound {
		return false, true, nil
	}
	if dryRun {
		return true, true, nil
	}
	ttl := resolveTTL(ctx, kv, src, defaultTTL)
	if ttl > 0 {
		err = kv.SetEX(ctx, dst, val, ttl)
	} else {
		err = kv.Set(ctx, dst, val)
	}
	return err == nil, err == nil, err
}

func migrateListKey(ctx context.Context, kv KVStore, src, dst ListKey, capLen int64, defaultTTL time.Duration, dryRun bool) (migrated, exists bool, err error) {
	items, err := kv.LRange(ctx, src, 0, -1)
	if err != nil || len(items) == 0 {
		return false, false, err
	}
	dstItems, err := kv.LRange(ctx, dst, 0, 0)
	if err != nil {
		return false, false, err
	}
	if len(dstItems) > 0 {
		return false, true, nil
	}
	if dryRun {
		return true, true, nil
	}
	ttl := resolveTTL(ctx, kv, src, defaultTTL)
	err = kv.AppendCappedList(ctx, dst, capLen, ttl, items...)
	return err == nil, err == nil, err
}

func migrateHashFields(ctx context.Context, kv KVStore, src, dst HashKey, fieldPrefix string, defaultTTL time.Duration, dryRun bool) (migrated, exists bool, err error) {
	srcMap, err := kv.HGetAll(ctx, src)
	if err != nil || len(srcMap) == 0 {
		return false, false, err
	}
	dstMap, err := kv.HGetAll(ctx, dst)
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
	if dryRun {
		return true, true, nil
	}
	slices.Sort(toCopy)
	for _, k := range toCopy {
		if _, err := kv.HSet(ctx, dst, fieldPrefix+k, srcMap[k]); err != nil {
			return false, false, err
		}
	}
	if defaultTTL > 0 {
		_ = kv.Expire(ctx, dst, resolveTTL(ctx, kv, src, defaultTTL))
	}
	return true, true, nil
}
