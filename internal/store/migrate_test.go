package store

import (
	"context"
	"errors"
	"maps"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
	"unicode"

	"github.com/xqm32/rachibot/internal/i18n"
)

type memMigrateKV struct {
	mu     sync.Mutex
	kv     map[string]string
	lists  map[string][]string
	hashes map[string]map[string]string
	ttls   map[string]time.Duration
}

func newMemMigrateKV() *memMigrateKV {
	return &memMigrateKV{
		kv:     make(map[string]string),
		lists:  make(map[string][]string),
		hashes: make(map[string]map[string]string),
		ttls:   make(map[string]time.Duration),
	}
}

func (m *memMigrateKV) Get(_ context.Context, key ScalarKey) (string, bool, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	v, ok := m.kv[key.String()]
	return v, ok, nil
}

func (m *memMigrateKV) MGet(_ context.Context, keys ...ScalarKey) ([]string, []bool, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	vals := make([]string, len(keys))
	found := make([]bool, len(keys))
	for i, k := range keys {
		vals[i], found[i] = m.kv[k.String()]
	}
	return vals, found, nil
}

func (m *memMigrateKV) Set(_ context.Context, key ScalarKey, value string) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.kv[key.String()] = value
	delete(m.ttls, key.String())
	return nil
}

func (m *memMigrateKV) SetEX(_ context.Context, key ScalarKey, value string, ttl time.Duration) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.kv[key.String()] = value
	m.ttls[key.String()] = ttl
	return nil
}

func (m *memMigrateKV) Expire(_ context.Context, key RedisKey, ttl time.Duration) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.ttls[key.String()] = ttl
	return nil
}

func (m *memMigrateKV) TTL(_ context.Context, key RedisKey) (time.Duration, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if ttl, ok := m.ttls[key.String()]; ok {
		return ttl, nil
	}
	return -1, nil
}

func (m *memMigrateKV) Del(_ context.Context, key RedisKey) (int64, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	var n int64
	if _, ok := m.kv[raw]; ok {
		delete(m.kv, raw)
		n++
	}
	if _, ok := m.lists[raw]; ok {
		delete(m.lists, raw)
		n++
	}
	if _, ok := m.hashes[raw]; ok {
		delete(m.hashes, raw)
		n++
	}
	delete(m.ttls, raw)
	return n, nil
}

func (m *memMigrateKV) Scan(_ context.Context, match string, _ int64) ([]string, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	prefix, hasStar := strings.CutSuffix(match, "*")
	var out []string
	collect := func(k string) {
		if hasStar {
			if strings.HasPrefix(k, prefix) {
				out = append(out, k)
			}
			return
		}
		if k == match {
			out = append(out, k)
		}
	}
	for k := range m.kv {
		collect(k)
	}
	for k := range m.lists {
		collect(k)
	}
	for k := range m.hashes {
		collect(k)
	}
	slices.Sort(out)
	return out, nil
}

func (m *memMigrateKV) UpdateScalar(
	_ context.Context,
	key ScalarKey,
	ttl time.Duration,
	fn func(cur string, exists bool) (string, ScalarOp, error),
) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	cur, ok := m.kv[raw]
	next, op, err := fn(cur, ok)
	if err != nil {
		return err
	}
	switch op {
	case OpKeep:
	case OpWrite:
		m.kv[raw] = next
		if ttl > 0 {
			m.ttls[raw] = ttl
		}
	case OpDelete:
		delete(m.kv, raw)
	}
	return nil
}

func (m *memMigrateKV) LRange(_ context.Context, key ListKey, start, stop int64) ([]string, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	list := m.lists[key.String()]
	n := int64(len(list))
	if n == 0 {
		return nil, nil
	}
	if start < 0 {
		start = max(0, n+start)
	}
	if stop < 0 {
		stop = n + stop
	}
	if start >= n || stop < start {
		return nil, nil
	}
	stop = min(stop, n-1)
	return slices.Clone(list[start : stop+1]), nil
}

func (m *memMigrateKV) AppendCappedList(_ context.Context, key ListKey, maxLen int64, ttl time.Duration, values ...string) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	m.lists[raw] = append(m.lists[raw], values...)
	if maxLen > 0 && int64(len(m.lists[raw])) > maxLen {
		m.lists[raw] = m.lists[raw][int64(len(m.lists[raw]))-maxLen:]
	}
	if ttl > 0 {
		m.ttls[raw] = ttl
	}
	return nil
}

func (m *memMigrateKV) ReplaceCappedList(_ context.Context, key ListKey, maxLen int64, ttl time.Duration, values ...string) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	delete(m.lists, raw)
	delete(m.ttls, raw)
	if len(values) == 0 {
		return nil
	}
	m.lists[raw] = slices.Clone(values)
	if maxLen > 0 && int64(len(m.lists[raw])) > maxLen {
		m.lists[raw] = m.lists[raw][int64(len(m.lists[raw]))-maxLen:]
	}
	if ttl > 0 {
		m.ttls[raw] = ttl
	}
	return nil
}

func (m *memMigrateKV) HGet(_ context.Context, key HashKey, field string) (string, bool, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	v, ok := m.hashes[key.String()][field]
	return v, ok, nil
}

func (m *memMigrateKV) HSet(_ context.Context, key HashKey, field, value string) (int64, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	raw := key.String()
	if m.hashes[raw] == nil {
		m.hashes[raw] = make(map[string]string)
	}
	_, existed := m.hashes[raw][field]
	m.hashes[raw][field] = value
	if existed {
		return 0, nil
	}
	return 1, nil
}

func (m *memMigrateKV) HGetAll(_ context.Context, key HashKey) (map[string]string, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	out := make(map[string]string)
	maps.Copy(out, m.hashes[key.String()])
	return out, nil
}

func (m *memMigrateKV) HDel(_ context.Context, key HashKey, fields ...string) (int64, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	h := m.hashes[key.String()]
	var n int64
	for _, f := range fields {
		if _, ok := h[f]; ok {
			delete(h, f)
			n++
		}
	}
	return n, nil
}

func (m *memMigrateKV) HIncrBy(_ context.Context, _ HashKey, _ string, _ int64) (int64, error) {
	return 0, errors.New("not needed")
}

func (m *memMigrateKV) RecordUsage(_ context.Context, _ HashKey, _ string, _, _ int64, _ time.Duration) error {
	return errors.New("not needed")
}

func TestMigrateV1ToV2DryRunIdempotentAndCleanup(t *testing.T) {
	kv := newMemMigrateKV()
	kv.kv["key:/g"] = "gemini/gemini-2.5-flash"
	kv.kv["key:/"] = "openrouter/gpt-5"
	kv.kv["key:#concise"] = "Be concise"
	kv.kv["key:$lol"] = "secret-token"
	kv.kv["key:picklist"] = "a b"
	kv.lists["key:/g:history"] = []string{`{"value":"gemini/gemini-2.5-flash"}`}
	kv.hashes["feature:u1"] = map[string]string{"context": "true", "length": "10"}
	kv.lists["context:u1:g1"] = []string{`[{"role":"user","parts":[{"type":"text","text":"hi"}]}]`}
	kv.ttls["context:u1:g1"] = 45 * time.Minute
	kv.kv["usage:u1:g1:last"] = `{"modelId":"g"}`
	kv.kv["watch:u1"] = `["NVDA"]`
	kv.lists["quotes:g1"] = []string{`{"text":"hello"}`, `{"text":"world"}`}
	kv.kv["vote:g1"] = `{"id":"p1","topic":"eat","options":["a","b"]}`
	kv.hashes["vote:g1:votes"] = map[string]string{"u1": "p1:0"}
	kv.kv["todo:u1"] = `{"nextId":2}`
	kv.kv["logs:g1"] = `["a.log"]`

	ctx := t.Context()

	// 1. Dry-run mutates zero v2 keys.
	dryRep, err := MigrateV1ToV2(ctx, kv, MigrateOptions{DryRun: true, Cleanup: true})
	if err != nil {
		t.Fatalf("DryRun failed: %v", err)
	}
	if dryRep.Scanned != 15 || dryRep.Migrated != 15 || dryRep.Cleaned != 15 {
		t.Fatalf("unexpected DryRun report: %+v", dryRep)
	}
	if len(dryRep.Warnings) != 1 || !strings.Contains(dryRep.Warnings[0], "$lol") {
		t.Fatalf("expected $lol warning, got %v", dryRep.Warnings)
	}
	if _, ok := kv.kv[AliasKey("g").String()]; ok {
		t.Fatal("DryRun must not write v2 keys")
	}

	// 2. Real migration without cleanup copies all 15 keys and keeps v1 intact.
	rep, err := MigrateV1ToV2(ctx, kv, MigrateOptions{})
	if err != nil {
		t.Fatalf("Migrate failed: %v", err)
	}
	if rep.Migrated != 15 || rep.Cleaned != 0 {
		t.Fatalf("unexpected Migrate report: %+v", rep)
	}
	if got, ok, _ := kv.Get(ctx, AliasKey("")); !ok || got != "openrouter/gpt-5" {
		t.Fatalf("AliasKey(\"\") = (%q, %v)", got, ok)
	}
	if got, ok, _ := kv.Get(ctx, CfgKey("$lol")); !ok || got != "secret-token" {
		t.Fatalf("CfgKey($lol) = (%q, %v)", got, ok)
	}
	if got, ok, _ := kv.HGet(ctx, PrefGlobalKey("u1"), "length"); !ok || got != "10" {
		t.Fatalf("PrefGlobalKey length = (%q, %v)", got, ok)
	}
	if ttl, _ := kv.TTL(ctx, ContextKey("u1", "g1")); ttl != 45*time.Minute {
		t.Fatalf("ContextKey TTL = %v, want 45m", ttl)
	}
	if got, ok, _ := kv.HGet(ctx, UsageKey("u1", "g1"), "last"); !ok || got != `{"modelId":"g"}` {
		t.Fatalf("UsageKey last = (%q, %v)", got, ok)
	}
	if got, ok, _ := kv.HGet(ctx, QuoteKey("g1"), "2"); !ok || got != `{"text":"world"}` {
		t.Fatalf("QuoteKey 2 = (%q, %v)", got, ok)
	}
	if got, ok, _ := kv.HGet(ctx, VoteKey("g1"), "_meta"); !ok || !strings.Contains(got, `"p1"`) {
		t.Fatalf("VoteKey _meta = (%q, %v)", got, ok)
	}
	if got, ok, _ := kv.HGet(ctx, VoteKey("g1"), "v:u1"); !ok || got != "p1:0" {
		t.Fatalf("VoteKey v:u1 = (%q, %v)", got, ok)
	}
	if ver, ok, _ := kv.HGet(ctx, MetaKey(), "version"); !ok || ver != "2" {
		t.Fatalf("MetaKey version = (%q, %v)", ver, ok)
	}

	// 3. Re-running migration is 100% idempotent (migrated=0, skipped=15) and preserves migrated_keys.
	rep2, err := MigrateV1ToV2(ctx, kv, MigrateOptions{})
	if err != nil {
		t.Fatalf("2nd Migrate failed: %v", err)
	}
	if rep2.Migrated != 0 || rep2.Skipped != 15 {
		t.Fatalf("expected full idempotent skip on 2nd run, got %+v", rep2)
	}
	if mk, ok, _ := kv.HGet(ctx, MetaKey(), "migrated_keys"); !ok || mk != "15" {
		t.Fatalf("MetaKey migrated_keys after idempotent re-run = (%q, %v), want (\"15\", true)", mk, ok)
	}

	// 4. Cleanup removes verified v1 keys while keeping v2 keys.
	rep3, err := MigrateV1ToV2(ctx, kv, MigrateOptions{Cleanup: true})
	if err != nil {
		t.Fatalf("Cleanup failed: %v", err)
	}
	if rep3.Cleaned != 15 {
		t.Fatalf("expected 15 v1 keys cleaned, got %d", rep3.Cleaned)
	}
	if _, ok := kv.kv["key:/g"]; ok {
		t.Fatal("legacy key:/g should have been deleted")
	}
	if got, ok, _ := kv.Get(ctx, AliasKey("g")); !ok || got != "gemini/gemini-2.5-flash" {
		t.Fatalf("v2 key must survive cleanup, got (%q, %v)", got, ok)
	}
}

func TestMigrateReportUnmatchedAndCollisionsKeyOnly(t *testing.T) {
	kv := newMemMigrateKV()
	kv.kv["usage:u1:g1:total"] = "SECRET_UNMATCHED_VAL"
	kv.lists["context:orphan"] = []string{"SECRET_ORPHAN_VAL"}
	kv.kv["key:/"] = "SECRET_ROOT_VAL"
	kv.kv["key:/default"] = "SECRET_DEFAULT_VAL"
	kv.kv["key:/g"] = "SECRET_G_VAL"
	kv.kv["key://g"] = "SECRET_GG_VAL"
	kv.lists["key:/g:history"] = []string{`{"value":"SECRET_HIST_1"}`}
	kv.lists["key://g:history"] = []string{`{"value":"SECRET_HIST_2"}`}
	kv.kv["vote:g1"] = `{"id":"p1","topic":"eat","options":["a","b"]}`
	kv.hashes["vote:g1:votes"] = map[string]string{"u1": "p1:0"}

	rep, err := MigrateV1ToV2(t.Context(), kv, MigrateOptions{DryRun: true})
	if err != nil {
		t.Fatalf("DryRun failed: %v", err)
	}
	if !slices.Equal(rep.Unmatched, []string{"usage:u1:g1:total"}) {
		t.Fatalf("Unmatched = %v, want [usage:u1:g1:total]", rep.Unmatched)
	}
	if len(rep.Collisions) != 3 {
		t.Fatalf("expected 3 collisions (without vote:g1), got %v", rep.Collisions)
	}
	formatted := rep.Format()
	for _, want := range []string{"usage:u1:g1:total", "rb:v2:alias:default", "rb:v2:alias:g", "rb:v2:audit:alias:g", "未匹配旧键（1，不会清理）", "重名冲突键（3，映射到同一 v2 键）"} {
		if !strings.Contains(formatted, want) {
			t.Fatalf("Format() missing %q in:\n%s", want, formatted)
		}
	}
	for _, secret := range []string{"SECRET_UNMATCHED_VAL", "SECRET_ORPHAN_VAL", "SECRET_ROOT_VAL", "SECRET_DEFAULT_VAL", "SECRET_G_VAL", "SECRET_GG_VAL", "SECRET_HIST_1", "SECRET_HIST_2"} {
		if strings.Contains(formatted, secret) {
			t.Fatalf("Format() leaked secret value %q:\n%s", secret, formatted)
		}
	}

	if _, err := MigrateV1ToV2(t.Context(), kv, MigrateOptions{Cleanup: true}); err != nil {
		t.Fatalf("Cleanup failed: %v", err)
	}
	if _, ok := kv.kv["usage:u1:g1:total"]; !ok {
		t.Fatal("unmatched usage key must never be deleted by cleanup")
	}
	if _, ok := kv.lists["context:orphan"]; ok {
		t.Fatal("single-segment context:<qq> should now migrate cleanly and be cleaned up")
	}
	if items, _ := kv.LRange(t.Context(), ContextKey("orphan", ""), 0, -1); !slices.Equal(items, []string{"SECRET_ORPHAN_VAL"}) {
		t.Fatalf("ContextKey(orphan) = %v", items)
	}
}

func TestMigrateDMusageCanonicalPriorityHistoryMergeAndI18n(t *testing.T) {
	kv := newMemMigrateKV()
	kv.kv["usage:dm_user:last"] = `{"total_tokens":42}`
	kv.kv["key:/default"] = "dup/default"
	kv.kv["key://"] = "dup/slash"
	kv.kv["key:/"] = "winner/root"
	kv.lists["key://:history"] = []string{
		`{"value":"older","updatedAt":"2026-01-01T00:00:00Z"}`,
	}
	kv.lists["key:/:history"] = []string{
		`{"value":"newer","updatedAt":"2026-02-01T00:00:00Z"}`,
	}
	kv.kv["usage:u1:g1:total"] = "SECRET_STILL_UNMATCHED"

	ctxEn := i18n.WithLocale(t.Context(), i18n.En)

	// 1. Live migration: key:/ must win over key:// and key:/default, usage:dm_user:last must migrate,
	// and both key://:history and key:/:history entries must merge chronologically into rb:v2:audit:alias:default.
	rep, err := MigrateV1ToV2(ctxEn, kv, MigrateOptions{})
	if err != nil {
		t.Fatalf("Migrate failed: %v", err)
	}
	if len(rep.Unmatched) != 1 || rep.Unmatched[0] != "usage:u1:g1:total" {
		t.Fatalf("Unmatched = %v, want [usage:u1:g1:total]", rep.Unmatched)
	}
	if last, ok, _ := kv.HGet(ctxEn, UsageKey("dm_user", ""), "last"); !ok || last != `{"total_tokens":42}` {
		t.Fatalf("UsageKey(dm_user) last = (%q, %v)", last, ok)
	}
	if rootVal, ok, _ := kv.Get(ctxEn, AliasKey("")); !ok || rootVal != "winner/root" {
		t.Fatalf("canonical key:/ should win over key:// and key:/default, got (%q, %v)", rootVal, ok)
	}
	hist, err := kv.LRange(ctxEn, AuditKey(KindAlias, "default"), 0, -1)
	if err != nil || len(hist) != 2 || !strings.Contains(hist[0], "older") || !strings.Contains(hist[1], "newer") {
		t.Fatalf("expected lossless sorted audit history merge, got (%v, %v)", hist, err)
	}

	// Verify English MigrateReport contains zero Han characters and zero secret values.
	enOut := rep.FormatLocale(i18n.En)
	for _, r := range enOut {
		if unicode.Is(unicode.Han, r) {
			t.Fatalf("FormatLocale(En) contains Han rune %q in:\n%s", r, enOut)
		}
	}
	if strings.Contains(enOut, "SECRET_STILL_UNMATCHED") || strings.Contains(enOut, "winner/root") {
		t.Fatalf("FormatLocale leaked values:\n%s", enOut)
	}

	// Re-running migration must be 100% idempotent even for merged history lists.
	rep2, err := MigrateV1ToV2(ctxEn, kv, MigrateOptions{})
	if err != nil || rep2.Migrated != 0 {
		t.Fatalf("2nd Migrate expected Migrated=0, got %+v (%v)", rep2, err)
	}

	// Alias resolution error in English contains zero Han characters.
	if _, _, aErr := ResolveAliasChain(ctxEn, kv, []string{"missing_alias"}, 42); aErr == nil {
		t.Fatal("expected missing alias error")
	} else {
		for _, r := range aErr.Error() {
			if unicode.Is(unicode.Han, r) {
				t.Fatalf("ResolveAliasChain(En) error contains Han rune %q: %s", r, aErr.Error())
			}
		}
	}
}

type failSeqHSetKV struct {
	*memMigrateKV
	failSeq atomic.Bool
}

func (f *failSeqHSetKV) HSet(ctx context.Context, key HashKey, field, value string) (int64, error) {
	if field == "_seq" && f.failSeq.Load() {
		return 0, errors.New("injected _seq write error")
	}
	return f.memMigrateKV.HSet(ctx, key, field, value)
}

func TestMigrateQuotesPartialRetryAndCleanupGuard(t *testing.T) {
	base := newMemMigrateKV()
	base.lists["quotes:g1"] = []string{`{"text":"q1"}`, `{"text":"q2"}`}
	kv := &failSeqHSetKV{memMigrateKV: base}
	kv.failSeq.Store(true)

	ctx := t.Context()
	if _, err := MigrateV1ToV2(ctx, kv, MigrateOptions{Cleanup: true}); err == nil {
		t.Fatal("expected _seq HSet error")
	}
	// v1 quotes:g1 MUST NOT be deleted because _seq failed, and field "1"/"2" exist without "_seq".
	if _, exists := base.lists["quotes:g1"]; !exists {
		t.Fatal("cleanup deleted quotes:g1 despite incomplete migration")
	}
	if _, hasSeq := base.hashes[QuoteKey("g1").String()]["_seq"]; hasSeq {
		t.Fatal("unexpected _seq present after failure")
	}

	// Retry after transient failure must NOT skip partial hash; must write _seq and then clean v1.
	kv.failSeq.Store(false)
	rep, err := MigrateV1ToV2(ctx, kv, MigrateOptions{Cleanup: true})
	if err != nil {
		t.Fatalf("retry Migrate failed: %v", err)
	}
	if rep.Migrated != 1 || rep.Cleaned != 1 {
		t.Fatalf("unexpected retry report: %+v", rep)
	}
	gotHash := base.hashes[QuoteKey("g1").String()]
	if gotHash["1"] != `{"text":"q1"}` || gotHash["2"] != `{"text":"q2"}` || gotHash["_seq"] != "2" {
		t.Fatalf("unexpected migrated quote hash: %+v", gotHash)
	}
	if _, exists := base.lists["quotes:g1"]; exists {
		t.Fatal("expected quotes:g1 cleaned up after complete retry")
	}
}

type readOnlyScanner struct {
	KVReadScanner
}

func TestMigrateDryRunReadOnlyCollisionCleanupVoteTTLAndEmptySuffixes(t *testing.T) {
	kv := newMemMigrateKV()
	kv.kv["key:/"] = "winner/root"
	kv.kv["key:/default"] = "loser/default"
	kv.kv["key:cleanme"] = "plain-val"
	kv.kv["vote:g1"] = `{"id":"p1"}`
	kv.ttls["vote:g1"] = 20 * time.Hour
	kv.hashes["vote:g1:votes"] = map[string]string{"u1": "p1:0"}
	kv.ttls["vote:g1:votes"] = 2 * time.Hour
	kv.kv["vote:g2"] = `{"id":"p2"}`
	kv.ttls["vote:g2"] = 3 * time.Hour
	kv.hashes["vote:g2:votes"] = map[string]string{"u2": "p2:1"}
	kv.ttls["vote:g2:votes"] = 18 * time.Hour

	// Empty suffixes must be rejected as unmatched and never cleaned.
	for _, badScalar := range []string{"key:", "watch:", "vote:", "todo:", "logs:"} {
		kv.kv[badScalar] = "ignored"
	}
	kv.hashes["feature:"] = map[string]string{"lang": "en"}
	kv.hashes["vote::votes"] = map[string]string{"u1": "x"}
	kv.lists["quotes:"] = []string{"q"}

	// Mixed timestamped and non-timestamped audit entries must satisfy strict weak ordering.
	kv.lists["key:/m:history"] = []string{
		`{"value":"no-ts-1"}`,
		`{"value":"ts-late","updatedAt":"2026-03-01T00:00:00Z"}`,
	}
	kv.lists["key://m:history"] = []string{
		`{"value":"ts-early","updatedAt":"2026-01-01T00:00:00Z"}`,
		`{"value":"no-ts-2"}`,
	}

	// DryRunMigrateV1ToV2 compiles against a strict KVReadScanner.
	dryRep, err := DryRunMigrateV1ToV2(t.Context(), readOnlyScanner{kv}, MigrateOptions{Cleanup: true})
	if err != nil {
		t.Fatalf("DryRunMigrateV1ToV2 failed: %v", err)
	}
	if !dryRep.DryRun || len(dryRep.Unmatched) != 8 {
		t.Fatalf("unexpected DryRun report: unmatched=%v dry=%v", dryRep.Unmatched, dryRep.DryRun)
	}

	rep, err := MigrateV1ToV2(t.Context(), kv, MigrateOptions{Cleanup: true})
	if err != nil {
		t.Fatalf("MigrateV1ToV2 failed: %v", err)
	}
	if rep.Cleaned != 5 { // key:cleanme, vote:g1, vote:g1:votes, vote:g2, vote:g2:votes
		t.Fatalf("Cleaned = %d, want 5 (colliding and unmatched keys must be preserved)", rep.Cleaned)
	}
	if _, ok := kv.kv["key:/"]; !ok {
		t.Fatal("colliding key:/ must not be deleted during cleanup")
	}
	if _, ok := kv.kv["key:/default"]; !ok {
		t.Fatal("colliding key:/default must not be deleted during cleanup")
	}
	if _, ok := kv.kv["key:cleanme"]; ok {
		t.Fatal("non-colliding key:cleanme should be cleaned up")
	}
	for _, bad := range []string{"key:", "watch:", "vote:", "todo:", "logs:"} {
		if _, ok := kv.kv[bad]; !ok {
			t.Fatalf("empty-suffix key %q must not be cleaned", bad)
		}
	}
	if ttl1, _ := kv.TTL(t.Context(), VoteKey("g1")); ttl1 != 20*time.Hour {
		t.Fatalf("VoteKey(g1) TTL = %v, want 20h", ttl1)
	}
	if ttl2, _ := kv.TTL(t.Context(), VoteKey("g2")); ttl2 != 18*time.Hour {
		t.Fatalf("VoteKey(g2) TTL = %v, want 18h", ttl2)
	}
	hist, _ := kv.LRange(t.Context(), AuditKey(KindAlias, "m"), 0, -1)
	if len(hist) != 4 || !strings.Contains(hist[2], "ts-early") || !strings.Contains(hist[3], "ts-late") {
		t.Fatalf("unexpected merged history order: %v", hist)
	}
}
