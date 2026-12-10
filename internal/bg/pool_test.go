package bg

import (
	"context"
	"errors"
	"sync/atomic"
	"testing"
	"time"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace/noop"
)

func TestPoolSpawnAndWait(t *testing.T) {
	pool := New(context.Background(), 2, time.Second)
	tracer := noop.NewTracerProvider().Tracer("test")

	var ran atomic.Int32
	for range 4 {
		if err := pool.Spawn(t.Context(), tracer, "bg.test", []attribute.KeyValue{attribute.String("k", "v")}, func(ctx context.Context) {
			if ctx.Err() != nil {
				t.Errorf("unexpected context err: %v", ctx.Err())
			}
			time.Sleep(10 * time.Millisecond)
			ran.Add(1)
		}); err != nil {
			t.Fatalf("Spawn failed: %v", err)
		}
	}
	pool.Wait()
	if got := ran.Load(); got != 4 {
		t.Fatalf("ran = %d, want 4", got)
	}
}

func TestPoolTrySpawnBackpressure(t *testing.T) {
	pool := New(context.Background(), 1, time.Second)
	started := make(chan struct{})
	release := make(chan struct{})

	if !pool.TrySpawn(t.Context(), nil, "", nil, func(context.Context) {
		close(started)
		<-release
	}) {
		t.Fatal("first TrySpawn should succeed")
	}
	<-started

	if pool.TrySpawn(t.Context(), nil, "", nil, func(context.Context) {}) {
		t.Fatal("second TrySpawn should return false while slot is occupied")
	}

	close(release)
	pool.Wait()

	if !pool.TrySpawn(t.Context(), nil, "", nil, func(context.Context) {}) {
		t.Fatal("TrySpawn should succeed after slot is released")
	}
	pool.Wait()
}

func TestPoolSpawnParentCancelWhileWaiting(t *testing.T) {
	pool := New(context.Background(), 1, time.Second)
	started := make(chan struct{})
	release := make(chan struct{})

	if err := pool.Spawn(t.Context(), nil, "", nil, func(context.Context) {
		close(started)
		<-release
	}); err != nil {
		t.Fatal(err)
	}
	<-started

	waitCtx, cancel := context.WithTimeout(t.Context(), 15*time.Millisecond)
	defer cancel()
	err := pool.Spawn(waitCtx, nil, "", nil, func(context.Context) {})
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("Spawn err = %v, want context.DeadlineExceeded", err)
	}

	close(release)
	pool.Wait()
}

func TestPoolSpawnWithPanic(t *testing.T) {
	pool := New(context.Background(), 1, time.Second)
	gotPanic := make(chan any, 1)

	err := pool.SpawnWithPanic(t.Context(), nil, "bg.panic", nil, func(context.Context) {
		panic("boom")
	}, func(_ context.Context, r any) {
		gotPanic <- r
	})
	if err != nil {
		t.Fatalf("SpawnWithPanic err = %v", err)
	}
	pool.Wait()

	select {
	case r := <-gotPanic:
		if r != "boom" {
			t.Fatalf("recovered = %v, want boom", r)
		}
	default:
		t.Fatal("expected panic callback to be invoked")
	}
}

func TestPoolSetBaseContext(t *testing.T) {
	base1 := t.Context()
	pool := New(base1, 1, time.Second)

	base2, cancel2 := context.WithCancel(context.Background())
	pool.SetBaseContext(base2)

	canceled := make(chan struct{})
	if err := pool.Spawn(t.Context(), nil, "", nil, func(ctx context.Context) {
		<-ctx.Done()
		close(canceled)
	}); err != nil {
		t.Fatal(err)
	}

	cancel2()
	select {
	case <-canceled:
	case <-time.After(time.Second):
		t.Fatal("task did not observe updated base context cancellation")
	}
	pool.Wait()
}

func TestPoolDrainRejectsNewSpawns(t *testing.T) {
	pool := New(context.Background(), 2, time.Second)
	started := make(chan struct{})
	release := make(chan struct{})

	if err := pool.Spawn(t.Context(), nil, "", nil, func(context.Context) {
		close(started)
		<-release
	}); err != nil {
		t.Fatal(err)
	}
	<-started

	drainDone := make(chan error, 1)
	go func() {
		drainDone <- pool.Drain(t.Context())
	}()

	// Wait until Drain has closed the pool.
	<-pool.closing

	if err := pool.Spawn(t.Context(), nil, "", nil, func(context.Context) {}); !errors.Is(err, ErrPoolClosed) {
		t.Fatalf("Spawn after Close = %v, want ErrPoolClosed", err)
	}
	if pool.TrySpawn(t.Context(), nil, "", nil, func(context.Context) {}) {
		t.Fatal("TrySpawn after Close must return false")
	}

	close(release)
	if err := <-drainDone; err != nil {
		t.Fatalf("Drain failed: %v", err)
	}
}

func TestPoolDrainTimeoutAndLateExit(t *testing.T) {
	baseCtx, cancelBase := context.WithCancel(t.Context())
	pool := New(baseCtx, 1, time.Second)
	started := make(chan struct{})

	if err := pool.Spawn(t.Context(), nil, "", nil, func(ctx context.Context) {
		close(started)
		<-ctx.Done()
	}); err != nil {
		t.Fatal(err)
	}
	<-started

	drainCtx, cancelDrain := context.WithTimeout(t.Context(), 15*time.Millisecond)
	defer cancelDrain()
	if err := pool.Drain(drainCtx); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("Drain err = %v, want context.DeadlineExceeded", err)
	}

	cancelBase()
	pool.Wait()
}
