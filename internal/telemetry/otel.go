package telemetry

import (
	"cmp"
	"context"
	"errors"
	"log/slog"
	"net/http"
	"os"
	"strings"

	"github.com/xqm32/rachibot/internal/model"
	"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracehttp"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/sdk/resource"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	semconv "go.opentelemetry.io/otel/semconv/v1.37.0"
	"go.opentelemetry.io/otel/trace"
)

func tracesEnabled() bool {
	if strings.EqualFold(strings.TrimSpace(os.Getenv("OTEL_TRACES_EXPORTER")), "none") {
		return false
	}
	return os.Getenv("OTEL_EXPORTER_OTLP_ENDPOINT") != "" || os.Getenv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") != ""
}

// SetupOTel configures W3C trace context propagation, structured OTel SDK error logging,
// and, when OTLP endpoints are configured and OTEL_SDK_DISABLED is not true, initializes
// bounded OTLP/HTTP trace and metric exporters.
func SetupOTel(ctx context.Context, serviceName string) (func(context.Context) error, error) {
	otel.SetTextMapPropagator(propagation.NewCompositeTextMapPropagator(
		propagation.TraceContext{},
		propagation.Baggage{},
	))
	otel.SetErrorHandler(otel.ErrorHandlerFunc(func(err error) {
		if err != nil {
			slog.Warn("otel sdk error", "err", err)
		}
	}))

	if strings.EqualFold(strings.TrimSpace(os.Getenv("OTEL_SDK_DISABLED")), "true") {
		return func(context.Context) error { return nil }, nil
	}

	traceEnabled := tracesEnabled()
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
			sdktrace.WithRawSpanLimits(sdktrace.SpanLimits{
				AttributeValueLengthLimit: 512,
				AttributeCountLimit:       32,
				EventCountLimit:           32,
				LinkCountLimit:            16,
			}),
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

// ErrorType returns the canonical low-cardinality OTel `error.type` string for err.
func ErrorType(err error) string {
	if err == nil {
		return ""
	}
	return errorTypeName(model.ClassifyError(err).Kind)
}

func errorTypeName(kind model.ErrorKind) string {
	switch kind {
	case model.ErrorKindInvalidInput:
		return "invalid_input"
	case model.ErrorKindNotFound:
		return "not_found"
	case model.ErrorKindForbidden:
		return "forbidden"
	case model.ErrorKindUnprocessable:
		return "unprocessable"
	case model.ErrorKindRateLimited:
		return "rate_limited"
	case model.ErrorKindUnavailable:
		return "unavailable"
	default:
		return "internal"
	}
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

// EndServerSpan records `error.type` on err per OTel server span semantic conventions,
// marking the span status as Error only for server-side (!IsClient) failures before ending it.
func EndServerSpan(span trace.Span, err error) {
	if span == nil {
		return
	}
	if err != nil {
		spec := model.ClassifyError(err)
		span.SetAttributes(attribute.String("error.type", errorTypeName(spec.Kind)))
		if !spec.IsClient {
			RecordSpanError(span, err)
		}
	}
	span.End()
}

type idleConnCloser interface {
	CloseIdleConnections()
}

type instrumentedTransport struct {
	rt     http.RoundTripper
	closer idleConnCloser
}

func (t instrumentedTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	return t.rt.RoundTrip(req)
}

func (t instrumentedTransport) CloseIdleConnections() {
	if t.closer != nil {
		t.closer.CloseIdleConnections()
	}
}

// WrapTransport wraps base with OpenTelemetry HTTP client instrumentation using low-cardinality
// `HTTP <METHOD> <HOST>` span names while skipping Telegram Bot API requests whose URLs carry tokens,
// and forwards CloseIdleConnections to the underlying transport.
func WrapTransport(base http.RoundTripper) http.RoundTripper {
	if base == nil {
		base = http.DefaultTransport
	}
	closer, _ := base.(idleConnCloser)
	rt := otelhttp.NewTransport(
		base,
		otelhttp.WithFilter(func(r *http.Request) bool {
			return r != nil && r.URL != nil && r.URL.Host != "api.telegram.org"
		}),
		otelhttp.WithSpanNameFormatter(func(_ string, r *http.Request) string {
			if r == nil {
				return "HTTP"
			}
			if r.URL == nil || r.URL.Host == "" {
				if r.Method != "" {
					return "HTTP " + r.Method
				}
				return "HTTP"
			}
			return "HTTP " + r.Method + " " + r.URL.Host
		}),
	)
	return instrumentedTransport{rt: rt, closer: closer}
}
