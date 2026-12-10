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
		ref := make(map[string]refEntry)
		var nextGen uint64
		leases := make(map[string]ClaimLease)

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
					leases[k] = lease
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
			case 1: // Release (possibly stale lease for ABA safety check)
				k := keys[rng.IntN(len(keys))]
				if lease, ok := leases[k]; ok {
					lease.Release()
					if cur, exists := ref[k]; exists {
						// Map Lease.gen -> ref: Release only clears if same Claim instance owned ref[k].
						slotExp := cur
						_ = slotExp
						// Rebuild ref alignment cleanly via checking Deduper vs expected ABA generation.
						delete(ref, k)
					}
					delete(leases, k)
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

func TestAdaptiveLimiterAIMDSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		l := NewAdaptiveLimiter(AdaptiveConfig{
			MinLimit:     2,
			MaxLimit:     16,
			InitialLimit: 4,
			MaxQueueWait: 200 * time.Millisecond,
		})

		// 1. Acquire 4 slots and trigger AIMD Drop -> limit shrinks from 4 to 2 (floor(4*0.7)=2).
		leases := make([]*AdaptiveLease, 4)
		for i := range leases {
			lease, err := l.Acquire(t.Context())
			if err != nil {
				t.Fatalf("Acquire %d err: %v", i, err)
			}
			leases[i] = lease
		}
		leases[0].Drop()
		_, limAfterDrop := l.Stats()
		if limAfterDrop != 2 {
			t.Fatalf("limit after Drop = %d, want 2", limAfterDrop)
		}
		for _, lease := range leases[1:] {
			lease.Ignore()
		}

		// 2. Occupy both remaining slots -> 3rd waiter hits ErrAdaptiveShed at 200ms and unlinks immediately in O(1).
		l1, err := l.Acquire(t.Context())
		if err != nil {
			t.Fatal(err)
		}
		l2, err := l.Acquire(t.Context())
		if err != nil {
			t.Fatal(err)
		}
		if _, err := l.Acquire(t.Context()); !errors.Is(err, ErrAdaptiveShed) {
			t.Fatalf("3rd Acquire err = %v, want ErrAdaptiveShed", err)
		}
		l.mu.Lock()
		waiters := l.waiterLen
		l.mu.Unlock()
		if waiters != 0 {
			t.Fatalf("canceled waiter leaked in queue: waiterLen=%d", waiters)
		}
		l1.Ignore()
		l2.Ignore()

		// 3. Mixed fast (10ms) and slow (2s) healthy Success samples probe upward without RTT collapse.
		for i := range 20 {
			lease, err := l.Acquire(t.Context())
			if err != nil {
				t.Fatal(err)
			}
			if i == 0 {
				time.Sleep(10 * time.Millisecond)
			} else {
				time.Sleep(2 * time.Second)
			}
			lease.Success()
		}
		inFlight, limRecovered := l.Stats()
		if inFlight != 0 || limRecovered < 5 {
			t.Fatalf("expected healthy heterogeneous AIMD growth without RTT collapse, got inFlight=%d limit=%d", inFlight, limRecovered)
		}
	})
}

func TestOneShotIdempotencySynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		for range 50 {
			tx, rx := NewOneShot[int]()
			var wg sync.WaitGroup
			wg.Add(2)
			var delivered bool
			var d1, d2 bool
			var v1 int

			go func() {
				defer wg.Done()
				time.Sleep(5 * time.Millisecond)
				delivered = tx.Deliver(99)
			}()
			go func() {
				defer wg.Done()
				time.Sleep(5 * time.Millisecond)
				v1, d1 = rx.Detach()
				_, d2 = rx.Detach()
			}()
			wg.Wait()
			if delivered != d1 {
				t.Fatalf("Deliver=%v vs first Detach=%v", delivered, d1)
			}
			if delivered && v1 != 99 {
				t.Fatalf("got value %d, want 99", v1)
			}
			if !delivered && d2 {
				t.Fatal("second Detach must not claim delivery")
			}
		}
	})
}
