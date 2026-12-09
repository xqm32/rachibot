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
	nowFn      func() time.Time
	lastNow    time.Time
	nextGen    uint64
	entries    map[string]dedupSlot
	queue      []dedupNode
	head       int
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
		entries:    make(map[string]dedupSlot),
	}
}

// Claim atomically records key if it has not been claimed within the active TTL window.
// Empty keys and nil Deduper instances always return true (pass-through).
func (d *Deduper) Claim(key string) bool {
	if d == nil || key == "" {
		return true
	}

	d.mu.Lock()
	defer d.mu.Unlock()

	now := d.nowLocked()
	d.purgeExpiredLocked(now)

	if slot, exists := d.entries[key]; exists && now.Before(slot.expires) {
		return false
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
	exp := now.Add(d.ttl)
	d.entries[key] = dedupSlot{expires: exp, gen: d.nextGen}
	d.queue = append(d.queue, dedupNode{key: key, expires: exp, gen: d.nextGen})

	if len(d.queue) >= 2*d.maxEntries {
		d.compactQueueLocked()
	}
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

func (d *Deduper) nowLocked() time.Time {
	now := d.nowFn()
	if !d.lastNow.IsZero() && now.Before(d.lastNow) {
		return d.lastNow
	}
	d.lastNow = now
	return now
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
