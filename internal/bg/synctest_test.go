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

func TestOneShotConcurrentMultiPartySynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		var zeroRx OneShotReceiver[int]
		<-zeroRx.Done()
		if v, ok := zeroRx.Value(); ok || v != 0 {
			t.Fatalf("zero OneShotReceiver.Value() = (%d, %v), want (0, false)", v, ok)
		}
		var zeroTx OneShotSender[int]
		if !zeroTx.IsDetached() {
			t.Fatal("zero OneShotSender.IsDetached() must be true")
		}

		for iter := range 30 {
			tx, rx := NewOneShot[int]()
			var deliverWins atomic.Int32
			var detachWins atomic.Int32
			var wg sync.WaitGroup

			for i := range 4 {
				wg.Add(1)
				go func(val int) {
					defer wg.Done()
					time.Sleep(time.Duration(val%2) * time.Millisecond)
					if tx.Deliver(val + 100) {
						deliverWins.Add(1)
					}
				}(i)
			}
			for i := range 4 {
				wg.Add(1)
				go func(idx int) {
					defer wg.Done()
					time.Sleep(time.Duration(idx%2) * time.Millisecond)
					if v, ok := rx.Detach(); ok {
						detachWins.Add(1)
						if v < 100 || v > 103 {
							t.Errorf("iter %d: unexpected detached value %d", iter, v)
						}
					}
				}(i)
			}
			wg.Wait()

			if wins := deliverWins.Load(); wins > 1 {
				t.Fatalf("iter %d: multiple Deliver winners (%d)", iter, wins)
			} else if wins == 1 {
				if detachWins.Load() != 4 {
					t.Fatalf("iter %d: all Detach calls should see delivered value when Deliver won, got %d", iter, detachWins.Load())
				}
				if tx.IsDetached() {
					t.Fatalf("iter %d: IsDetached() must be false after Deliver won", iter)
				}
			} else {
				if detachWins.Load() != 0 {
					t.Fatalf("iter %d: Detach saw value without Deliver winner", iter)
				}
				if !tx.IsDetached() {
					t.Fatalf("iter %d: IsDetached() must be true after Detach won", iter)
				}
			}
		}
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

func TestAdaptiveLimiterCoDelLIFOAndBoundedQueueSynctest(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		// 1. Bounded MaxQueueLen rejects excess arrivals immediately in O(1) without blocking.
		lBound := NewAdaptiveLimiter(AdaptiveConfig{
			MinLimit:     1,
			MaxLimit:     2,
			InitialLimit: 1,
			MaxQueueWait: time.Second,
			MaxQueueLen:  2,
			CoDelTarget:  100 * time.Millisecond,
		})
		holder, err := lBound.Acquire(t.Context())
		if err != nil {
			t.Fatal(err)
		}

		// Enqueue 2 waiters (at MaxQueueLen=2).
		wDone := make(chan error, 2)
		for range 2 {
			go func() {
				lease, qErr := lBound.Acquire(t.Context())
				if qErr == nil {
					lease.Ignore()
				}
				wDone <- qErr
			}()
		}
		synctest.Wait()

		// 3rd waiter must shed immediately without waiting MaxQueueWait.
		t0 := time.Now()
		if _, shedErr := lBound.Acquire(t.Context()); !errors.Is(shedErr, ErrAdaptiveShed) {
			t.Fatalf("expected immediate ErrAdaptiveShed at MaxQueueLen, got %v", shedErr)
		}
		if time.Since(t0) != 0 {
			t.Fatalf("tail-drop waited %v, want 0s", time.Since(t0))
		}
		holder.Ignore()
		for range 2 {
			if qErr := <-wDone; qErr != nil {
				t.Fatalf("queued waiter failed: %v", qErr)
			}
		}

		// 2. Normal load (< CoDelTarget) dispatches FIFO; sustained overload (>= CoDelTarget) dispatches LIFO.
		lMode := NewAdaptiveLimiter(AdaptiveConfig{
			MinLimit:     1,
			MaxLimit:     1,
			InitialLimit: 1,
			MaxQueueWait: 500 * time.Millisecond,
			MaxQueueLen:  8,
			CoDelTarget:  50 * time.Millisecond,
		})
		checkOrder := func(sleepBeforeEnqueue time.Duration, sleepBeforeRelease time.Duration) []int {
			h, hErr := lMode.Acquire(t.Context())
			if hErr != nil {
				t.Fatal(hErr)
			}
			var orderMu sync.Mutex
			var order []int
			var wg sync.WaitGroup
			for id := 1; id <= 3; id++ {
				wg.Add(1)
				go func(wid int) {
					defer wg.Done()
					lease, aErr := lMode.Acquire(t.Context())
					if aErr != nil {
						t.Errorf("waiter %d err: %v", wid, aErr)
						return
					}
					orderMu.Lock()
					order = append(order, wid)
					orderMu.Unlock()
					lease.Ignore()
				}(id)
				synctest.Wait()
				if sleepBeforeEnqueue > 0 {
					time.Sleep(sleepBeforeEnqueue)
				}
			}
			if sleepBeforeRelease > 0 {
				time.Sleep(sleepBeforeRelease)
			}
			h.Ignore()
			wg.Wait()
			return order
		}

		if gotFIFO := checkOrder(time.Millisecond, 10*time.Millisecond); len(gotFIFO) != 3 || gotFIFO[0] != 1 || gotFIFO[1] != 2 || gotFIFO[2] != 3 {
			t.Fatalf("normal-load order = %v, want FIFO [1 2 3]", gotFIFO)
		}
		if gotLIFO := checkOrder(time.Millisecond, 100*time.Millisecond); len(gotLIFO) != 3 || gotLIFO[0] != 3 {
			t.Fatalf("overload CoDel order = %v, want LIFO head=3 first", gotLIFO)
		}

		// 3. Seeded PRNG concurrent simulation verifying lease conservation and limit bounds.
		lSim := NewAdaptiveLimiter(AdaptiveConfig{
			MinLimit:     2,
			MaxLimit:     8,
			InitialLimit: 4,
			MaxQueueWait: 200 * time.Millisecond,
			MaxQueueLen:  12,
			CoDelTarget:  50 * time.Millisecond,
		})
		var wg sync.WaitGroup
		for worker := range 24 {
			wg.Add(1)
			go func(id int) {
				defer wg.Done()
				rng := rand.New(rand.NewPCG(uint64(id+100), 999))
				for range 20 {
					reqCtx := t.Context()
					var cancel context.CancelFunc
					if rng.IntN(4) == 0 {
						reqCtx, cancel = context.WithTimeout(reqCtx, time.Duration(rng.IntN(120)+10)*time.Millisecond)
					}
					lease, aErr := lSim.Acquire(reqCtx)
					if cancel != nil {
						cancel()
					}
					if aErr == nil {
						time.Sleep(time.Duration(rng.IntN(60)+5) * time.Millisecond)
						switch rng.IntN(5) {
						case 0:
							lease.Drop()
						case 1:
							lease.Ignore()
						default:
							lease.Success()
						}
					} else {
						time.Sleep(15 * time.Millisecond)
					}
				}
			}(worker)
		}
		wg.Wait()

		inFlight, lim := lSim.Stats()
		lSim.mu.Lock()
		waiters := lSim.waiterLen
		lSim.mu.Unlock()
		if inFlight != 0 || waiters != 0 {
			t.Fatalf("lease leak after quiescence: inFlight=%d waiters=%d", inFlight, waiters)
		}
		if lim < 2 || lim > 8 {
			t.Fatalf("limit %d out of bounds [2, 8]", lim)
		}
	})
}
