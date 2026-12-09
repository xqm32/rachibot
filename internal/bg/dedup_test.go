package bg

import (
	"testing"
	"time"
)

func TestDeduperClaimReleaseExpiryAndBoundedMemory(t *testing.T) {
	var nilDeduper *Deduper
	if !nilDeduper.Claim("k1") {
		t.Fatal("nil Deduper should pass through")
	}
	nilDeduper.Release("k1")

	now := time.Unix(1_700_000_000, 0)
	d := NewDeduper(5*time.Minute, 2)
	d.nowFn = func() time.Time { return now }

	if !d.Claim("") {
		t.Fatal("empty key should always be allowed")
	}
	if !d.Claim("a") {
		t.Fatal("first Claim(a) should succeed")
	}
	if d.Claim("a") {
		t.Fatal("duplicate Claim(a) within TTL should return false")
	}

	// Releasing allows immediate retry.
	d.Release("a")
	if !d.Claim("a") {
		t.Fatal("Claim(a) after Release should succeed")
	}

	// Advancing past TTL allows re-claiming.
	now = now.Add(6 * time.Minute)
	if !d.Claim("a") {
		t.Fatal("Claim(a) after TTL expiry should succeed")
	}

	// Inserting beyond maxEntries=2 preserves bounded-memory invariant.
	now = now.Add(1 * time.Second)
	if !d.Claim("b") {
		t.Fatal("Claim(b) should succeed")
	}
	now = now.Add(1 * time.Second)
	if !d.Claim("c") {
		t.Fatal("Claim(c) should evict oldest entry and succeed")
	}
	if len(d.entries) > 2 {
		t.Fatalf("entries len = %d, exceeded maxEntries=2", len(d.entries))
	}
	// Oldest ("a") was evicted, newest ("b", "c") retained.
	if d.Claim("b") || d.Claim("c") {
		t.Fatal("recent keys b and c should still be deduplicated")
	}
}
