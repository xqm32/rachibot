package bg

import (
	"sync"
	"time"
)

const defaultLimiterMaxEntries = 4096

type gcraNode struct {
	key  string
	tat  time.Time
	prev *gcraNode
	next *gcraNode
}

// RateLimiter is an O(1), bounded-memory, LRU-evicting per-key GCRA (Generic Cell Rate Algorithm) limiter.
// Unlike fail-open fixed maps, reaching maxEntries evicts the least-recently-seen key in O(1)
// so active abusive keys cannot bypass rate limiting by flooding random key names.
// When ratePerMin <= 0, Allow always returns true.
type RateLimiter struct {
	mu             sync.Mutex
	interval       time.Duration
	delayVariation time.Duration
	maxEntries     int
	nowFn          func() time.Time
	lastNow        time.Time
	entries        map[string]*gcraNode
	head           *gcraNode
	tail           *gcraNode
}

// NewRateLimiter creates a RateLimiter allowing ratePerMin sustained requests per key.
// If ratePerMin <= 0, rate limiting is disabled.
func NewRateLimiter(ratePerMin int) *RateLimiter {
	if ratePerMin <= 0 {
		return &RateLimiter{}
	}
	interval := time.Minute / time.Duration(ratePerMin)
	if interval <= 0 {
		interval = time.Nanosecond
	}
	burst := max(ratePerMin/4, 3)
	delayVariation := time.Duration(burst-1) * interval

	head := &gcraNode{}
	tail := &gcraNode{}
	head.next = tail
	tail.prev = head

	return &RateLimiter{
		interval:       interval,
		delayVariation: delayVariation,
		maxEntries:     defaultLimiterMaxEntries,
		nowFn:          time.Now,
		entries:        make(map[string]*gcraNode),
		head:           head,
		tail:           tail,
	}
}

// Allow reports whether a request for key is permitted right now under GCRA burst/emission bounds.
func (l *RateLimiter) Allow(key string) bool {
	if l == nil || l.interval <= 0 {
		return true
	}
	if key == "" {
		key = "_anonymous"
	}

	l.mu.Lock()
	defer l.mu.Unlock()

	now := l.nowLocked()
	if node, ok := l.entries[key]; ok {
		l.moveToFrontLocked(node)
		allowAt := node.tat.Add(-l.delayVariation)
		if now.Before(allowAt) {
			return false
		}
		if node.tat.After(now) {
			node.tat = node.tat.Add(l.interval)
		} else {
			node.tat = now.Add(l.interval)
		}
		return true
	}

	for len(l.entries) >= l.maxEntries {
		l.evictTailLocked()
	}

	node := &gcraNode{
		key: key,
		tat: now.Add(l.interval),
	}
	l.entries[key] = node
	l.pushFrontLocked(node)
	return true
}

func (l *RateLimiter) nowLocked() time.Time {
	now := l.nowFn()
	if !l.lastNow.IsZero() && now.Before(l.lastNow) {
		return l.lastNow
	}
	l.lastNow = now
	return now
}

func (l *RateLimiter) pushFrontLocked(n *gcraNode) {
	first := l.head.next
	n.prev = l.head
	n.next = first
	l.head.next = n
	first.prev = n
}

func (l *RateLimiter) removeLocked(n *gcraNode) {
	n.prev.next = n.next
	n.next.prev = n.prev
	n.prev = nil
	n.next = nil
}

func (l *RateLimiter) moveToFrontLocked(n *gcraNode) {
	if l.head.next == n {
		return
	}
	l.removeLocked(n)
	l.pushFrontLocked(n)
}

func (l *RateLimiter) evictTailLocked() {
	victim := l.tail.prev
	if victim == nil || victim == l.head {
		return
	}
	l.removeLocked(victim)
	delete(l.entries, victim.key)
}
