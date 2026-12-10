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
// due to excessive queuing delay (CoDel sojourn timeout).
var ErrAdaptiveShed = errors.New("adaptive concurrency shed")

// AdaptiveConfig configures a Gradient2 + AIMD + CoDel concurrency limiter.
type AdaptiveConfig struct {
	MinLimit     int
	MaxLimit     int
	InitialLimit int
	MaxQueueWait time.Duration
	MinRTTWindow time.Duration
}

type adaptiveWaiter struct {
	ch       chan struct{}
	granted  bool
	canceled bool
}

// AdaptiveLimiter protects downstream AI providers from metastable overload using
// Gradient2 latency-gradient tracking (Little's Law), AIMD multiplicative decrease on
// upstream 429/5xx drops, and CoDel bounded queue sojourn admission control.
type AdaptiveLimiter struct {
	minLimit     int
	maxLimit     int
	maxQueueWait time.Duration
	minRTTWindow time.Duration
	nowFn        func() time.Time

	mu          sync.Mutex
	limit       int
	fracLimit   float64
	inFlight    int
	minRTT      time.Duration
	minRTTUntil time.Time
	shortRTT    float64
	lastDropAt  time.Time
	waiters     []*adaptiveWaiter
}

// AdaptiveLease is an affine single-use lease returned by AdaptiveLimiter.Acquire.
type AdaptiveLease struct {
	limiter   *AdaptiveLimiter
	startedAt time.Time
	released  atomic.Bool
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
	rttWin := cfg.MinRTTWindow
	if rttWin <= 0 {
		rttWin = 30 * time.Second
	}

	return &AdaptiveLimiter{
		minLimit:     minLim,
		maxLimit:     maxLim,
		maxQueueWait: maxWait,
		minRTTWindow: rttWin,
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
// with ErrAdaptiveShed if queue sojourn exceeds MaxQueueWait.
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
	now := l.nowFn()
	if l.inFlight < l.limit && len(l.waiters) == 0 {
		l.inFlight++
		l.mu.Unlock()
		return &AdaptiveLease{limiter: l, startedAt: now}, nil
	}
	w := &adaptiveWaiter{ch: make(chan struct{}, 1)}
	l.waiters = append(l.waiters, w)
	l.mu.Unlock()

	timer := time.NewTimer(l.maxQueueWait)
	defer timer.Stop()

	select {
	case <-w.ch:
		return &AdaptiveLease{limiter: l, startedAt: l.nowFn()}, nil
	case <-timer.C:
		l.cancelWaiter(w)
		return nil, ErrAdaptiveShed
	case <-ctx.Done():
		l.cancelWaiter(w)
		return nil, ctx.Err()
	}
}

func (l *AdaptiveLimiter) cancelWaiter(w *adaptiveWaiter) {
	l.mu.Lock()
	w.canceled = true
	wasGranted := w.granted
	l.mu.Unlock()
	if wasGranted {
		l.releaseSlotLockedSafe()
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
	for l.inFlight < l.limit && len(l.waiters) > 0 {
		w := l.waiters[0]
		copy(l.waiters, l.waiters[1:])
		l.waiters[len(l.waiters)-1] = nil
		l.waiters = l.waiters[:len(l.waiters)-1]
		if w.canceled {
			continue
		}
		w.granted = true
		l.inFlight++
		close(w.ch)
	}
}

// Success records a clean completion, updating Gradient2 RTT estimates and probing capacity up.
func (lease *AdaptiveLease) Success() {
	if lease == nil || lease.limiter == nil || !lease.released.CompareAndSwap(false, true) {
		return
	}
	l := lease.limiter
	now := l.nowFn()
	rtt := max(now.Sub(lease.startedAt), time.Microsecond)

	l.mu.Lock()
	defer l.mu.Unlock()

	if l.minRTT == 0 || !now.Before(l.minRTTUntil) || rtt < l.minRTT {
		l.minRTT = rtt
		l.minRTTUntil = now.Add(l.minRTTWindow)
	}
	rttNs := float64(rtt)
	if l.shortRTT == 0 {
		l.shortRTT = rttNs
	} else {
		l.shortRTT = 0.75*l.shortRTT + 0.25*rttNs
	}

	grad := clampFloat(float64(l.minRTT)/l.shortRTT, 0.5, 1.0)
	target := clampFloat(l.fracLimit*grad+1.0, float64(l.minLimit), float64(l.maxLimit))
	l.fracLimit = clampFloat(0.9*l.fracLimit+0.1*target, float64(l.minLimit), float64(l.maxLimit))
	l.limit = clampInt(int(math.Floor(l.fracLimit+0.5)), l.minLimit, l.maxLimit)

	l.releaseLocked()
}

// Drop records an upstream overload signal (429 / 5xx), applying AIMD multiplicative decrease.
func (lease *AdaptiveLease) Drop() {
	if lease == nil || lease.limiter == nil || !lease.released.CompareAndSwap(false, true) {
		return
	}
	l := lease.limiter
	now := l.nowFn()

	l.mu.Lock()
	defer l.mu.Unlock()

	// Debounce multiplicative cuts within a 200ms burst window so concurrent failures cut once.
	if l.lastDropAt.IsZero() || now.Sub(l.lastDropAt) >= 200*time.Millisecond {
		l.lastDropAt = now
		l.fracLimit = clampFloat(l.fracLimit*0.7, float64(l.minLimit), float64(l.maxLimit))
		l.limit = clampInt(int(math.Floor(l.fracLimit)), l.minLimit, l.maxLimit)
	}

	l.releaseLocked()
}

// Ignore releases the lease without altering RTT or limit (for client errors or caller cancellations).
func (lease *AdaptiveLease) Ignore() {
	if lease == nil || lease.limiter == nil || !lease.released.CompareAndSwap(false, true) {
		return
	}
	lease.limiter.releaseSlotLockedSafe()
}

func clampFloat(v, lo, hi float64) float64 {
	return min(max(v, lo), hi)
}

func clampInt(v, lo, hi int) int {
	return min(max(v, lo), hi)
}
