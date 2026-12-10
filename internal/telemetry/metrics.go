package telemetry

import (
	"context"
	"math"
	"os"
	"runtime/metrics"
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

type appInstruments struct {
	reqCounter    metric.Int64Counter
	reqDuration   metric.Float64Histogram
	genAIDuration metric.Float64Histogram
	genAITokens   metric.Int64Counter
	adaptiveSheds metric.Int64Counter
}

var (
	instMu     sync.RWMutex
	cachedMP   metric.MeterProvider
	cachedInst *appInstruments
)

func getAppInstruments() *appInstruments {
	mp := otel.GetMeterProvider()
	instMu.RLock()
	if cachedInst != nil && cachedMP == mp {
		inst := cachedInst
		instMu.RUnlock()
		return inst
	}
	instMu.RUnlock()

	instMu.Lock()
	defer instMu.Unlock()
	if cachedInst != nil && cachedMP == mp {
		return cachedInst
	}
	inst := newAppInstruments(mp.Meter("rachibot"))
	cachedMP = mp
	cachedInst = inst
	return inst
}

func newAppInstruments(m metric.Meter) *appInstruments {
	reqCounter, _ := m.Int64Counter(
		"rachibot.requests",
		metric.WithDescription("Total pipeline requests processed"),
		metric.WithUnit("{request}"),
	)
	reqDuration, _ := m.Float64Histogram(
		"rachibot.request.duration",
		metric.WithDescription("Pipeline request duration in milliseconds"),
		metric.WithUnit("ms"),
		metric.WithExplicitBucketBoundaries(50, 250, 1000, 2500, 5000, 10000, 20000, 45000, 90000, 180000),
	)
	genAIDuration, _ := m.Float64Histogram(
		"gen_ai.client.operation.duration",
		metric.WithDescription("GenAI provider operation duration in seconds"),
		metric.WithUnit("s"),
		metric.WithExplicitBucketBoundaries(0.1, 0.5, 1, 2.5, 5, 10, 20, 45, 90, 180),
	)
	genAITokens, _ := m.Int64Counter(
		"gen_ai.client.token.usage",
		metric.WithDescription("GenAI tokens consumed per operation"),
		metric.WithUnit("{token}"),
	)
	adaptiveSheds, _ := m.Int64Counter(
		"rachibot.adaptive.sheds",
		metric.WithDescription("Requests shed by per-provider CoDel/AIMD concurrency limiters"),
		metric.WithUnit("{request}"),
	)
	return &appInstruments{
		reqCounter:    reqCounter,
		reqDuration:   reqDuration,
		genAIDuration: genAIDuration,
		genAITokens:   genAITokens,
		adaptiveSheds: adaptiveSheds,
	}
}

// RecordPipelineRequest records request count and latency metrics via the active OTel MeterProvider.
func RecordPipelineRequest(ctx context.Context, outcome, providerName string, duration time.Duration) {
	inst := getAppInstruments()
	attrs := metric.WithAttributes(
		attribute.String("rachibot.outcome", outcome),
		attribute.String("rachibot.provider", providerName),
	)
	if inst.reqCounter != nil {
		inst.reqCounter.Add(ctx, 1, attrs)
	}
	if inst.reqDuration != nil {
		inst.reqDuration.Record(ctx, float64(duration.Microseconds())/1000.0, attrs)
	}
}

// RecordGenAICall records upstream GenAI client duration and token usage following OTel SemConv v1.37+.
func RecordGenAICall(
	ctx context.Context,
	providerName, modelName, errorType string,
	duration time.Duration,
	inputTokens, outputTokens, reasoningTokens int64,
) {
	inst := getAppInstruments()
	baseAttrs := []attribute.KeyValue{
		attribute.String("gen_ai.provider.name", providerName),
		attribute.String("gen_ai.request.model", modelName),
	}
	if inst.genAIDuration != nil {
		durAttrs := baseAttrs
		if errorType != "" {
			durAttrs = append(durAttrs, attribute.String("error.type", errorType))
		}
		inst.genAIDuration.Record(ctx, duration.Seconds(), metric.WithAttributes(durAttrs...))
	}
	if inst.genAITokens != nil {
		if inputTokens > 0 {
			inst.genAITokens.Add(ctx, inputTokens, metric.WithAttributes(
				append(baseAttrs, attribute.String("gen_ai.token.type", "input"))...,
			))
		}
		if outputTokens > 0 {
			inst.genAITokens.Add(ctx, outputTokens, metric.WithAttributes(
				append(baseAttrs, attribute.String("gen_ai.token.type", "output"))...,
			))
		}
		if reasoningTokens > 0 {
			inst.genAITokens.Add(ctx, reasoningTokens, metric.WithAttributes(
				append(baseAttrs, attribute.String("gen_ai.token.type", "reasoning"))...,
			))
		}
	}
}

// RecordAdaptiveShed increments the per-provider overload shedding counter.
func RecordAdaptiveShed(ctx context.Context, providerName string) {
	inst := getAppInstruments()
	if inst.adaptiveSheds != nil {
		inst.adaptiveSheds.Add(ctx, 1, metric.WithAttributes(attribute.String("rachibot.provider", providerName)))
	}
}

func metricsEnabled() bool {
	if strings.EqualFold(strings.TrimSpace(os.Getenv("OTEL_METRICS_EXPORTER")), "none") {
		return false
	}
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
	_ = getAppInstruments()
	return mp.Shutdown, nil
}

func registerRuntimeMetrics(m metric.Meter) error {
	heapAlloc, err := m.Int64ObservableGauge("process.runtime.go.mem.heap_alloc",
		metric.WithDescription("Bytes of allocated heap objects"), metric.WithUnit("By"))
	if err != nil {
		return err
	}
	heapLive, err := m.Int64ObservableGauge("process.runtime.go.mem.heap_live",
		metric.WithDescription("Bytes of live heap objects marked by the previous GC"), metric.WithUnit("By"))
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
	goMemLimit, err := m.Int64ObservableGauge("process.runtime.go.mem.gomemlimit",
		metric.WithDescription("Configured Go runtime soft memory limit (GOMEMLIMIT)"), metric.WithUnit("By"))
	if err != nil {
		return err
	}
	gcCount, err := m.Int64ObservableCounter("process.runtime.go.gc.count",
		metric.WithDescription("Number of completed GC cycles"), metric.WithUnit("{gc}"))
	if err != nil {
		return err
	}
	gcLimiterLastCycle, err := m.Int64ObservableGauge("process.runtime.go.gc.limiter_last_cycle",
		metric.WithDescription("Last GC cycle in which the GOMEMLIMIT CPU limiter was active"), metric.WithUnit("{gc}"))
	if err != nil {
		return err
	}
	cpuGC, err := m.Float64ObservableCounter("process.runtime.go.cpu.gc",
		metric.WithDescription("Estimated CPU seconds spent performing GC tasks"), metric.WithUnit("s"))
	if err != nil {
		return err
	}
	cpuUser, err := m.Float64ObservableCounter("process.runtime.go.cpu.user",
		metric.WithDescription("Estimated CPU seconds spent executing user Go code"), metric.WithUnit("s"))
	if err != nil {
		return err
	}
	gcPauseCPU, err := m.Float64ObservableCounter("process.runtime.go.gc.pause_cpu",
		metric.WithDescription("Estimated CPU seconds paused by GC stop-the-world"), metric.WithUnit("s"))
	if err != nil {
		return err
	}
	goroutines, err := m.Int64ObservableGauge("process.runtime.go.goroutines",
		metric.WithDescription("Number of goroutines that currently exist"), metric.WithUnit("{goroutine}"))
	if err != nil {
		return err
	}

	var mu sync.Mutex
	samples := []metrics.Sample{
		{Name: "/memory/classes/heap/objects:bytes"},
		{Name: "/gc/heap/live:bytes"},
		{Name: "/memory/classes/heap/unused:bytes"},
		{Name: "/memory/classes/heap/free:bytes"},
		{Name: "/memory/classes/heap/released:bytes"},
		{Name: "/memory/classes/total:bytes"},
		{Name: "/gc/gomemlimit:bytes"},
		{Name: "/gc/cycles/total:gc-cycles"},
		{Name: "/gc/limiter/last-enabled:gc-cycle"},
		{Name: "/cpu/classes/gc/total:cpu-seconds"},
		{Name: "/cpu/classes/user:cpu-seconds"},
		{Name: "/cpu/classes/gc/pause:cpu-seconds"},
		{Name: "/sched/goroutines:goroutines"},
	}

	_, err = m.RegisterCallback(func(_ context.Context, o metric.Observer) error {
		mu.Lock()
		metrics.Read(samples)
		objects := sampleInt64(samples[0])
		live := sampleInt64(samples[1])
		unused := sampleInt64(samples[2])
		free := sampleInt64(samples[3])
		released := sampleInt64(samples[4])
		totalSys := sampleInt64(samples[5])
		softLimit := sampleInt64(samples[6])
		cycles := sampleInt64(samples[7])
		limiterCycle := sampleInt64(samples[8])
		gcCPU := sampleFloat64(samples[9])
		userCPU := sampleFloat64(samples[10])
		pauseCPU := sampleFloat64(samples[11])
		goros := sampleInt64(samples[12])
		mu.Unlock()

		o.ObserveInt64(heapAlloc, objects)
		o.ObserveInt64(heapLive, live)
		o.ObserveInt64(heapInuse, objects+unused)
		o.ObserveInt64(heapIdle, free+released)
		o.ObserveInt64(memSys, totalSys)
		o.ObserveInt64(goMemLimit, softLimit)
		o.ObserveInt64(gcCount, cycles)
		o.ObserveInt64(gcLimiterLastCycle, limiterCycle)
		o.ObserveFloat64(cpuGC, gcCPU)
		o.ObserveFloat64(cpuUser, userCPU)
		o.ObserveFloat64(gcPauseCPU, pauseCPU)
		o.ObserveInt64(goroutines, goros)
		return nil
	}, heapAlloc, heapLive, heapInuse, heapIdle, memSys, goMemLimit, gcCount, gcLimiterLastCycle, cpuGC, cpuUser, gcPauseCPU, goroutines)
	return err
}

func sampleInt64(s metrics.Sample) int64 {
	if s.Value.Kind() != metrics.KindUint64 {
		return 0
	}
	v := s.Value.Uint64()
	if v > math.MaxInt64 {
		return math.MaxInt64
	}
	return int64(v)
}

func sampleFloat64(s metrics.Sample) float64 {
	if s.Value.Kind() != metrics.KindFloat64 {
		return 0
	}
	v := s.Value.Float64()
	if math.IsNaN(v) || math.IsInf(v, 0) {
		return 0
	}
	return v
}
