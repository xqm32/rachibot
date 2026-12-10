package bg

import (
	"context"
	"errors"
	"sync"
	"time"
)

const (
	defaultLimiterLimit   = 16
	defaultLimiterMaxWait = 5 * time.Second
)

// ErrQueueBusy is returned when Limiter.Acquire exceeds its max queue wait.
var ErrQueueBusy = errors.New("concurrency queue busy")

// Limiter is a bounded semaphore protecting downstream providers from unbounded concurrency.
type Limiter struct {
	sem     chan struct{}
	maxWait time.Duration
}

// NewLimiter constructs a Limiter with the given concurrency limit and queue wait timeout.
func NewLimiter(limit int, maxWait time.Duration) *Limiter {
	if limit <= 0 {
		limit = defaultLimiterLimit
	}
	if maxWait <= 0 {
		maxWait = defaultLimiterMaxWait
	}
	return &Limiter{
		sem:     make(chan struct{}, limit),
		maxWait: maxWait,
	}
}

// InFlight returns the number of currently acquired slots.
func (l *Limiter) InFlight() int {
	if l == nil {
		return 0
	}
	return len(l.sem)
}

// Acquire blocks up to min(ctx deadline, maxWait) for a concurrency slot, returning
// ErrQueueBusy when maxWait expires or ctx.Err() when ctx is canceled.
// The returned release function is idempotent.
func (l *Limiter) Acquire(ctx context.Context) (release func(), err error) {
	if l == nil {
		return func() {}, nil
	}
	if ctx == nil {
		ctx = context.Background()
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}

	// Fast path without timer allocation.
	select {
	case l.sem <- struct{}{}:
		return l.newRelease(), nil
	default:
	}

	timer := time.NewTimer(l.maxWait)
	defer timer.Stop()

	select {
	case l.sem <- struct{}{}:
		return l.newRelease(), nil
	case <-timer.C:
		return nil, ErrQueueBusy
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

func (l *Limiter) newRelease() func() {
	var once sync.Once
	return func() {
		once.Do(func() {
			<-l.sem
		})
	}
}
