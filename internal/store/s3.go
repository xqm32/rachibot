package store

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"time"

	"github.com/aws/aws-sdk-go-v2/aws"
	"github.com/aws/aws-sdk-go-v2/credentials"
	"github.com/aws/aws-sdk-go-v2/service/s3"
	s3types "github.com/aws/aws-sdk-go-v2/service/s3/types"
	"github.com/xqm32/rachibot/internal/config"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

var s3Tracer = otel.Tracer("rachibot/store/s3")

// ErrS3NotConfigured is returned when S3 operations are invoked without bucket/credentials.
var ErrS3NotConfigured = model.ErrServiceUnavailable("s3 storage is not configured")

// S3Store implements ObjectStore using the official AWS SDK v2 for Go.
type S3Store struct {
	bucket    string
	client    *s3.Client
	presigner *s3.PresignClient
}

var _ ObjectStore = (*S3Store)(nil)

// NewS3Store constructs an S3Store from cfg. If cfg is unconfigured, operations return ErrS3NotConfigured.
func NewS3Store(cfg config.S3Config) *S3Store {
	return NewS3StoreWithHTTPClient(cfg, nil)
}

// NewS3StoreWithHTTPClient constructs an S3Store reusing httpClient when provided.
func NewS3StoreWithHTTPClient(cfg config.S3Config, httpClient *http.Client) *S3Store {
	if !cfg.Configured() {
		return &S3Store{}
	}
	region := cfg.Region
	if region == "" {
		region = "auto"
	}
	awsCfg := aws.Config{
		Region:      region,
		Credentials: credentials.NewStaticCredentialsProvider(cfg.AccessKeyID, cfg.SecretAccessKey, ""),
	}
	if httpClient != nil {
		awsCfg.HTTPClient = httpClient
	}
	client := s3.NewFromConfig(awsCfg, func(o *s3.Options) {
		if cfg.Endpoint != "" {
			o.BaseEndpoint = aws.String(cfg.Endpoint)
			o.UsePathStyle = true
		}
	})
	return &S3Store{
		bucket:    cfg.Bucket,
		client:    client,
		presigner: s3.NewPresignClient(client),
	}
}

func (s *S3Store) ready() error {
	if s == nil || s.client == nil || s.bucket == "" {
		return ErrS3NotConfigured
	}
	return nil
}

// List returns object metadata for all keys matching prefix.
func (s *S3Store) List(ctx context.Context, prefix string) (out []ObjectInfo, err error) {
	if err := s.ready(); err != nil {
		return nil, err
	}
	ctx, span := s3Tracer.Start(ctx, "s3 ListObjectsV2",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("aws.s3.bucket", s.bucket),
			attribute.String("aws.s3.prefix", prefix),
		),
	)
	truncated := false
	defer func() {
		if err == nil {
			span.SetAttributes(
				attribute.Int("aws.s3.object_count", len(out)),
				attribute.Bool("aws.s3.truncated", truncated),
			)
		}
		telemetry.EndSpan(span, err)
	}()

	paginator := s3.NewListObjectsV2Paginator(s.client, &s3.ListObjectsV2Input{
		Bucket: aws.String(s.bucket),
		Prefix: aws.String(prefix),
	})
	for paginator.HasMorePages() && len(out) < maxListObjects {
		page, err := paginator.NextPage(ctx)
		if err != nil {
			return nil, err
		}
		for i, obj := range page.Contents {
			var lm time.Time
			if obj.LastModified != nil {
				lm = *obj.LastModified
			}
			var size int64
			if obj.Size != nil {
				size = *obj.Size
			}
			out = append(out, ObjectInfo{
				Key:          aws.ToString(obj.Key),
				LastModified: lm,
				Size:         size,
			})
			if len(out) >= maxListObjects {
				if i+1 < len(page.Contents) || paginator.HasMorePages() {
					truncated = true
				}
				break
			}
		}
	}
	if truncated {
		slog.WarnContext(ctx, "s3 list truncated at max object limit",
			"bucket", s.bucket,
			"prefix", prefix,
			"limit", maxListObjects,
		)
	}
	return out, nil
}

const (
	maxListObjects = 1000
	maxS3JSONBytes = 16 << 20 // 16 MiB
)

// Exists reports whether key is stored in the bucket without downloading its body.
func (s *S3Store) Exists(ctx context.Context, key string) (exists bool, err error) {
	if err := s.ready(); err != nil {
		return false, err
	}
	ctx, span := s3Tracer.Start(ctx, "s3 HeadObject",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("aws.s3.bucket", s.bucket),
			attribute.String("aws.s3.key", key),
		),
	)
	defer func() {
		span.SetAttributes(attribute.Bool("aws.s3.exists", exists))
		telemetry.EndSpan(span, err)
	}()

	_, headErr := s.client.HeadObject(ctx, &s3.HeadObjectInput{
		Bucket: aws.String(s.bucket),
		Key:    aws.String(key),
	})
	if headErr == nil {
		return true, nil
	}
	if _, ok := errors.AsType[*s3types.NotFound](headErr); ok {
		return false, nil
	}
	if statusErr, ok := errors.AsType[interface {
		error
		HTTPStatusCode() int
	}](headErr); ok && statusErr.HTTPStatusCode() == http.StatusNotFound {
		return false, nil
	}
	return false, headErr
}

// GetJSON fetches the JSON object at key and decodes it into dst.
func (s *S3Store) GetJSON(ctx context.Context, key string, dst any) (err error) {
	if err := s.ready(); err != nil {
		return err
	}
	ctx, span := s3Tracer.Start(ctx, "s3 GetObject",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("aws.s3.bucket", s.bucket),
			attribute.String("aws.s3.key", key),
		),
	)
	defer func() { telemetry.EndSpan(span, err) }()

	resp, err := s.client.GetObject(ctx, &s3.GetObjectInput{
		Bucket: aws.String(s.bucket),
		Key:    aws.String(key),
	})
	if err != nil {
		return err
	}
	defer func() {
		model.DrainBody(resp.Body)
		_ = resp.Body.Close()
	}()
	lr := &io.LimitedReader{R: resp.Body, N: maxS3JSONBytes + 1}
	decErr := json.NewDecoder(lr).Decode(dst)
	if lr.N == 0 {
		return model.WrapDomainError(
			model.ErrUnprocessable,
			fmt.Sprintf("s3 object %q exceeds %d-byte JSON limit", key, maxS3JSONBytes),
			decErr,
		)
	}
	return decErr
}

// Put uploads data to key with an optional contentType.
func (s *S3Store) Put(ctx context.Context, key string, data []byte, contentType string) error {
	if err := s.ready(); err != nil {
		return err
	}
	ctx, span := s3Tracer.Start(ctx, "s3 PutObject",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("aws.s3.bucket", s.bucket),
			attribute.String("aws.s3.key", key),
			attribute.Int("aws.s3.content_length", len(data)),
			attribute.String("aws.s3.content_type", contentType),
		),
	)
	input := &s3.PutObjectInput{
		Bucket: aws.String(s.bucket),
		Key:    aws.String(key),
		Body:   bytes.NewReader(data),
	}
	if contentType != "" {
		input.ContentType = aws.String(contentType)
	}
	_, err := s.client.PutObject(ctx, input)
	telemetry.EndSpan(span, err)
	return err
}

// PresignGet generates a presigned GET URL for key valid for expiry.
func (s *S3Store) PresignGet(ctx context.Context, key string, expiry time.Duration) (string, error) {
	if err := s.ready(); err != nil {
		return "", err
	}
	if expiry <= 0 {
		expiry = time.Hour
	}
	ctx, span := s3Tracer.Start(ctx, "s3 PresignGetObject",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("aws.s3.bucket", s.bucket),
			attribute.String("aws.s3.key", key),
		),
	)
	req, err := s.presigner.PresignGetObject(ctx, &s3.GetObjectInput{
		Bucket: aws.String(s.bucket),
		Key:    aws.String(key),
	}, s3.WithPresignExpires(expiry))
	telemetry.EndSpan(span, err)
	if err != nil {
		return "", err
	}
	return req.URL, nil
}
