package bg

import (
	"sync"
	"time"
)

const (
	defaultDedupTTL        = 10 * time.Minute
	defaultDedupMaxEntries = 4096
)

// Deduper is a bounded-memory, TTL-scoped idempotency set implementing CALM-safe
// monotonic duplicate suppression for at-least-once webhook and polling deliveries.
type Deduper struct {
	mu         sync.Mutex
	ttl        time.Duration
	maxEntries int
	nowFn      func() time.Time
	entries    map[string]time.Time
}

// NewDeduper constructs a Deduper retaining claimed keys for ttl up to maxEntries.
func NewDeduper(ttl time.Duration, maxEntries int) *Deduper {
	if ttl <= 0 {
		ttl = defaultDedupTTL
	}
	if maxEntries <= 0 {
		maxEntries = defaultDedupMaxEntries
	}
	return &Deduper{
		ttl:        ttl,
		maxEntries: maxEntries,
		nowFn:      time.Now,
		entries:    make(map[string]time.Time),
	}
}

// Claim atomically records key if it has not been claimed within the active TTL window.
// Empty keys and nil Deduper instances always return true (pass-through).
func (d *Deduper) Claim(key string) bool {
	if d == nil || key == "" {
		return true
	}

	now := d.nowFn()
	d.mu.Lock()
	defer d.mu.Unlock()

	if exp, exists := d.entries[key]; exists && now.Before(exp) {
		return false
	}

	if len(d.entries) >= d.maxEntries {
		d.evictLocked(now)
	}
	d.entries[key] = now.Add(d.ttl)
	return true
}

// Release removes key from the active set so a failed transient dispatch can be retried.
func (d *Deduper) Release(key string) {
	if d == nil || key == "" {
		return
	}
	d.mu.Lock()
	delete(d.entries, key)
	d.mu.Unlock()
}

func (d *Deduper) evictLocked(now time.Time) {
	var oldestKey string
	var oldestExp time.Time
	for k, exp := range d.entries {
		if !now.Before(exp) {
			delete(d.entries, k)
			continue
		}
		if oldestKey == "" || exp.Before(oldestExp) {
			oldestKey = k
			oldestExp = exp
		}
	}
	if len(d.entries) >= d.maxEntries && oldestKey != "" {
		delete(d.entries, oldestKey)
	}
}
