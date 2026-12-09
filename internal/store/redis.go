package store

import (
	"context"
	"errors"
	"fmt"
	"net/url"
	"strings"
	"time"

	"github.com/redis/go-redis/v9"
	"github.com/xqm32/rachibot/internal/telemetry"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/trace"
)

var redisTracer = otel.Tracer("rachibot/store/redis")

func startRedisSpan(ctx context.Context, op, key string, extra ...attribute.KeyValue) (context.Context, trace.Span) {
	attrs := make([]attribute.KeyValue, 0, 3+len(extra))
	attrs = append(attrs,
		attribute.String("db.system.name", "redis"),
		attribute.String("db.operation.name", op),
		attribute.String("redis.key", key),
	)
	attrs = append(attrs, extra...)
	return redisTracer.Start(ctx, "redis "+op,
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(attrs...),
	)
}

// RedisStore implements KVStore using the official go-redis/v9 client.
type RedisStore struct {
	client *redis.Client
}

var _ KVStore = (*RedisStore)(nil)

// NewRedisStore parses rawURL and initializes a RedisStore with bounded timeouts and pool defaults.
func NewRedisStore(rawURL string) (*RedisStore, error) {
	opts, err := parseRedisOptions(rawURL)
	if err != nil {
		return nil, err
	}
	if opts.DialTimeout == 0 {
		opts.DialTimeout = 5 * time.Second
	}
	if opts.ReadTimeout == 0 {
		opts.ReadTimeout = 3 * time.Second
	}
	if opts.WriteTimeout == 0 {
		opts.WriteTimeout = 3 * time.Second
	}
	if opts.PoolSize == 0 {
		opts.PoolSize = 16
	}
	if opts.MinIdleConns == 0 {
		opts.MinIdleConns = 1
	}
	if opts.ConnMaxIdleTime == 0 {
		opts.ConnMaxIdleTime = 2 * time.Minute
	}
	return &RedisStore{client: redis.NewClient(opts)}, nil
}

func parseRedisOptions(rawURL string) (*redis.Options, error) {
	var family string
	parsedURL := rawURL
	if u, err := url.Parse(rawURL); err == nil && u.RawQuery != "" {
		q := u.Query()
		if q.Has("family") {
			family = strings.TrimSpace(q.Get("family"))
			q.Del("family")
			u.RawQuery = q.Encode()
			parsedURL = u.String()
		}
	}

	opts, err := redis.ParseURL(parsedURL)
	if err != nil {
		return nil, err
	}
	switch family {
	case "", "0":
		// Default "tcp" uses Go dual-stack dialing (IPv4 + IPv6).
	case "4":
		if opts.Network == "" || opts.Network == "tcp" {
			opts.Network = "tcp4"
		}
	case "6":
		if opts.Network == "" || opts.Network == "tcp" {
			opts.Network = "tcp6"
		}
	default:
		return nil, fmt.Errorf("redis: invalid family %q", family)
	}
	return opts, nil
}

// Ping checks Redis connectivity for readiness probes.
func (s *RedisStore) Ping(ctx context.Context) error {
	ctx, span := redisTracer.Start(ctx, "redis PING",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("db.system.name", "redis"),
			attribute.String("db.operation.name", "PING"),
		),
	)
	err := s.client.Ping(ctx).Err()
	telemetry.EndSpan(span, err)
	return err
}

// MGet retrieves multiple keys in a single round trip.
func (s *RedisStore) MGet(ctx context.Context, keys ...string) ([]string, []bool, error) {
	if len(keys) == 0 {
		return nil, nil, nil
	}
	ctx, span := redisTracer.Start(ctx, "redis MGET",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("db.system.name", "redis"),
			attribute.String("db.operation.name", "MGET"),
			attribute.Int("redis.count", len(keys)),
		),
	)
	raw, err := s.client.MGet(ctx, keys...).Result()
	telemetry.EndSpan(span, err)
	if err != nil {
		return nil, nil, err
	}
	vals := make([]string, len(keys))
	found := make([]bool, len(keys))
	for i := 0; i < len(keys) && i < len(raw); i++ {
		if raw[i] != nil {
			vals[i] = fmt.Sprint(raw[i])
			found[i] = true
		}
	}
	return vals, found, nil
}

// AppendCappedList atomically pipelines RPUSH, LTRIM (to -maxLen..-1), and optional EXPIRE in 1 RTT.
func (s *RedisStore) AppendCappedList(ctx context.Context, key string, maxLen int64, ttl time.Duration, values ...string) error {
	if len(values) == 0 {
		return nil
	}
	ctx, span := startRedisSpan(ctx, "PIPELINE APPEND_CAPPED_LIST", key, attribute.Int("redis.count", len(values)))
	args := make([]any, len(values))
	for i, v := range values {
		args[i] = v
	}
	_, err := s.client.Pipelined(ctx, func(pipe redis.Pipeliner) error {
		pipe.RPush(ctx, key, args...)
		if maxLen > 0 {
			pipe.LTrim(ctx, key, -maxLen, -1)
		}
		if ttl > 0 {
			pipe.Expire(ctx, key, ttl)
		}
		return nil
	})
	telemetry.EndSpan(span, err)
	return err
}

// Close closes the underlying Redis client connection pool.
func (s *RedisStore) Close() error {
	return s.client.Close()
}

// Exists reports whether key exists in Redis.
func (s *RedisStore) Exists(ctx context.Context, key string) (bool, error) {
	ctx, span := startRedisSpan(ctx, "EXISTS", key)
	n, err := s.client.Exists(ctx, key).Result()
	if err == nil {
		span.SetAttributes(attribute.Bool("redis.hit", n > 0))
	}
	telemetry.EndSpan(span, err)
	return n > 0, err
}

// Get retrieves key from Redis, returning ("", false, nil) on redis.Nil.
func (s *RedisStore) Get(ctx context.Context, key string) (string, bool, error) {
	ctx, span := startRedisSpan(ctx, "GET", key)
	val, err := s.client.Get(ctx, key).Result()
	if errors.Is(err, redis.Nil) {
		span.SetAttributes(attribute.Bool("redis.hit", false))
		telemetry.EndSpan(span, nil)
		return "", false, nil
	}
	if err != nil {
		telemetry.EndSpan(span, err)
		return "", false, err
	}
	span.SetAttributes(attribute.Bool("redis.hit", true))
	telemetry.EndSpan(span, nil)
	return val, true, nil
}

// Set stores key with value and no expiration.
func (s *RedisStore) Set(ctx context.Context, key, value string) error {
	ctx, span := startRedisSpan(ctx, "SET", key)
	err := s.client.Set(ctx, key, value, 0).Err()
	telemetry.EndSpan(span, err)
	return err
}

// SetEX stores key with value and expiration ttl.
func (s *RedisStore) SetEX(ctx context.Context, key, value string, ttl time.Duration) error {
	ctx, span := startRedisSpan(ctx, "SETEX", key)
	err := s.client.Set(ctx, key, value, ttl).Err()
	telemetry.EndSpan(span, err)
	return err
}

// Expire sets a timeout ttl on key.
func (s *RedisStore) Expire(ctx context.Context, key string, ttl time.Duration) error {
	ctx, span := startRedisSpan(ctx, "EXPIRE", key)
	err := s.client.Expire(ctx, key, ttl).Err()
	telemetry.EndSpan(span, err)
	return err
}

// Del removes key and returns the number of keys deleted.
func (s *RedisStore) Del(ctx context.Context, key string) (int64, error) {
	ctx, span := startRedisSpan(ctx, "DEL", key)
	n, err := s.client.Del(ctx, key).Result()
	telemetry.EndSpan(span, err)
	return n, err
}

// RPush appends values to the tail of the list at key.
func (s *RedisStore) RPush(ctx context.Context, key string, values ...string) error {
	if len(values) == 0 {
		return nil
	}
	ctx, span := startRedisSpan(ctx, "RPUSH", key, attribute.Int("redis.count", len(values)))
	args := make([]any, len(values))
	for i, v := range values {
		args[i] = v
	}
	err := s.client.RPush(ctx, key, args...).Err()
	telemetry.EndSpan(span, err)
	return err
}

// LRange returns elements in the list at key from start to stop inclusive.
func (s *RedisStore) LRange(ctx context.Context, key string, start, stop int64) ([]string, error) {
	ctx, span := startRedisSpan(ctx, "LRANGE", key)
	out, err := s.client.LRange(ctx, key, start, stop).Result()
	if err == nil {
		span.SetAttributes(attribute.Int("redis.count", len(out)))
	}
	telemetry.EndSpan(span, err)
	return out, err
}

// LTrim trims the list at key to elements between start and stop inclusive.
func (s *RedisStore) LTrim(ctx context.Context, key string, start, stop int64) error {
	ctx, span := startRedisSpan(ctx, "LTRIM", key)
	err := s.client.LTrim(ctx, key, start, stop).Err()
	telemetry.EndSpan(span, err)
	return err
}

// HGet retrieves field from hash key, returning ("", false, nil) on redis.Nil.
func (s *RedisStore) HGet(ctx context.Context, key, field string) (string, bool, error) {
	ctx, span := startRedisSpan(ctx, "HGET", key, attribute.String("redis.field", field))
	val, err := s.client.HGet(ctx, key, field).Result()
	if errors.Is(err, redis.Nil) {
		span.SetAttributes(attribute.Bool("redis.hit", false))
		telemetry.EndSpan(span, nil)
		return "", false, nil
	}
	if err != nil {
		telemetry.EndSpan(span, err)
		return "", false, err
	}
	span.SetAttributes(attribute.Bool("redis.hit", true))
	telemetry.EndSpan(span, nil)
	return val, true, nil
}

// HSet sets field to value in hash key and returns the number of fields added.
func (s *RedisStore) HSet(ctx context.Context, key, field, value string) (int64, error) {
	ctx, span := startRedisSpan(ctx, "HSET", key, attribute.String("redis.field", field))
	n, err := s.client.HSet(ctx, key, field, value).Result()
	telemetry.EndSpan(span, err)
	return n, err
}

// HGetAll returns all fields and values stored in hash key.
func (s *RedisStore) HGetAll(ctx context.Context, key string) (map[string]string, error) {
	ctx, span := startRedisSpan(ctx, "HGETALL", key)
	out, err := s.client.HGetAll(ctx, key).Result()
	if err == nil {
		span.SetAttributes(attribute.Int("redis.count", len(out)))
	}
	telemetry.EndSpan(span, err)
	return out, err
}
