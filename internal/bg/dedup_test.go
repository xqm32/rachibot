package bg

import (
	"fmt"
	"testing"
	"time"
)

func TestDeduperClaimReleaseExpiryAndBoundedMemory(t *testing.T) {
	var nilDeduper *Deduper
	nilLease, ok := nilDeduper.Claim("k1")
	if !ok {
		t.Fatal("nil Deduper should pass through")
	}
	nilLease.Release()

	now := time.Unix(1_700_000_000, 0)
	d := NewDeduper(5*time.Minute, 2)
	d.nowFn = func() time.Time { return now }

	if _, ok := d.Claim(""); !ok {
		t.Fatal("empty key should always be allowed")
	}
	leaseA, ok := d.Claim("a")
	if !ok {
		t.Fatal("first Claim(a) should succeed")
	}
	if _, ok := d.Claim("a"); ok {
		t.Fatal("duplicate Claim(a) within TTL should return false")
	}

	// Releasing allows immediate retry.
	leaseA.Release()
	leaseA2, ok := d.Claim("a")
	if !ok {
		t.Fatal("Claim(a) after Release should succeed")
	}
	// Stale leaseA from prior generation MUST NOT revoke live leaseA2!
	leaseA.Release()
	if _, ok := d.Claim("a"); ok {
		t.Fatal("stale ClaimLease.Release revoked newer live generation")
	}
	_ = leaseA2

	// Advancing past TTL allows re-claiming.
	now = now.Add(6 * time.Minute)
	if _, ok := d.Claim("a"); !ok {
		t.Fatal("Claim(a) after TTL expiry should succeed")
	}

	// Inserting beyond maxEntries=2 preserves bounded-memory invariant.
	now = now.Add(1 * time.Second)
	if _, ok := d.Claim("b"); !ok {
		t.Fatal("Claim(b) should succeed")
	}
	now = now.Add(1 * time.Second)
	if _, ok := d.Claim("c"); !ok {
		t.Fatal("Claim(c) should evict oldest entry and succeed")
	}
	if len(d.entries) > 2 {
		t.Fatalf("entries len = %d, exceeded maxEntries=2", len(d.entries))
	}
	// Oldest ("a") was evicted, newest ("b", "c") retained.
	if _, ok := d.Claim("b"); ok {
		t.Fatal("recent key b should still be deduplicated")
	}
	if _, ok := d.Claim("c"); ok {
		t.Fatal("recent key c should still be deduplicated")
	}
}

func TestDeduperABASafetyTombstoneStormClockRegressionAndHighThroughput(t *testing.T) {
	t.Run("ABA safety on Claim -> Release -> Claim", func(t *testing.T) {
		now := time.Unix(1_700_000_000, 0)
		d := NewDeduper(10*time.Second, 3)
		d.nowFn = func() time.Time { return now }

		// Claim "k" at t=0 (gen=1), Release it, then re-Claim at t=6s (gen=2, expires at t=16s).
		lease1, ok := d.Claim("k")
		if !ok {
			t.Fatal("initial Claim(k) failed")
		}
		lease1.Release()
		now = now.Add(6 * time.Second)
		lease2, ok := d.Claim("k")
		if !ok {
			t.Fatal("second Claim(k) after Release failed")
		}
		// Late stale Release on lease1 must not disturb gen=2.
		lease1.Release()

		// Fill capacity at t=7s and advance to t=11s (past stale node gen=1 expiry t=10s, before live gen=2 expiry t=16s).
		now = now.Add(1 * time.Second)
		if _, ok := d.Claim("other"); !ok {
			t.Fatal("Claim(other) failed")
		}
		now = now.Add(4 * time.Second) // t = 11s
		if _, ok := d.Claim("third"); !ok {
			t.Fatal("Claim(third) failed")
		}
		// Stale node for "k" (gen=1) expired, but live slot for "k" (gen=2) MUST NOT be evicted or suppressed!
		if _, ok := d.Claim("k"); ok {
			t.Fatal("ABA bug: live Claim(k) at gen=2 was prematurely evicted by stale gen=1 node")
		}
		_ = lease2
	})

	t.Run("tombstone storm bounds queue size even with pinned head", func(t *testing.T) {
		now := time.Unix(1_700_000_000, 0)
		d := NewDeduper(10*time.Minute, 16)
		d.nowFn = func() time.Time { return now }

		// Pin live head at index 0.
		if _, ok := d.Claim("anchor"); !ok {
			t.Fatal("Claim(anchor) failed")
		}
		for i := range 2000 {
			k := fmt.Sprintf("storm-%d", i)
			lease, ok := d.Claim(k)
			if !ok {
				t.Fatalf("Claim(%s) failed", k)
			}
			lease.Release()
			if len(d.queue) >= 2*d.maxEntries {
				t.Fatalf("queue unbounded under tombstone storm: len=%d max=%d", len(d.queue), 2*d.maxEntries)
			}
		}
		if _, ok := d.Claim("anchor"); ok {
			t.Fatal("live pinned anchor should still be deduplicated")
		}
	})

	t.Run("monotonic clock defense against regression", func(t *testing.T) {
		now := time.Unix(1_700_000_100, 0)
		d := NewDeduper(10*time.Second, 8)
		d.nowFn = func() time.Time { return now }

		if _, ok := d.Claim("m1"); !ok {
			t.Fatal("Claim(m1) failed")
		}
		// Wall clock jumps backwards by 60 seconds.
		now = now.Add(-60 * time.Second)
		if _, ok := d.Claim("m1"); ok {
			t.Fatal("clock regression must not revive active key")
		}
		// Advancing real monotonic time past original deadline expires m1 properly.
		now = now.Add(75 * time.Second)
		if _, ok := d.Claim("m1"); !ok {
			t.Fatal("m1 should expire once clock catches up past TTL")
		}
	})

	t.Run("high-throughput O(1) amortized eviction invariant", func(t *testing.T) {
		now := time.Unix(1_700_000_000, 0)
		d := NewDeduper(10*time.Minute, 256)
		d.nowFn = func() time.Time { return now }

		for i := range 5000 {
			k := fmt.Sprintf("k-%d", i)
			if _, ok := d.Claim(k); !ok {
				t.Fatalf("fresh key %s unexpectedly rejected", k)
			}
			if len(d.entries) > d.maxEntries || len(d.queue) >= 2*d.maxEntries {
				t.Fatalf("bounds violated: entries=%d queue=%d max=%d", len(d.entries), len(d.queue), d.maxEntries)
			}
		}
	})
}
