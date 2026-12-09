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
func (s *RedisStore) MGet(ctx context.Context, keys ...ScalarKey) ([]string, []bool, error) {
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
	rawKeys := make([]string, len(keys))
	for i, k := range keys {
		rawKeys[i] = string(k)
	}
	raw, err := s.client.MGet(ctx, rawKeys...).Result()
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
func (s *RedisStore) AppendCappedList(ctx context.Context, key ListKey, maxLen int64, ttl time.Duration, values ...string) error {
	if len(values) == 0 {
		return nil
	}
	ctx, span := startRedisSpan(ctx, "PIPELINE APPEND_CAPPED_LIST", string(key), attribute.Int("redis.count", len(values)))
	args := make([]any, len(values))
	for i, v := range values {
		args[i] = v
	}
	_, err := s.client.Pipelined(ctx, func(pipe redis.Pipeliner) error {
		pipe.RPush(ctx, string(key), args...)
		if maxLen > 0 {
			pipe.LTrim(ctx, string(key), -maxLen, -1)
		}
		if ttl > 0 {
			pipe.Expire(ctx, string(key), ttl)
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

// Get retrieves key from Redis, returning ("", false, nil) on redis.Nil.
func (s *RedisStore) Get(ctx context.Context, key ScalarKey) (string, bool, error) {
	ctx, span := startRedisSpan(ctx, "GET", string(key))
	val, err := s.client.Get(ctx, string(key)).Result()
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
func (s *RedisStore) Set(ctx context.Context, key ScalarKey, value string) error {
	ctx, span := startRedisSpan(ctx, "SET", string(key))
	err := s.client.Set(ctx, string(key), value, 0).Err()
	telemetry.EndSpan(span, err)
	return err
}

// SetEX stores key with value and expiration ttl.
func (s *RedisStore) SetEX(ctx context.Context, key ScalarKey, value string, ttl time.Duration) error {
	ctx, span := startRedisSpan(ctx, "SETEX", string(key))
	err := s.client.Set(ctx, string(key), value, ttl).Err()
	telemetry.EndSpan(span, err)
	return err
}

// Expire sets a time-to-live duration on key.
func (s *RedisStore) Expire(ctx context.Context, key RedisKey, ttl time.Duration) error {
	if key == nil {
		return nil
	}
	rawKey := key.String()
	ctx, span := startRedisSpan(ctx, "EXPIRE", rawKey)
	err := s.client.Expire(ctx, rawKey, ttl).Err()
	telemetry.EndSpan(span, err)
	return err
}

// UpdateScalar performs a linearizable read-modify-write on key using Redis WATCH/MULTI/EXEC
// with bounded optimistic retries on concurrent modification.
func (s *RedisStore) UpdateScalar(
	ctx context.Context,
	key ScalarKey,
	ttl time.Duration,
	fn func(cur string, exists bool) (next string, write bool, err error),
) error {
	const maxCASAttempts = 5
	ctx, span := startRedisSpan(ctx, "CAS_UPDATE", string(key))
	rawKey := string(key)
	var err error
	for attempt := range maxCASAttempts {
		if ctx.Err() != nil {
			err = ctx.Err()
			break
		}
		err = s.client.Watch(ctx, func(tx *redis.Tx) error {
			val, getErr := tx.Get(ctx, rawKey).Result()
			exists := true
			if errors.Is(getErr, redis.Nil) {
				exists = false
				val = ""
			} else if getErr != nil {
				return getErr
			}
			next, write, fnErr := fn(val, exists)
			if fnErr != nil {
				return fnErr
			}
			if !write {
				return nil
			}
			_, pipeErr := tx.TxPipelined(ctx, func(pipe redis.Pipeliner) error {
				pipe.Set(ctx, rawKey, next, ttl)
				return nil
			})
			return pipeErr
		}, rawKey)
		if err == nil {
			span.SetAttributes(attribute.Int("redis.cas_attempts", attempt+1))
			telemetry.EndSpan(span, nil)
			return nil
		}
		if !errors.Is(err, redis.TxFailedErr) {
			telemetry.EndSpan(span, err)
			return err
		}
	}
	if errors.Is(err, redis.TxFailedErr) {
		err = fmt.Errorf("redis cas conflict on %s: %w", rawKey, ErrCASConflict)
	}
	telemetry.EndSpan(span, err)
	return err
}

// Del removes key and returns the number of keys deleted.
func (s *RedisStore) Del(ctx context.Context, key RedisKey) (int64, error) {
	if key == nil {
		return 0, nil
	}
	rawKey := key.String()
	ctx, span := startRedisSpan(ctx, "DEL", rawKey)
	n, err := s.client.Del(ctx, rawKey).Result()
	telemetry.EndSpan(span, err)
	return n, err
}

// LRange returns elements in the list at key from start to stop inclusive.
func (s *RedisStore) LRange(ctx context.Context, key ListKey, start, stop int64) ([]string, error) {
	ctx, span := startRedisSpan(ctx, "LRANGE", string(key))
	out, err := s.client.LRange(ctx, string(key), start, stop).Result()
	if err == nil {
		span.SetAttributes(attribute.Int("redis.count", len(out)))
	}
	telemetry.EndSpan(span, err)
	return out, err
}

// HGet retrieves field from hash key, returning ("", false, nil) on redis.Nil.
func (s *RedisStore) HGet(ctx context.Context, key HashKey, field string) (string, bool, error) {
	ctx, span := startRedisSpan(ctx, "HGET", string(key), attribute.String("redis.field", field))
	val, err := s.client.HGet(ctx, string(key), field).Result()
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
func (s *RedisStore) HSet(ctx context.Context, key HashKey, field, value string) (int64, error) {
	ctx, span := startRedisSpan(ctx, "HSET", string(key), attribute.String("redis.field", field))
	n, err := s.client.HSet(ctx, string(key), field, value).Result()
	telemetry.EndSpan(span, err)
	return n, err
}

// HGetAll returns all fields and values stored in hash key.
func (s *RedisStore) HGetAll(ctx context.Context, key HashKey) (map[string]string, error) {
	ctx, span := startRedisSpan(ctx, "HGETALL", string(key))
	out, err := s.client.HGetAll(ctx, string(key)).Result()
	if err == nil {
		span.SetAttributes(attribute.Int("redis.count", len(out)))
	}
	telemetry.EndSpan(span, err)
	return out, err
}
