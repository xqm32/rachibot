package telemetry

import (
	"context"
	"os"
	"runtime"
	"strings"
	"sync"
	"time"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/exporters/otlp/otlpmetric/otlpmetrichttp"
	"go.opentelemetry.io/otel/metric"
	sdkmetric "go.opentelemetry.io/otel/sdk/metric"
	"go.opentelemetry.io/otel/sdk/resource"
)

var (
	metricsOnce sync.Once
	reqCounter  metric.Int64Counter
	reqDuration metric.Float64Histogram
)

func initAppInstruments() {
	metricsOnce.Do(func() {
		m := otel.Meter("rachibot")
		reqCounter, _ = m.Int64Counter(
			"rachibot.requests",
			metric.WithDescription("Total pipeline requests processed"),
			metric.WithUnit("{request}"),
		)
		reqDuration, _ = m.Float64Histogram(
			"rachibot.request.duration",
			metric.WithDescription("Pipeline request duration in milliseconds"),
			metric.WithUnit("ms"),
		)
	})
}

// RecordPipelineRequest records request count and latency metrics via the global OTel MeterProvider.
// It is a zero-cost no-op when metrics export is disabled.
func RecordPipelineRequest(ctx context.Context, outcome, providerName string, duration time.Duration) {
	initAppInstruments()
	attrs := metric.WithAttributes(
		attribute.String("rachibot.outcome", outcome),
		attribute.String("rachibot.provider", providerName),
	)
	if reqCounter != nil {
		reqCounter.Add(ctx, 1, attrs)
	}
	if reqDuration != nil {
		reqDuration.Record(ctx, float64(duration.Microseconds())/1000.0, attrs)
	}
}

func metricsEnabled() bool {
	if os.Getenv("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT") != "" {
		return true
	}
	return strings.EqualFold(strings.TrimSpace(os.Getenv("OTEL_METRICS_EXPORTER")), "otlp")
}

func setupMetrics(ctx context.Context, res *resource.Resource) (func(context.Context) error, error) {
	if !metricsEnabled() {
		return nil, nil
	}
	exp, err := otlpmetrichttp.New(ctx)
	if err != nil {
		return nil, err
	}
	reader := sdkmetric.NewPeriodicReader(exp, sdkmetric.WithInterval(60*time.Second))
	mp := sdkmetric.NewMeterProvider(
		sdkmetric.WithReader(reader),
		sdkmetric.WithResource(res),
	)
	if err := registerRuntimeMetrics(mp.Meter("rachibot/runtime")); err != nil {
		_ = mp.Shutdown(ctx)
		return nil, err
	}
	otel.SetMeterProvider(mp)
	initAppInstruments()
	return mp.Shutdown, nil
}

func registerRuntimeMetrics(m metric.Meter) error {
	heapAlloc, err := m.Int64ObservableGauge("process.runtime.go.mem.heap_alloc",
		metric.WithDescription("Bytes of allocated heap objects"), metric.WithUnit("By"))
	if err != nil {
		return err
	}
	heapInuse, err := m.Int64ObservableGauge("process.runtime.go.mem.heap_inuse",
		metric.WithDescription("Bytes in in-use spans"), metric.WithUnit("By"))
	if err != nil {
		return err
	}
	heapIdle, err := m.Int64ObservableGauge("process.runtime.go.mem.heap_idle",
		metric.WithDescription("Bytes in idle (unused) spans"), metric.WithUnit("By"))
	if err != nil {
		return err
	}
	memSys, err := m.Int64ObservableGauge("process.runtime.go.mem.sys",
		metric.WithDescription("Total bytes of memory obtained from the OS"), metric.WithUnit("By"))
	if err != nil {
		return err
	}
	gcCount, err := m.Int64ObservableCounter("process.runtime.go.gc.count",
		metric.WithDescription("Number of completed GC cycles"), metric.WithUnit("{gc}"))
	if err != nil {
		return err
	}
	goroutines, err := m.Int64ObservableGauge("process.runtime.go.goroutines",
		metric.WithDescription("Number of goroutines that currently exist"), metric.WithUnit("{goroutine}"))
	if err != nil {
		return err
	}

	_, err = m.RegisterCallback(func(_ context.Context, o metric.Observer) error {
		var ms runtime.MemStats
		runtime.ReadMemStats(&ms)
		o.ObserveInt64(heapAlloc, int64(ms.HeapAlloc)) //nolint:gosec // memory bytes fit comfortably in int64
		o.ObserveInt64(heapInuse, int64(ms.HeapInuse)) //nolint:gosec // memory bytes fit comfortably in int64
		o.ObserveInt64(heapIdle, int64(ms.HeapIdle))   //nolint:gosec // memory bytes fit comfortably in int64
		o.ObserveInt64(memSys, int64(ms.Sys))          //nolint:gosec // memory bytes fit comfortably in int64
		o.ObserveInt64(gcCount, int64(ms.NumGC))       //nolint:gosec // GC count fits in int64
		o.ObserveInt64(goroutines, int64(runtime.NumGoroutine()))
		return nil
	}, heapAlloc, heapInuse, heapIdle, memSys, gcCount, goroutines)
	return err
}
