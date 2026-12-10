package bg

import (
	"context"
	"errors"
	"math"
	"sync"
	"sync/atomic"
	"time"
)

// ErrAdaptiveShed is returned when the adaptive concurrency limiter sheds a request
// due to excessive queuing delay.
var ErrAdaptiveShed = errors.New("adaptive concurrency shed")

// AdaptiveConfig configures a congestion-driven AIMD concurrency limiter with
// Little's Law bounded queueing and Adaptive LIFO-CoDel overload dispatch.
type AdaptiveConfig struct {
	MinLimit     int
	MaxLimit     int
	InitialLimit int
	MaxQueueWait time.Duration
	MaxQueueLen  int
	CoDelTarget  time.Duration
}

type adaptiveWaiter struct {
	prev       *adaptiveWaiter
	next       *adaptiveWaiter
	enqueuedAt time.Time
	queued     bool
	granted    bool
	canceled   bool
	ch         chan struct{}
}

// AdaptiveLimiter protects downstream AI providers from overload using explicit congestion-signal
// AIMD (+1 per full window on Success, multiplicative cut on 429/5xx Drop), Little's Law bounded
// queue admission, and Adaptive LIFO-CoDel dispatch (FIFO under normal load, LIFO while head sojourn
// exceeds CoDelTarget). End-to-end RTT is intentionally ignored because heterogeneous LLM token
// lengths create 50x-100x natural variance.
type AdaptiveLimiter struct {
	minLimit     int
	maxLimit     int
	maxQueueWait time.Duration
	maxQueueLen  int
	coDelTarget  time.Duration
	nowFn        func() time.Time

	mu         sync.Mutex
	limit      int
	fracLimit  float64
	inFlight   int
	lastDropAt time.Time
	head       *adaptiveWaiter
	tail       *adaptiveWaiter
	waiterLen  int
}

// AdaptiveLease is an affine single-use lease returned by AdaptiveLimiter.Acquire.
type AdaptiveLease struct {
	limiter  *AdaptiveLimiter
	released atomic.Bool
}

// NewAdaptiveLimiter constructs an AdaptiveLimiter with sane defaults for zero-value config fields.
func NewAdaptiveLimiter(cfg AdaptiveConfig) *AdaptiveLimiter {
	minLim := max(cfg.MinLimit, 1)
	if cfg.MinLimit == 0 {
		minLim = 2
	}
	maxLim := max(cfg.MaxLimit, minLim)
	if cfg.MaxLimit == 0 {
		maxLim = max(32, minLim)
	}
	initLim := cfg.InitialLimit
	if initLim <= 0 {
		initLim = min(maxLim, max(minLim, 16))
	}
	initLim = min(max(initLim, minLim), maxLim)

	maxWait := cfg.MaxQueueWait
	if maxWait <= 0 {
		maxWait = 5 * time.Second
	}
	maxQueueLen := cfg.MaxQueueLen
	if maxQueueLen <= 0 {
		maxQueueLen = max(maxLim*4, 64)
	}
	coDelTarget := cfg.CoDelTarget
	if coDelTarget <= 0 {
		coDelTarget = min(maxWait/4, 500*time.Millisecond)
		if coDelTarget <= 0 {
			coDelTarget = maxWait
		}
	}

	return &AdaptiveLimiter{
		minLimit:     minLim,
		maxLimit:     maxLim,
		maxQueueWait: maxWait,
		maxQueueLen:  maxQueueLen,
		coDelTarget:  coDelTarget,
		nowFn:        time.Now,
		limit:        initLim,
		fracLimit:    float64(initLim),
	}
}

// Stats returns a snapshot of active in-flight leases and the current dynamic limit.
func (l *AdaptiveLimiter) Stats() (inFlight, limit int) {
	if l == nil {
		return 0, 0
	}
	l.mu.Lock()
	inFlight, limit = l.inFlight, l.limit
	l.mu.Unlock()
	return inFlight, limit
}

// Acquire waits up to min(ctx deadline, MaxQueueWait) for a concurrency slot, failing fast
// with ErrAdaptiveShed if queue wait exceeds MaxQueueWait.
func (l *AdaptiveLimiter) Acquire(ctx context.Context) (*AdaptiveLease, error) {
	if l == nil {
		return &AdaptiveLease{}, nil
	}
	if ctx == nil {
		ctx = context.Background()
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}

	l.mu.Lock()
	if l.inFlight < l.limit && l.waiterLen == 0 {
		l.inFlight++
		l.mu.Unlock()
		return &AdaptiveLease{limiter: l}, nil
	}
	if l.waiterLen >= l.maxQueueLen {
		l.mu.Unlock()
		return nil, ErrAdaptiveShed
	}
	w := &adaptiveWaiter{
		enqueuedAt: l.nowFn(),
		ch:         make(chan struct{}),
	}
	l.pushWaiterLocked(w)
	l.mu.Unlock()

	timer := time.NewTimer(l.maxQueueWait)
	defer timer.Stop()

	select {
	case <-w.ch:
		return &AdaptiveLease{limiter: l}, nil
	case <-timer.C:
		l.cancelWaiter(w)
		return nil, ErrAdaptiveShed
	case <-ctx.Done():
		l.cancelWaiter(w)
		return nil, ctx.Err()
	}
}

func (l *AdaptiveLimiter) pushWaiterLocked(w *adaptiveWaiter) {
	w.prev = l.tail
	w.next = nil
	w.queued = true
	if l.tail != nil {
		l.tail.next = w
	} else {
		l.head = w
	}
	l.tail = w
	l.waiterLen++
}

func (l *AdaptiveLimiter) unlinkWaiterLocked(w *adaptiveWaiter) {
	if !w.queued {
		return
	}
	if w.prev != nil {
		w.prev.next = w.next
	} else {
		l.head = w.next
	}
	if w.next != nil {
		w.next.prev = w.prev
	} else {
		l.tail = w.prev
	}
	w.prev = nil
	w.next = nil
	w.queued = false
	l.waiterLen--
}

func (l *AdaptiveLimiter) popHeadLocked() *adaptiveWaiter {
	w := l.head
	if w == nil {
		return nil
	}
	l.unlinkWaiterLocked(w)
	return w
}

func (l *AdaptiveLimiter) popTailLocked() *adaptiveWaiter {
	w := l.tail
	if w == nil {
		return nil
	}
	l.unlinkWaiterLocked(w)
	return w
}

func (l *AdaptiveLimiter) popNextWaiterLocked(now time.Time) *adaptiveWaiter {
	if l.head == nil {
		return nil
	}
	if l.coDelTarget > 0 && now.Sub(l.head.enqueuedAt) >= l.coDelTarget {
		return l.popTailLocked()
	}
	return l.popHeadLocked()
}

func (l *AdaptiveLimiter) cancelWaiter(w *adaptiveWaiter) {
	l.mu.Lock()
	defer l.mu.Unlock()
	w.canceled = true
	if w.queued {
		l.unlinkWaiterLocked(w)
	}
	if w.granted {
		l.releaseLocked()
	}
}

func (l *AdaptiveLimiter) releaseSlotLockedSafe() {
	l.mu.Lock()
	l.releaseLocked()
	l.mu.Unlock()
}

func (l *AdaptiveLimiter) releaseLocked() {
	if l.inFlight > 0 {
		l.inFlight--
	}
	if l.inFlight >= l.limit || l.head == nil {
		return
	}
	now := l.nowFn()
	for l.inFlight < l.limit && l.head != nil {
		w := l.popNextWaiterLocked(now)
		if w.canceled {
			continue
		}
		w.granted = true
		l.inFlight++
		close(w.ch)
	}
}

// Success records a clean completion, applying classical AIMD additive increase (+1 per window).
func (l *AdaptiveLease) Success() {
	if l == nil || l.limiter == nil || !l.released.CompareAndSwap(false, true) {
		return
	}
	lim := l.limiter
	lim.mu.Lock()
	defer lim.mu.Unlock()

	lim.fracLimit = clampFloat(lim.fracLimit+1.0/max(lim.fracLimit, 1.0), float64(lim.minLimit), float64(lim.maxLimit))
	lim.limit = clampInt(int(math.Floor(lim.fracLimit)), lim.minLimit, lim.maxLimit)
	lim.releaseLocked()
}

// Drop records an upstream overload signal (429 / 5xx), applying AIMD multiplicative decrease.
func (l *AdaptiveLease) Drop() {
	if l == nil || l.limiter == nil || !l.released.CompareAndSwap(false, true) {
		return
	}
	lim := l.limiter
	now := lim.nowFn()

	lim.mu.Lock()
	defer lim.mu.Unlock()

	// Debounce multiplicative cuts within a 200ms burst window so concurrent failures cut once.
	if lim.lastDropAt.IsZero() || now.Sub(lim.lastDropAt) >= 200*time.Millisecond {
		lim.lastDropAt = now
		lim.fracLimit = clampFloat(lim.fracLimit*0.7, float64(lim.minLimit), float64(lim.maxLimit))
		lim.limit = clampInt(int(math.Floor(lim.fracLimit)), lim.minLimit, lim.maxLimit)
	}
	lim.releaseLocked()
}

// Ignore releases the lease without altering limit (for client errors or caller cancellations).
func (l *AdaptiveLease) Ignore() {
	if l == nil || l.limiter == nil || !l.released.CompareAndSwap(false, true) {
		return
	}
	l.limiter.releaseSlotLockedSafe()
}

func clampFloat(v, lo, hi float64) float64 {
	return min(max(v, lo), hi)
}

func clampInt(v, lo, hi int) int {
	return min(max(v, lo), hi)
}
