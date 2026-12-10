package bg

import (
	"context"
	"errors"
	"fmt"
	"math/rand/v2"
	"sync"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"
)

func TestPoolDrainConcurrencySynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		pool := New(t.Context(), 4, 30*time.Second)
		var completed atomic.Int32

		for i := range 12 {
			go func(id int) {
				err := pool.Spawn(t.Context(), nil, "", nil, func(ctx context.Context) {
					select {
					case <-time.After(time.Duration(id%3+1) * 50 * time.Millisecond):
						completed.Add(1)
					case <-ctx.Done():
					}
				})
				if err != nil && !errors.Is(err, ErrPoolClosed) {
					t.Errorf("unexpected Spawn error: %v", err)
				}
			}(i)
		}

		// Let several tasks enter and block inside virtual time before draining.
		time.Sleep(60 * time.Millisecond)
		if err := pool.Drain(t.Context()); err != nil {
			t.Fatalf("Drain error: %v", err)
		}
		if err := pool.Spawn(t.Context(), nil, "", nil, func(context.Context) {}); !errors.Is(err, ErrPoolClosed) {
			t.Fatalf("Spawn after Drain = %v, want ErrPoolClosed", err)
		}
		if pool.TrySpawn(t.Context(), nil, "", nil, func(context.Context) {}) {
			t.Fatal("TrySpawn after Drain must return false")
		}
		if completed.Load() == 0 {
			t.Fatal("expected active tasks admitted before Drain to complete")
		}
	})
}

func TestDeduperModelCheckSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		const (
			maxEntries = 16
			ttl        = 10 * time.Second
		)
		d := NewDeduper(ttl, maxEntries)
		rng := rand.New(rand.NewPCG(2026, 99))

		type refEntry struct {
			exp time.Time
			gen uint64
		}
		type trackedLease struct {
			key   string
			gen   uint64
			lease ClaimLease
		}
		ref := make(map[string]refEntry)
		var nextGen uint64
		var leaseHistory []trackedLease

		keys := make([]string, 32)
		for i := range keys {
			keys[i] = fmt.Sprintf("evt-%d", i)
		}

		for step := range 1000 {
			now := time.Now()
			for k, v := range ref {
				if !now.Before(v.exp) {
					delete(ref, k)
				}
			}

			switch rng.IntN(3) {
			case 0: // Claim
				k := keys[rng.IntN(len(keys))]
				_, refActive := ref[k]
				wantClaim := !refActive

				lease, gotClaim := d.Claim(k)
				if gotClaim != wantClaim {
					t.Fatalf("step %d: Claim(%q) = %v, reference want %v (entries=%d)", step, k, gotClaim, wantClaim, len(d.entries))
				}
				if wantClaim {
					nextGen++
					ref[k] = refEntry{exp: now.Add(ttl), gen: nextGen}
					leaseHistory = append(leaseHistory, trackedLease{key: k, gen: nextGen, lease: lease})
					if len(leaseHistory) > 64 {
						leaseHistory = leaseHistory[len(leaseHistory)-64:]
					}
					if len(ref) > maxEntries {
						// Evict earliest-expiring entry matching FIFO TTL queue.
						var oldestK string
						var oldestExp time.Time
						var oldestGen uint64
						for rk, rv := range ref {
							if oldestK == "" || rv.exp.Before(oldestExp) || (rv.exp.Equal(oldestExp) && rv.gen < oldestGen) {
								oldestK, oldestExp, oldestGen = rk, rv.exp, rv.gen
							}
						}
						delete(ref, oldestK)
					}
				}
			case 1: // Release (randomly picking active OR stale ABA lease from history)
				if len(leaseHistory) > 0 {
					tl := leaseHistory[rng.IntN(len(leaseHistory))]
					tl.lease.Release()
					if cur, exists := ref[tl.key]; exists && cur.gen == tl.gen {
						delete(ref, tl.key)
					}
				}
			case 2: // Advance virtual time cleanly
				time.Sleep(time.Duration(rng.IntN(4)+1) * time.Second)
			}

			d.mu.Lock()
			numEntries := len(d.entries)
			numQueue := len(d.queue)
			d.mu.Unlock()
			if numEntries > maxEntries {
				t.Fatalf("step %d: entries=%d > maxEntries=%d", step, numEntries, maxEntries)
			}
			if numQueue >= 2*maxEntries {
				t.Fatalf("step %d: queue=%d >= 2*maxEntries=%d", step, numQueue, 2*maxEntries)
			}
		}
	})
}

func TestDeduperConcurrentLinearizabilitySynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		const maxEntries = 8
		d := NewDeduper(2*time.Second, maxEntries)
		var activeMu sync.Mutex
		type ownerSlot struct {
			id      int
			expires time.Time
		}
		activeOwners := make(map[string]ownerSlot)

		var wg sync.WaitGroup
		for worker := range 8 {
			wg.Add(1)
			go func(id int) {
				defer wg.Done()
				rng := rand.New(rand.NewPCG(uint64(id+1), 77))
				for range 60 {
					k := fmt.Sprintf("k-%d", rng.IntN(6))
					claimAt := time.Now()
					lease, ok := d.Claim(k)
					if ok {
						activeMu.Lock()
						if prev, held := activeOwners[k]; held && claimAt.Before(prev.expires) {
							activeMu.Unlock()
							t.Errorf("key %q held concurrently by %d and %d within TTL (claimAt=%v < exp=%v)", k, prev.id, id, claimAt, prev.expires)
							return
						}
						activeOwners[k] = ownerSlot{id: id, expires: claimAt.Add(2 * time.Second)}
						activeMu.Unlock()

						time.Sleep(time.Duration(rng.IntN(3)+1) * 100 * time.Millisecond)

						if rng.IntN(2) == 0 {
							activeMu.Lock()
							if cur, exists := activeOwners[k]; exists && cur.id == id {
								delete(activeOwners, k)
							}
							activeMu.Unlock()
							lease.Release()
						} else {
							// Let TTL expire, then verify late stale Release() is a no-op (ABA safe)
							// even if another worker reclaimed k after expiry.
							time.Sleep(2100 * time.Millisecond)
							activeMu.Lock()
							if cur, exists := activeOwners[k]; exists && cur.id == id {
								delete(activeOwners, k)
							}
							activeMu.Unlock()
							lease.Release()
						}
					} else {
						time.Sleep(150 * time.Millisecond)
					}
				}
			}(worker)
		}
		wg.Wait()

		d.mu.Lock()
		defer d.mu.Unlock()
		if len(d.entries) > maxEntries || len(d.queue) >= 2*maxEntries {
			t.Fatalf("bounds violated: entries=%d queue=%d", len(d.entries), len(d.queue))
		}
	})
}

func TestRateLimiterGCRAModelSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		l := NewRateLimiter(60) // 1 req/s, burst 15
		l.maxEntries = 16

		for i := range 15 {
			if !l.Allow("hot") {
				t.Fatalf("burst %d denied", i)
			}
		}
		if l.Allow("hot") {
			t.Fatal("16th immediate request must be denied")
		}

		// Flood with 5,000 random decoy keys while hot stays active -> must NEVER fail open.
		for i := range 5000 {
			_ = l.Allow(fmt.Sprintf("decoy-%d", i))
			if l.Allow("hot") {
				t.Fatalf("hot key bypassed rate limit at flood step %d", i)
			}
		}

		// Exact 1s virtual sleep refills 1 slot.
		time.Sleep(time.Second)
		if !l.Allow("hot") {
			t.Fatal("expected GCRA refill after 1s virtual sleep")
		}
		if l.Allow("hot") {
			t.Fatal("second request at 1s must be denied")
		}
	})
}

func TestLimiterBoundedWaitAndReleaseSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		l := NewLimiter(2, 200*time.Millisecond)
		r1, err := l.Acquire(t.Context())
		if err != nil {
			t.Fatal(err)
		}
		r2, err := l.Acquire(t.Context())
		if err != nil {
			t.Fatal(err)
		}
		if l.InFlight() != 2 {
			t.Fatalf("InFlight = %d, want 2", l.InFlight())
		}

		if _, err := l.Acquire(t.Context()); !errors.Is(err, ErrQueueBusy) {
			t.Fatalf("3rd Acquire err = %v, want ErrQueueBusy", err)
		}

		// Canceled context fails fast without waiting maxWait.
		cancelCtx, cancel := context.WithCancel(t.Context())
		cancel()
		if _, err := l.Acquire(cancelCtx); !errors.Is(err, context.Canceled) {
			t.Fatalf("canceled Acquire err = %v, want context.Canceled", err)
		}

		// Idempotent release frees slot only once.
		r1()
		r1()
		if l.InFlight() != 1 {
			t.Fatalf("InFlight after idempotent double release = %d, want 1", l.InFlight())
		}
		r2()
		if l.InFlight() != 0 {
			t.Fatalf("InFlight after releasing all = %d, want 0", l.InFlight())
		}

		// Nil limiter is a safe no-op.
		var nilLimiter *Limiter
		rel, err := nilLimiter.Acquire(t.Context())
		if err != nil {
			t.Fatalf("nil Acquire err = %v", err)
		}
		rel()
	})
}

func TestRateLimiterGCRAConcurrentEnvelopeSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		const ratePerMin = 60 // 1 req/s, burst 15
		l := NewRateLimiter(ratePerMin)
		l.maxEntries = 16

		var hotAllowed atomic.Int64
		start := time.Now()
		var wg sync.WaitGroup
		for g := range 6 {
			wg.Add(1)
			go func(id int) {
				defer wg.Done()
				rng := rand.New(rand.NewPCG(uint64(id+10), 2026))
				for range 40 {
					if id < 3 {
						if l.Allow("hot") {
							hotAllowed.Add(1)
						}
					} else {
						_ = l.Allow(fmt.Sprintf("decoy-%d", rng.IntN(30)))
					}
					time.Sleep(100 * time.Millisecond)
				}
			}(g)
		}
		wg.Wait()

		elapsed := time.Since(start)
		// GCRA upper bound: burst (15) + floor(elapsed / 1s)
		maxAllowed := int64(15) + int64(elapsed/time.Second)
		if got := hotAllowed.Load(); got > maxAllowed {
			t.Fatalf("GCRA envelope violated: allowed=%d > upperBound=%d (elapsed=%v)", got, maxAllowed, elapsed)
		}
		l.mu.Lock()
		entriesLen := len(l.entries)
		l.mu.Unlock()
		if entriesLen > l.maxEntries {
			t.Fatalf("entries=%d exceeded maxEntries=%d", entriesLen, l.maxEntries)
		}
	})
}
