package telemetry

import (
	"cmp"
	"context"
	"errors"
	"log/slog"
	"net/http"
	"os"
	"strings"

	"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracehttp"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/sdk/resource"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	semconv "go.opentelemetry.io/otel/semconv/v1.37.0"
	"go.opentelemetry.io/otel/trace"
)

// SetupOTel configures W3C trace context propagation and, when OTLP endpoints are
// configured and OTEL_SDK_DISABLED is not true, initializes OTLP/HTTP trace and metric exporters.
func SetupOTel(ctx context.Context, serviceName string) (func(context.Context) error, error) {
	otel.SetTextMapPropagator(propagation.NewCompositeTextMapPropagator(
		propagation.TraceContext{},
		propagation.Baggage{},
	))

	if strings.EqualFold(os.Getenv("OTEL_SDK_DISABLED"), "true") {
		return func(context.Context) error { return nil }, nil
	}

	traceEnabled := os.Getenv("OTEL_EXPORTER_OTLP_ENDPOINT") != "" || os.Getenv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") != ""
	metEnabled := metricsEnabled()
	if !traceEnabled && !metEnabled {
		return func(context.Context) error { return nil }, nil
	}

	if proto := cmp.Or(os.Getenv("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL"), os.Getenv("OTEL_EXPORTER_OTLP_PROTOCOL")); strings.EqualFold(proto, "grpc") {
		slog.WarnContext(ctx, "otlp grpc protocol is not enabled; using http/protobuf exporter", "protocol", proto)
	}

	res, err := resource.New(ctx,
		resource.WithFromEnv(),
		resource.WithTelemetrySDK(),
		resource.WithHost(),
		resource.WithAttributes(semconv.ServiceName(cmp.Or(os.Getenv("OTEL_SERVICE_NAME"), serviceName))),
	)
	if err != nil {
		return nil, err
	}

	var shutdowns []func(context.Context) error
	if traceEnabled {
		exp, err := otlptracehttp.New(ctx)
		if err != nil {
			return nil, err
		}
		tp := sdktrace.NewTracerProvider(
			sdktrace.WithBatcher(exp,
				sdktrace.WithMaxQueueSize(512),
				sdktrace.WithMaxExportBatchSize(128),
			),
			sdktrace.WithResource(res),
		)
		otel.SetTracerProvider(tp)
		shutdowns = append(shutdowns, tp.Shutdown)
	}

	if metEnabled {
		mpShutdown, err := setupMetrics(ctx, res)
		if err != nil {
			for _, fn := range shutdowns {
				_ = fn(ctx)
			}
			return nil, err
		}
		if mpShutdown != nil {
			shutdowns = append(shutdowns, mpShutdown)
		}
	}

	return func(shutCtx context.Context) error {
		var errs []error
		for _, fn := range shutdowns {
			if err := fn(shutCtx); err != nil {
				errs = append(errs, err)
			}
		}
		return errors.Join(errs...)
	}, nil
}

// RecordSpanError records err on span if non-nil and marks the span status as Error without ending it.
func RecordSpanError(span trace.Span, err error) {
	if span == nil || err == nil {
		return
	}
	span.RecordError(err)
	span.SetStatus(codes.Error, err.Error())
}

// EndSpan records err on span if non-nil, marks the span status as Error, and ends it.
func EndSpan(span trace.Span, err error) {
	if span == nil {
		return
	}
	RecordSpanError(span, err)
	span.End()
}

// WrapTransport wraps base with OpenTelemetry HTTP client instrumentation while
// skipping Telegram Bot API requests whose URLs carry the bot token.
func WrapTransport(base http.RoundTripper) http.RoundTripper {
	if base == nil {
		base = http.DefaultTransport
	}
	return otelhttp.NewTransport(base, otelhttp.WithFilter(func(r *http.Request) bool {
		return r != nil && r.URL != nil && r.URL.Host != "api.telegram.org"
	}))
}
