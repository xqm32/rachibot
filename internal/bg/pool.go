// Package bg provides a bounded background worker pool with lifecycle context,
// timeout enforcement, OpenTelemetry span linking, panic recovery, and graceful draining.
package bg

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"sync"
	"time"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"
)

const (
	defaultMaxJobs = 64
	defaultTimeout = 10 * time.Minute
)

// ErrPoolClosed indicates that a Pool has begun draining or closed and no longer accepts new tasks.
var ErrPoolClosed = errors.New("bg pool closed")

type poolState uint8

const (
	poolRunning poolState = iota
	poolDraining
	poolClosed
)

// Pool manages bounded asynchronous background tasks sharing a lifecycle base context.
type Pool struct {
	mu      sync.RWMutex
	state   poolState
	closing chan struct{}
	baseCtx context.Context
	timeout time.Duration
	sem     chan struct{}
	wg      sync.WaitGroup
}

// New constructs a Pool with the given base context, concurrency limit, and per-task timeout.
func New(baseCtx context.Context, maxJobs int, timeout time.Duration) *Pool {
	if baseCtx == nil {
		baseCtx = context.Background()
	}
	if maxJobs <= 0 {
		maxJobs = defaultMaxJobs
	}
	if timeout <= 0 {
		timeout = defaultTimeout
	}
	return &Pool{
		state:   poolRunning,
		closing: make(chan struct{}),
		baseCtx: baseCtx,
		timeout: timeout,
		sem:     make(chan struct{}, maxJobs),
	}
}

// SetBaseContext updates the parent lifecycle context used for newly spawned tasks.
func (p *Pool) SetBaseContext(ctx context.Context) {
	if ctx == nil {
		return
	}
	p.mu.Lock()
	p.baseCtx = ctx
	p.mu.Unlock()
}

// Close transitions the Pool into draining mode so no new tasks are admitted.
// It is idempotent and safe to call concurrently.
func (p *Pool) Close() {
	p.mu.Lock()
	if p.state == poolRunning {
		p.state = poolDraining
		close(p.closing)
	}
	p.mu.Unlock()
}

// Wait blocks until all active tasks in the pool have exited.
// Callers waiting during shutdown should prefer Close()+Wait() or Drain(ctx) so no concurrent Spawn enters WaitGroup.Add.
func (p *Pool) Wait() {
	p.wg.Wait()
}

// Drain closes the pool to new admissions and waits for in-flight tasks until they exit or ctx expires.
// Because Go WaitGroup waits are not preemptible, tasks must honor baseCtx cancellation; if ctx
// expires first, the waiter goroutine stays blocked until remaining tasks exit and markClosed runs.
func (p *Pool) Drain(ctx context.Context) error {
	p.Close()
	if ctx == nil {
		p.wg.Wait()
		p.markClosed()
		return nil
	}
	done := make(chan struct{})
	go func() {
		p.wg.Wait()
		p.markClosed()
		close(done)
	}()
	select {
	case <-done:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (p *Pool) markClosed() {
	p.mu.Lock()
	p.state = poolClosed
	p.mu.Unlock()
}

// Spawn blocks until a worker slot is available or parentCtx is canceled, then runs fn.
func (p *Pool) Spawn(
	parentCtx context.Context,
	tracer trace.Tracer,
	spanName string,
	attrs []attribute.KeyValue,
	fn func(ctx context.Context),
) error {
	return p.SpawnWithPanic(parentCtx, tracer, spanName, attrs, fn, nil)
}

// TrySpawn attempts to acquire a worker slot without blocking.
// It returns false immediately if the pool is at capacity or closing/closed.
func (p *Pool) TrySpawn(
	parentCtx context.Context,
	tracer trace.Tracer,
	spanName string,
	attrs []attribute.KeyValue,
	fn func(ctx context.Context),
) bool {
	p.mu.RLock()
	if p.state != poolRunning {
		p.mu.RUnlock()
		return false
	}
	p.mu.RUnlock()

	select {
	case p.sem <- struct{}{}:
		if !p.admitAndLaunch(parentCtx, tracer, spanName, attrs, fn, nil) {
			<-p.sem
			return false
		}
		return true
	default:
		return false
	}
}

// SpawnWithPanic blocks until a worker slot is available, parentCtx is canceled, or the pool closes, then runs fn.
// If fn panics and onPanic is non-nil, onPanic is invoked with the task context and recovered value.
func (p *Pool) SpawnWithPanic(
	parentCtx context.Context,
	tracer trace.Tracer,
	spanName string,
	attrs []attribute.KeyValue,
	fn func(ctx context.Context),
	onPanic func(ctx context.Context, r any),
) error {
	if parentCtx == nil {
		parentCtx = context.Background()
	}
	p.mu.RLock()
	closed := p.state != poolRunning
	p.mu.RUnlock()
	if closed {
		return ErrPoolClosed
	}

	select {
	case p.sem <- struct{}{}:
		if !p.admitAndLaunch(parentCtx, tracer, spanName, attrs, fn, onPanic) {
			<-p.sem
			return ErrPoolClosed
		}
		return nil
	case <-p.closing:
		return ErrPoolClosed
	case <-parentCtx.Done():
		return parentCtx.Err()
	}
}

func (p *Pool) admitAndLaunch(
	parentCtx context.Context,
	tracer trace.Tracer,
	spanName string,
	attrs []attribute.KeyValue,
	fn func(ctx context.Context),
	onPanic func(ctx context.Context, r any),
) bool {
	p.mu.RLock()
	if p.state != poolRunning {
		p.mu.RUnlock()
		return false
	}
	baseCtx := p.baseCtx
	if baseCtx == nil {
		baseCtx = context.Background()
	}
	// wg.Add runs under RLock while Close transitions state under Lock before Wait,
	// preventing WaitGroup.Add/Wait races by construction.
	p.wg.Add(1)
	p.mu.RUnlock()

	if parentCtx == nil {
		parentCtx = context.Background()
	}
	parentLink := trace.LinkFromContext(parentCtx)
	bgCtx, cancel := context.WithTimeout(baseCtx, p.timeout)

	go func() {
		defer func() { <-p.sem }()
		defer p.wg.Done()
		defer cancel()

		taskCtx := bgCtx
		var span trace.Span
		if tracer != nil && spanName != "" {
			spanAttrs := make([]attribute.KeyValue, 0, len(attrs)+2)
			spanAttrs = append(spanAttrs, attrs...)
			spanAttrs = append(spanAttrs,
				attribute.Int("bg.pool.active", len(p.sem)),
				attribute.Int("bg.pool.capacity", cap(p.sem)),
			)
			taskCtx, span = tracer.Start(bgCtx, spanName,
				trace.WithLinks(parentLink),
				trace.WithAttributes(spanAttrs...),
			)
			defer span.End()
		}

		defer func() {
			if r := recover(); r != nil {
				if span != nil {
					panicErr := fmt.Errorf("panic: %v", r)
					span.RecordError(panicErr)
					span.SetStatus(codes.Error, panicErr.Error())
					span.AddEvent("bg.panic")
				}
				if onPanic != nil {
					onPanic(taskCtx, r)
				} else {
					slog.ErrorContext(taskCtx, "background task panic", "span", spanName, "panic", r)
				}
			}
		}()

		fn(taskCtx)
	}()
	return true
}
