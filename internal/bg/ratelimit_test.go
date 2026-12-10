package bg

import (
	"strconv"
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

func TestRateLimiterBurstRefillAndLRUEviction(t *testing.T) {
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

	// Refill 2 arrivals after 2 seconds.
	now = now.Add(2 * time.Second)
	for i := range 2 {
		if !l.Allow("u1") {
			t.Fatalf("expected refilled slot %d", i+1)
		}
	}
	if l.Allow("u1") {
		t.Fatal("3rd request after 2s should be rejected")
	}

	// Verify LRU eviction keeps map strictly bounded.
	l.maxEntries = 1
	now = now.Add(6 * time.Minute)
	if !l.Allow("u2") {
		t.Fatal("u2 should be allowed after LRU eviction of u1")
	}
	if _, exists := l.entries["u1"]; exists {
		t.Fatal("expected LRU u1 entry to be evicted")
	}

	// Adversarial flood across many distinct keys must not fail open for an exhausted active key.
	floodLimiter := NewRateLimiter(60) // burst = 15
	floodLimiter.maxEntries = 8
	floodLimiter.nowFn = func() time.Time { return now }
	for i := range 15 {
		if !floodLimiter.Allow("attacker") {
			t.Fatalf("attacker burst %d should be allowed", i)
		}
	}
	if floodLimiter.Allow("attacker") {
		t.Fatal("attacker 16th request must be rate limited")
	}
	for i := range 64 {
		// Touching a cold key does not evict hot "attacker" as long as attacker keeps probing.
		_ = floodLimiter.Allow("decoy-" + strconv.Itoa(i))
		if floodLimiter.Allow("attacker") {
			t.Fatal("active exhausted key must never fail open during key-flood")
		}
	}

	// Clock regression must not regress TAT or grant phantom tokens.
	now = now.Add(10 * time.Minute)
	for range 15 {
		if !l.Allow("u3") {
			t.Fatal("expected u3 burst allow")
		}
	}
	if l.Allow("u3") {
		t.Fatal("expected u3 to be rate limited when burst exhausted")
	}
	savedTAT := l.entries["u3"].tat
	now = now.Add(-5 * time.Minute)
	if l.Allow("u3") {
		t.Fatal("backward clock jump must not grant phantom slots")
	}
	if l.entries["u3"].tat.Before(savedTAT) {
		t.Fatal("GCRA TAT regressed on backward clock jump")
	}
}
