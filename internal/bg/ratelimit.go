package bg

import (
	"sync"
	"time"
)

const (
	defaultLimiterMaxEntries = 4096
	defaultLimiterStaleAfter = 15 * time.Minute
)

type bucket struct {
	tokens   float64
	lastSeen time.Time
}

// RateLimiter is a bounded-memory per-key token bucket rate limiter.
// When ratePerMin <= 0, Allow always returns true.
type RateLimiter struct {
	mu         sync.Mutex
	ratePerSec float64
	burst      float64
	maxEntries int
	staleAfter time.Duration
	nowFn      func() time.Time
	lastNow    time.Time
	buckets    map[string]*bucket
}

// NewRateLimiter creates a RateLimiter allowing ratePerMin sustained requests per key.
// If ratePerMin <= 0, rate limiting is disabled.
func NewRateLimiter(ratePerMin int) *RateLimiter {
	if ratePerMin <= 0 {
		return &RateLimiter{}
	}
	burst := max(ratePerMin/4, 3)
	return &RateLimiter{
		ratePerSec: float64(ratePerMin) / 60.0,
		burst:      float64(burst),
		maxEntries: defaultLimiterMaxEntries,
		staleAfter: defaultLimiterStaleAfter,
		nowFn:      time.Now,
		buckets:    make(map[string]*bucket),
	}
}

// Allow reports whether a request for key is permitted right now.
func (l *RateLimiter) Allow(key string) bool {
	if l == nil || l.ratePerSec <= 0 {
		return true
	}
	if key == "" {
		key = "_anonymous"
	}

	l.mu.Lock()
	defer l.mu.Unlock()

	now := l.nowLocked()
	if len(l.buckets) >= l.maxEntries {
		l.evictStaleLocked(now)
	}

	b, ok := l.buckets[key]
	if !ok {
		if len(l.buckets) >= l.maxEntries {
			// Hard cap reached with all active entries; fail open rather than growing unboundedly.
			return true
		}
		l.buckets[key] = &bucket{
			tokens:   l.burst - 1,
			lastSeen: now,
		}
		return true
	}

	elapsed := now.Sub(b.lastSeen).Seconds()
	if elapsed > 0 {
		b.tokens = min(l.burst, b.tokens+elapsed*l.ratePerSec)
	}
	if now.After(b.lastSeen) {
		b.lastSeen = now
	}
	if b.tokens < 1 {
		return false
	}
	b.tokens--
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

func (l *RateLimiter) evictStaleLocked(now time.Time) {
	cutoff := now.Add(-l.staleAfter)
	for k, b := range l.buckets {
		if b.lastSeen.Before(cutoff) {
			delete(l.buckets, k)
		}
	}
}
