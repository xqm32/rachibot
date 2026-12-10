package bg

import (
	"sync"
	"time"
)

const (
	defaultDedupTTL        = 10 * time.Minute
	defaultDedupMaxEntries = 4096
)

type dedupSlot struct {
	expires time.Time
	gen     uint64
}

type dedupNode struct {
	key     string
	expires time.Time
	gen     uint64
}

type monotonicClock struct {
	nowFn   func() time.Time
	lastNow time.Time
}

func (c *monotonicClock) now() time.Time {
	fn := c.nowFn
	if fn == nil {
		fn = time.Now
	}
	now := fn()
	if !c.lastNow.IsZero() && now.Before(c.lastNow) {
		return c.lastNow
	}
	c.lastNow = now
	return now
}

// Deduper is an O(1)-amortized, bounded-memory, ABA-safe TTL idempotency set
// implementing CALM-safe monotonic duplicate suppression for webhooks and polling.
//
// Invariants maintained under mu:
//   - len(entries) <= maxEntries
//   - len(queue) < 2*maxEntries (via live-filtering compaction)
//   - Monotonic clock timestamps ensure queue[head:] stays ordered by expires
type Deduper struct {
	mu         sync.Mutex
	ttl        time.Duration
	maxEntries int
	monotonicClock
	nextGen uint64
	entries map[string]dedupSlot
	queue   []dedupNode
	head    int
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
		entries:    make(map[string]dedupSlot),
	}
}

// ClaimLease is a generational capability token returned by Deduper.Claim.
// Calling Release removes the key only if the entry still carries the same generation,
// eliminating ABA accidental deletion by delayed error paths.
type ClaimLease struct {
	d   *Deduper
	key string
	gen uint64
}

// Release revokes this lease if it still owns the active slot in the Deduper.
func (l ClaimLease) Release() {
	if l.d == nil || l.key == "" || l.gen == 0 {
		return
	}
	l.d.mu.Lock()
	if slot, ok := l.d.entries[l.key]; ok && slot.gen == l.gen {
		delete(l.d.entries, l.key)
	}
	l.d.mu.Unlock()
}

// Claim atomically records key if it has not been claimed within the active TTL window.
// Empty keys and nil Deduper instances always return (ClaimLease{}, true) (pass-through).
func (d *Deduper) Claim(key string) (ClaimLease, bool) {
	if d == nil || key == "" {
		return ClaimLease{}, true
	}

	d.mu.Lock()
	defer d.mu.Unlock()

	now := d.now()
	d.purgeExpiredLocked(now)

	if slot, exists := d.entries[key]; exists && now.Before(slot.expires) {
		return ClaimLease{}, false
	}

	for len(d.entries) >= d.maxEntries && d.head < len(d.queue) {
		node := d.queue[d.head]
		d.queue[d.head] = dedupNode{}
		d.head++
		if slot, ok := d.entries[node.key]; ok && slot.gen == node.gen {
			delete(d.entries, node.key)
		}
	}

	d.nextGen++
	gen := d.nextGen
	exp := now.Add(d.ttl)
	d.entries[key] = dedupSlot{expires: exp, gen: gen}
	d.queue = append(d.queue, dedupNode{key: key, expires: exp, gen: gen})

	if len(d.queue) >= 2*d.maxEntries {
		d.compactQueueLocked()
	}
	return ClaimLease{d: d, key: key, gen: gen}, true
}

func (d *Deduper) purgeExpiredLocked(now time.Time) {
	for d.head < len(d.queue) {
		node := d.queue[d.head]
		slot, ok := d.entries[node.key]
		if !ok || slot.gen != node.gen {
			d.queue[d.head] = dedupNode{}
			d.head++
			continue
		}
		if now.Before(slot.expires) {
			break
		}
		delete(d.entries, node.key)
		d.queue[d.head] = dedupNode{}
		d.head++
	}
}

func (d *Deduper) compactQueueLocked() {
	live := d.queue[:0]
	for _, n := range d.queue[d.head:] {
		if slot, ok := d.entries[n.key]; ok && slot.gen == n.gen {
			live = append(live, n)
		}
	}
	clear(d.queue[len(live):])
	d.queue = live
	d.head = 0
}
