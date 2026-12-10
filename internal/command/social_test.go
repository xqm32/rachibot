package command

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

func TestWatchlistCommands(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"chart":{"result":[{"meta":{"symbol":"NVDA","currency":"USD","shortName":"NVIDIA Corp","regularMarketPrice":145.5,"previousClose":140.0,"regularMarketDayHigh":146.0,"regularMarketDayLow":141.0}}]}}`))
	}))
	defer srv.Close()

	origYahoo := yahooChartBaseURL
	yahooChartBaseURL = srv.URL
	defer func() { yahooChartBaseURL = origYahoo }()

	d := &Deps{KV: newMemKV(), HTTPClient: srv.Client()}

	// Add
	res, err := handleWatch(t.Context(), d, dsl.Invocation{QQ: "u1"}, "add NVDA $NVDA")
	if err != nil || !strings.Contains(model.ResponseText(res), "$NVDA") {
		t.Fatalf("watch add = (%q, %v)", model.ResponseText(res), err)
	}

	// List
	res, err = handleWatch(t.Context(), d, dsl.Invocation{QQ: "u1"}, "list")
	if err != nil || !strings.Contains(model.ResponseText(res), "当前自选 (1)：$NVDA") {
		t.Fatalf("watch list = (%q, %v)", model.ResponseText(res), err)
	}

	// Query quotes directly with empty arg
	res, err = handleWatch(t.Context(), d, dsl.Invocation{QQ: "u1"}, "")
	if err != nil || !strings.Contains(model.ResponseText(res), "145.50 USD") {
		t.Fatalf("watch quotes = (%q, %v)", model.ResponseText(res), err)
	}

	// Remove
	res, err = handleWatch(t.Context(), d, dsl.Invocation{QQ: "u1"}, "rm nvda")
	if err != nil || !strings.Contains(model.ResponseText(res), "已清空自选列表") {
		t.Fatalf("watch rm = (%q, %v)", model.ResponseText(res), err)
	}
}

func TestVoteLifecycle(t *testing.T) {
	fixed := time.Date(2026, 6, 1, 20, 0, 0, 0, shanghaiLoc)
	d := &Deps{
		KV:    newMemKV(),
		Clock: func() time.Time { return fixed },
	}

	// Create
	res, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "今晚吃啥 | 火锅 | 烧烤")
	if err != nil || !strings.Contains(model.ResponseText(res), "今晚吃啥") {
		t.Fatalf("vote create = (%q, %v)", model.ResponseText(res), err)
	}
	if tr, ok := res.(model.TextResponse); !ok || len(tr.Buttons) != 2 {
		t.Fatalf("expected 2 button rows (options + close) on open poll, got %#v", res)
	}

	// Cast + overwrite vote from u1, second vote from u2
	if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "1"); err != nil {
		t.Fatal(err)
	}
	if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "2"); err != nil {
		t.Fatal(err)
	}
	res, err = handleVote(t.Context(), d, dsl.Invocation{QQ: "u2", Group: "g1"}, "2")
	if err != nil {
		t.Fatal(err)
	}
	txt := model.ResponseText(res)
	if !strings.Contains(txt, "共 2 票") || !strings.Contains(txt, "2. 烧烤\n   [▰▰▰▰▰▰▰▰] 2票 (100%)") {
		t.Fatalf("unexpected vote tally:\n%s", txt)
	}

	// Close
	closed, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "close")
	if err != nil || !strings.Contains(model.ResponseText(closed), "投票已结束") {
		t.Fatalf("vote close = (%q, %v)", model.ResponseText(closed), err)
	}
	if tr, ok := closed.(model.TextResponse); !ok || len(tr.Buttons) != 0 {
		t.Fatalf("expected no buttons on closed poll, got %#v", closed)
	}
}

func TestQuoteBoard(t *testing.T) {
	fixed := time.Date(2026, 6, 1, 20, 0, 0, 0, shanghaiLoc)
	d := &Deps{
		KV:    newMemKV(),
		Clock: func() time.Time { return fixed },
	}

	if _, err := handleQuote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1", Ref: "代码能跑就行", RefAuthor: "Alice"}, "add"); err != nil {
		t.Fatal(err)
	}
	if _, err := handleQuote(t.Context(), d, dsl.Invocation{QQ: "u2", Group: "g1"}, "add 需求又改了"); err != nil {
		t.Fatal(err)
	}

	searchRes, err := handleQuote(t.Context(), d, dsl.Invocation{Group: "g1"}, "代码")
	if err != nil || !strings.Contains(model.ResponseText(searchRes), "代码能跑就行") || !strings.Contains(model.ResponseText(searchRes), "Alice") {
		t.Fatalf("quote search = (%q, %v)", model.ResponseText(searchRes), err)
	}

	listRes, err := handleQuote(t.Context(), d, dsl.Invocation{Group: "g1"}, "list")
	if err != nil || !strings.Contains(model.ResponseText(listRes), "需求又改了") {
		t.Fatalf("quote list = (%q, %v)", model.ResponseText(listRes), err)
	}

	randRes, err := handleQuote(t.Context(), d, dsl.Invocation{Group: "g1"}, "")
	if err != nil || !strings.Contains(model.ResponseText(randRes), "💬") {
		t.Fatalf("quote random = (%q, %v)", model.ResponseText(randRes), err)
	}

	rmRes, err := handleQuote(t.Context(), d, dsl.Invocation{Group: "g1"}, "rm 2")
	if err != nil || !strings.Contains(model.ResponseText(rmRes), "已删除语录 #2") {
		t.Fatalf("quote rm 2 = (%q, %v)", model.ResponseText(rmRes), err)
	}
	listAfter, err := handleQuote(t.Context(), d, dsl.Invocation{Group: "g1"}, "list")
	if err != nil || strings.Contains(model.ResponseText(listAfter), "需求又改了") {
		t.Fatalf("expected quote #2 deleted, got:\n%s", model.ResponseText(listAfter))
	}
}

func TestVoteConcurrentNoLostUpdates(t *testing.T) {
	fixed := time.Date(2026, 6, 1, 20, 0, 0, 0, shanghaiLoc)
	d := &Deps{
		KV:    newMemKV(),
		Clock: func() time.Time { return fixed },
	}
	if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u0", Group: "g1"}, "聚餐 | 火锅 | 烤肉"); err != nil {
		t.Fatal(err)
	}

	const voters = 20
	var wg sync.WaitGroup
	wg.Add(voters)
	for i := range voters {
		go func(idx int) {
			defer wg.Done()
			choice := "1"
			if idx%2 == 1 {
				choice = "2"
			}
			if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: fmt.Sprintf("user-%d", idx), Group: "g1"}, choice); err != nil {
				t.Errorf("concurrent vote %d failed: %v", idx, err)
			}
		}(i)
	}
	wg.Wait()

	statusRes, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u0", Group: "g1"}, "status")
	if err != nil {
		t.Fatal(err)
	}
	txt := model.ResponseText(statusRes)
	if !strings.Contains(txt, "共 20 票") || !strings.Contains(txt, "10票 (50%)") {
		t.Fatalf("expected 20 votes with 10/10 split, got:\n%s", txt)
	}
}

func TestVoteEpochIsolationPreventsGhostVotes(t *testing.T) {
	kv := newMemKV()
	d := &Deps{
		KV:    kv,
		Clock: func() time.Time { return time.Date(2026, 6, 1, 20, 0, 0, 0, shanghaiLoc) },
	}
	if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "A | X | Y"); err != nil {
		t.Fatal(err)
	}
	if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u2", Group: "g1"}, "1"); err != nil {
		t.Fatal(err)
	}

	// Simulate an out-of-order delayed HSet from an older poll epoch surviving into a new poll.
	if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "B | P | Q"); err != nil {
		t.Fatal(err)
	}
	if _, err := kv.HSet(t.Context(), store.VoteKey("g1"), "v:ghost-voter", "stale-epoch:0"); err != nil {
		t.Fatal(err)
	}
	if _, err := kv.HSet(t.Context(), store.VoteKey("g1"), "v:legacy-ghost", "0"); err != nil {
		t.Fatal(err)
	}

	statusRes, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "status")
	if err != nil {
		t.Fatal(err)
	}
	if txt := model.ResponseText(statusRes); !strings.Contains(txt, "共 0 票") {
		t.Fatalf("expected stale-epoch ghost votes to be ignored, got:\n%s", txt)
	}
}

type noMissingPollKV struct {
	store.KVStore
	t        *testing.T
	watchKey store.HashKey
	delCount int
}

func (k *noMissingPollKV) Del(ctx context.Context, key store.RedisKey) (int64, error) {
	if key.String() == k.watchKey.String() {
		k.delCount++
	}
	return k.KVStore.Del(ctx, key)
}

func (k *noMissingPollKV) HDel(ctx context.Context, key store.HashKey, fields ...string) (int64, error) {
	if key.String() == k.watchKey.String() {
		if _, ok, err := k.HGet(ctx, key, "_meta"); err != nil || !ok {
			k.t.Fatalf("_meta missing when HDel(%v) ran", fields)
		}
	}
	return k.KVStore.HDel(ctx, key, fields...)
}

func TestVoteEpochReplacementKeepsMetaPresentAndPrunesOnlyStaleVotes(t *testing.T) {
	baseKV := newMemKV()
	voteKey := store.VoteKey("g1")
	kv := &noMissingPollKV{KVStore: baseKV, t: t, watchKey: voteKey}
	d := &Deps{
		KV:    kv,
		Clock: func() time.Time { return time.Date(2026, 6, 1, 20, 0, 0, 0, shanghaiLoc) },
	}

	if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "Old | A | B"); err != nil {
		t.Fatal(err)
	}
	if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u2", Group: "g1"}, "1"); err != nil {
		t.Fatal(err)
	}
	if _, err := baseKV.HSet(t.Context(), voteKey, "v:legacy", "0"); err != nil {
		t.Fatal(err)
	}

	// Replace poll: must NEVER Del the hash key, must write _meta before pruning stale votes.
	if _, err := handleVote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, "New | P | Q"); err != nil {
		t.Fatal(err)
	}
	if kv.delCount != 0 {
		t.Fatalf("poll replacement called Del %d times, want 0 (no missing-_meta window)", kv.delCount)
	}
	fields, err := baseKV.HGetAll(t.Context(), voteKey)
	if err != nil {
		t.Fatal(err)
	}
	if _, hasOld := fields["v:u2"]; hasOld {
		t.Fatalf("expected stale v:u2 to be pruned, fields=%v", fields)
	}
	if _, hasLegacy := fields["v:legacy"]; hasLegacy {
		t.Fatalf("expected legacy v:legacy to be pruned, fields=%v", fields)
	}
	if _, hasMeta := fields["_meta"]; !hasMeta {
		t.Fatal("expected _meta to remain present")
	}
}

func TestHandleQuoteRandomKeywords(t *testing.T) {
	kv := newMemKV()
	d := &Deps{KV: kv, Clock: func() time.Time { return time.Date(2026, 5, 1, 0, 0, 0, 0, time.UTC) }}
	inv := dsl.Invocation{QQ: "u1", Group: "g1", Ref: "first saved quote", RefAuthor: "Alice"}
	if _, err := handleQuote(t.Context(), d, inv, "add"); err != nil {
		t.Fatalf("add quote failed: %v", err)
	}

	for _, arg := range []string{"random", "rand", "随机", "RANDOM"} {
		resp, err := handleQuote(t.Context(), d, dsl.Invocation{QQ: "u1", Group: "g1"}, arg)
		if err != nil {
			t.Fatalf("handleQuote(%q) failed: %v", arg, err)
		}
		if !strings.Contains(model.ResponseText(resp), "first saved quote") {
			t.Fatalf("handleQuote(%q) = %q, want saved quote", arg, model.ResponseText(resp))
		}
	}
}
