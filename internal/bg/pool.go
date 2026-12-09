// Package bg provides a bounded background worker pool with lifecycle context,
// timeout enforcement, OpenTelemetry span linking, panic recovery, and graceful draining.
package bg

import (
	"context"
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

// Pool manages bounded asynchronous background tasks sharing a lifecycle base context.
type Pool struct {
	mu      sync.RWMutex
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

func (p *Pool) getBaseContext() context.Context {
	p.mu.RLock()
	ctx := p.baseCtx
	p.mu.RUnlock()
	if ctx == nil {
		return context.Background()
	}
	return ctx
}

// Wait blocks until all active tasks in the pool have exited.
func (p *Pool) Wait() {
	p.wg.Wait()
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
// It returns false immediately if the pool is at capacity.
func (p *Pool) TrySpawn(
	parentCtx context.Context,
	tracer trace.Tracer,
	spanName string,
	attrs []attribute.KeyValue,
	fn func(ctx context.Context),
) bool {
	select {
	case p.sem <- struct{}{}:
		p.launch(parentCtx, tracer, spanName, attrs, fn, nil)
		return true
	default:
		return false
	}
}

// SpawnWithPanic blocks until a worker slot is available or parentCtx is canceled, then runs fn.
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
	select {
	case p.sem <- struct{}{}:
		p.launch(parentCtx, tracer, spanName, attrs, fn, onPanic)
		return nil
	case <-parentCtx.Done():
		return parentCtx.Err()
	}
}

func (p *Pool) launch(
	parentCtx context.Context,
	tracer trace.Tracer,
	spanName string,
	attrs []attribute.KeyValue,
	fn func(ctx context.Context),
	onPanic func(ctx context.Context, r any),
) {
	if parentCtx == nil {
		parentCtx = context.Background()
	}
	parentLink := trace.LinkFromContext(parentCtx)
	bgCtx, cancel := context.WithTimeout(p.getBaseContext(), p.timeout)
	p.wg.Add(1)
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
}
