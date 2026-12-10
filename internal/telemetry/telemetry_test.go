package telemetry

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/model"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/codes"
	sdkmetric "go.opentelemetry.io/otel/sdk/metric"
	"go.opentelemetry.io/otel/sdk/metric/metricdata"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
)

func TestParseLogLevel(t *testing.T) {
	cases := []struct {
		raw  string
		want slog.Level
	}{
		{"debug", slog.LevelDebug},
		{"INFO", slog.LevelInfo},
		{"warn", slog.LevelWarn},
		{"WARNING", slog.LevelWarn},
		{"error", slog.LevelError},
		{"", slog.LevelInfo},
		{"unknown", slog.LevelInfo},
	}
	for _, tc := range cases {
		if got := ParseLogLevel(tc.raw); got != tc.want {
			t.Fatalf("ParseLogLevel(%q) = %v, want %v", tc.raw, got, tc.want)
		}
	}
}

func TestNewLoggerStructuredJSON(t *testing.T) {
	var buf bytes.Buffer
	logger := NewLogger(&buf, "warn")

	logger.Info("ignored info")
	if buf.Len() != 0 {
		t.Fatalf("expected info log filtered at warn level, got %q", buf.String())
	}

	logger.Warn("something happened", "qq", "123", "err", "boom")
	raw := strings.TrimSpace(buf.String())
	if strings.Contains(raw, "\n") {
		t.Fatalf("expected single-line JSON log, got %q", raw)
	}

	var entry map[string]any
	if err := json.Unmarshal([]byte(raw), &entry); err != nil {
		t.Fatalf("invalid json log: %v (%q)", err, raw)
	}
	if entry["level"] != "warn" {
		t.Fatalf("level = %v, want warn", entry["level"])
	}
	if entry["message"] != "something happened" {
		t.Fatalf("message = %v, want something happened", entry["message"])
	}
	if _, hasMsg := entry["msg"]; hasMsg {
		t.Fatalf("unexpected msg key alongside message: %+v", entry)
	}
	if _, hasTime := entry["time"]; !hasTime {
		t.Fatalf("missing time key: %+v", entry)
	}
	if entry["qq"] != "123" || entry["err"] != "boom" {
		t.Fatalf("unexpected attrs: %+v", entry)
	}

	buf.Reset()
	domainErr := model.WrapDomainError(model.ErrUnavailable, "rate limited", errors.New(`raw: {"error":"429"}`))
	logger.Error("request failed", "err", domainErr)
	var errEntry map[string]any
	if err := json.Unmarshal(buf.Bytes(), &errEntry); err != nil {
		t.Fatalf("unmarshal structured err log: %v", err)
	}
	errGroup, ok := errEntry["err"].(map[string]any)
	if !ok {
		t.Fatalf("expected err to be structured object, got %T (%v)", errEntry["err"], errEntry["err"])
	}
	if errGroup["message"] != "rate limited" || errGroup["kind"] != "unavailable" || errGroup["cause"] != `raw: {"error":"429"}` {
		t.Fatalf("unexpected structured err fields: %+v", errGroup)
	}
}

func TestLoggerTraceCorrelation(t *testing.T) {
	tp := sdktrace.NewTracerProvider()
	defer func() { _ = tp.Shutdown(context.Background()) }()

	ctx, span := tp.Tracer("test").Start(t.Context(), "op")
	defer span.End()

	var buf bytes.Buffer
	logger := NewLogger(&buf, "info").With("component", "test")
	logger.InfoContext(ctx, "traced log", "k", "v")

	var entry map[string]any
	if err := json.Unmarshal(buf.Bytes(), &entry); err != nil {
		t.Fatalf("unmarshal log: %v", err)
	}
	if entry["trace_id"] != span.SpanContext().TraceID().String() {
		t.Fatalf("trace_id = %v, want %s", entry["trace_id"], span.SpanContext().TraceID())
	}
	if entry["span_id"] != span.SpanContext().SpanID().String() {
		t.Fatalf("span_id = %v, want %s", entry["span_id"], span.SpanContext().SpanID())
	}
	if entry["component"] != "test" || entry["k"] != "v" {
		t.Fatalf("unexpected attrs: %+v", entry)
	}
}

func TestSetupOTelNoOpWhenUnconfigured(t *testing.T) {
	t.Setenv("OTEL_SDK_DISABLED", "")
	t.Setenv("OTEL_EXPORTER_OTLP_ENDPOINT", "")
	t.Setenv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "")
	t.Setenv("OTEL_TRACES_EXPORTER", "")
	t.Setenv("OTEL_METRICS_EXPORTER", "")

	shutdown, err := SetupOTel(t.Context(), "rachibot-test")
	if err != nil {
		t.Fatalf("SetupOTel error: %v", err)
	}
	if err := shutdown(t.Context()); err != nil {
		t.Fatalf("shutdown error: %v", err)
	}

	// Explicit exporter kill switches override configured OTLP endpoints cleanly.
	t.Setenv("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318")
	t.Setenv("OTEL_TRACES_EXPORTER", "none")
	t.Setenv("OTEL_METRICS_EXPORTER", "none")
	shutdownDisabled, err := SetupOTel(t.Context(), "rachibot-test")
	if err != nil {
		t.Fatalf("SetupOTel none override error: %v", err)
	}
	if err := shutdownDisabled(t.Context()); err != nil {
		t.Fatalf("shutdownDisabled error: %v", err)
	}
}

func TestWrapTransportSkipsTelegramHost(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusNoContent)
	}))
	defer srv.Close()

	client := &http.Client{Transport: WrapTransport(srv.Client().Transport)}
	req, err := http.NewRequestWithContext(t.Context(), http.MethodGet, srv.URL, nil)
	if err != nil {
		t.Fatal(err)
	}
	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusNoContent {
		t.Fatalf("status = %d, want 204", resp.StatusCode)
	}

	stub := &stubIdleTransport{base: srv.Client().Transport}
	wrapped := &http.Client{Transport: WrapTransport(stub)}
	wrapped.CloseIdleConnections()
	if !stub.closedIdle {
		t.Fatal("expected CloseIdleConnections to propagate through WrapTransport")
	}
}

type stubIdleTransport struct {
	base       http.RoundTripper
	closedIdle bool
}

func (s *stubIdleTransport) RoundTrip(r *http.Request) (*http.Response, error) {
	return s.base.RoundTrip(r)
}

func (s *stubIdleTransport) CloseIdleConnections() {
	s.closedIdle = true
}

func TestEndSpanAndServerSpanErrors(t *testing.T) {
	exp := tracetest.NewInMemoryExporter()
	tp := sdktrace.NewTracerProvider(sdktrace.WithSyncer(exp))
	defer func() { _ = tp.Shutdown(context.Background()) }()

	tracer := tp.Tracer("test")
	_, okSpan := tracer.Start(t.Context(), "ok-op")
	EndSpan(okSpan, nil)

	_, errSpan := tracer.Start(t.Context(), "err-op")
	EndSpan(errSpan, http.ErrServerClosed)

	_, clientErrSpan := tracer.Start(t.Context(), "srv-4xx")
	EndServerSpan(clientErrSpan, model.ErrBadInput("bad syntax"))

	_, serverErrSpan := tracer.Start(t.Context(), "srv-5xx")
	EndServerSpan(serverErrSpan, model.ErrServiceUnavailable("down"))

	spans := exp.GetSpans()
	if len(spans) != 4 {
		t.Fatalf("len(spans) = %d, want 4", len(spans))
	}
	if spans[0].Status.Code == codes.Error {
		t.Fatalf("expected ok-op status not error, got %+v", spans[0].Status)
	}
	if spans[1].Status.Code != codes.Error || len(spans[1].Events) == 0 {
		t.Fatalf("expected err-op error status + exception event, got status=%+v events=%d", spans[1].Status, len(spans[1].Events))
	}
	if spans[2].Status.Code == codes.Error {
		t.Fatalf("4xx client error must not mark server span as Error, got %+v", spans[2].Status)
	}
	if spans[3].Status.Code != codes.Error {
		t.Fatalf("5xx server error must mark server span as Error, got %+v", spans[3].Status)
	}
}

func TestRuntimeAndPipelineMetrics(t *testing.T) {
	// Calling RecordPipelineRequest before MeterProvider setup must not permanently pin a noop meter.
	RecordPipelineRequest(t.Context(), "warmup", "", time.Millisecond)

	reader := sdkmetric.NewManualReader()
	mp := sdkmetric.NewMeterProvider(sdkmetric.WithReader(reader))
	prevMP := otel.GetMeterProvider()
	otel.SetMeterProvider(mp)
	defer func() {
		otel.SetMeterProvider(prevMP)
		_ = mp.Shutdown(context.Background())
	}()

	if err := registerRuntimeMetrics(mp.Meter("rachibot/runtime")); err != nil {
		t.Fatalf("registerRuntimeMetrics error: %v", err)
	}
	RecordPipelineRequest(t.Context(), "ai", "gemini", 25*time.Millisecond)
	RecordGenAICall(t.Context(), "gcp.gemini", "gemini-2.5-flash", "", 150*time.Millisecond, 120, 45, 30)
	RecordAdaptiveShed(t.Context(), "gemini")

	var rm metricdata.ResourceMetrics
	if err := reader.Collect(t.Context(), &rm); err != nil {
		t.Fatalf("Collect error: %v", err)
	}
	names := make(map[string]bool)
	for _, sm := range rm.ScopeMetrics {
		for _, m := range sm.Metrics {
			names[m.Name] = true
		}
	}
	for _, want := range []string{
		"process.runtime.go.mem.heap_alloc",
		"process.runtime.go.mem.heap_live",
		"process.runtime.go.mem.gomemlimit",
		"process.runtime.go.gc.count",
		"process.runtime.go.gc.limiter_last_cycle",
		"process.runtime.go.cpu.gc",
		"process.runtime.go.cpu.user",
		"process.runtime.go.gc.pause_cpu",
		"process.runtime.go.goroutines",
		"rachibot.requests",
		"rachibot.request.duration",
		"gen_ai.client.operation.duration",
		"gen_ai.client.token.usage",
		"rachibot.adaptive.sheds",
	} {
		if !names[want] {
			t.Fatalf("missing metric %q; got %v", want, names)
		}
	}
}
