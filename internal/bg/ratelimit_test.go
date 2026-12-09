package bg

import (
	"testing"
	"time"
)

func TestRateLimiterDisabled(t *testing.T) {
	l := NewRateLimiter(0)
	for range 100 {
		if !l.Allow("u1") {
			t.Fatal("disabled limiter must always allow")
		}
	}
}

func TestRateLimiterBurstRefillAndEviction(t *testing.T) {
	now := time.Date(2026, time.March, 15, 12, 0, 0, 0, time.UTC)
	l := NewRateLimiter(60) // 1 req/sec, burst = 15
	l.nowFn = func() time.Time { return now }

	for i := range 15 {
		if !l.Allow("u1") {
			t.Fatalf("burst request %d should be allowed", i)
		}
	}
	if l.Allow("u1") {
		t.Fatal("16th immediate request should be rejected")
	}

	// Refill 2 tokens after 2 seconds.
	now = now.Add(2 * time.Second)
	for i := range 2 {
		if !l.Allow("u1") {
			t.Fatalf("expected refilled token %d", i+1)
		}
	}
	if l.Allow("u1") {
		t.Fatal("3rd request after 2s should be rejected")
	}

	// Verify stale eviction keeps map bounded.
	l.maxEntries = 1
	l.staleAfter = 5 * time.Minute
	now = now.Add(6 * time.Minute)
	if !l.Allow("u2") {
		t.Fatal("u2 should be allowed after stale eviction of u1")
	}
	if _, exists := l.buckets["u1"]; exists {
		t.Fatal("expected stale u1 bucket to be evicted")
	}

	// Clock regression must not regress lastSeen or grant phantom tokens.
	now = now.Add(10 * time.Minute)
	for range 15 {
		if !l.Allow("u3") {
			t.Fatal("expected u3 burst allow")
		}
	}
	if l.Allow("u3") {
		t.Fatal("expected u3 to be rate limited when burst exhausted")
	}
	savedLastSeen := l.buckets["u3"].lastSeen
	now = now.Add(-5 * time.Minute)
	if l.Allow("u3") {
		t.Fatal("backward clock jump must not grant phantom tokens")
	}
	if l.buckets["u3"].lastSeen.Before(savedLastSeen) {
		t.Fatal("lastSeen regressed on backward clock jump")
	}
}
