package store

import (
	"context"
	"errors"
	"fmt"
	"math/rand/v2"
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

func redisKeyPrefix(key string) string {
	if strings.HasPrefix(key, "rb:v2:") {
		rest := key[len("rb:v2:"):]
		if domain, _, ok := strings.Cut(rest, ":"); ok {
			return "rb:v2:" + domain
		}
		return key
	}
	prefix, rest, ok := strings.Cut(key, ":")
	if !ok {
		return key
	}
	if prefix == "key" && len(rest) > 0 && (rest[0] == '/' || rest[0] == '#') {
		return key[:len("key:")+1]
	}
	return prefix
}

func startRedisSpan(ctx context.Context, op, key string, extra ...attribute.KeyValue) (context.Context, trace.Span) {
	ctx, span := redisTracer.Start(ctx, "redis "+op, trace.WithSpanKind(trace.SpanKindClient))
	if span.IsRecording() {
		attrs := make([]attribute.KeyValue, 0, 3+len(extra))
		attrs = append(attrs,
			attribute.String("db.system.name", "redis"),
			attribute.String("db.operation.name", op),
			attribute.String("redis.key_prefix", redisKeyPrefix(key)),
		)
		attrs = append(attrs, extra...)
		span.SetAttributes(attrs...)
	}
	return ctx, span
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
		rawKeys[i] = k.String()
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
	ctx, span := startRedisSpan(ctx, "PIPELINE APPEND_CAPPED_LIST", key.String(), attribute.Int("redis.count", len(values)))
	_, err := s.client.TxPipelined(ctx, func(pipe redis.Pipeliner) error {
		appendCappedListPipe(ctx, pipe, key.String(), maxLen, ttl, values)
		return nil
	})
	telemetry.EndSpan(span, err)
	return err
}

// ReplaceCappedList atomically replaces key with values (DEL + RPUSH + LTRIM + optional EXPIRE) in 1 RTT.
func (s *RedisStore) ReplaceCappedList(ctx context.Context, key ListKey, maxLen int64, ttl time.Duration, values ...string) error {
	rawKey := key.String()
	ctx, span := startRedisSpan(ctx, "PIPELINE REPLACE_CAPPED_LIST", rawKey, attribute.Int("redis.count", len(values)))
	_, err := s.client.TxPipelined(ctx, func(pipe redis.Pipeliner) error {
		pipe.Del(ctx, rawKey)
		if len(values) > 0 {
			appendCappedListPipe(ctx, pipe, rawKey, maxLen, ttl, values)
		}
		return nil
	})
	telemetry.EndSpan(span, err)
	return err
}

func appendCappedListPipe(ctx context.Context, pipe redis.Pipeliner, rawKey string, maxLen int64, ttl time.Duration, values []string) {
	args := make([]any, len(values))
	for i, v := range values {
		args[i] = v
	}
	pipe.RPush(ctx, rawKey, args...)
	if maxLen > 0 {
		pipe.LTrim(ctx, rawKey, -maxLen, -1)
	}
	if ttl > 0 {
		pipe.Expire(ctx, rawKey, ttl)
	}
}

// Close closes the underlying Redis client connection pool.
func (s *RedisStore) Close() error {
	return s.client.Close()
}

// Get retrieves key from Redis, returning ("", false, nil) on redis.Nil.
func (s *RedisStore) Get(ctx context.Context, key ScalarKey) (string, bool, error) {
	ctx, span := startRedisSpan(ctx, "GET", key.String())
	val, err := s.client.Get(ctx, key.String()).Result()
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
	ctx, span := startRedisSpan(ctx, "SET", key.String())
	err := s.client.Set(ctx, key.String(), value, 0).Err()
	telemetry.EndSpan(span, err)
	return err
}

// SetEX stores key with value and expiration ttl.
func (s *RedisStore) SetEX(ctx context.Context, key ScalarKey, value string, ttl time.Duration) error {
	ctx, span := startRedisSpan(ctx, "SETEX", key.String())
	err := s.client.Set(ctx, key.String(), value, ttl).Err()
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
// with bounded optimistic retries and decorrelated jitter backoff on concurrent modification.
func (s *RedisStore) UpdateScalar(
	ctx context.Context,
	key ScalarKey,
	ttl time.Duration,
	fn func(cur string, exists bool) (next string, op ScalarOp, err error),
) error {
	const (
		maxCASAttempts = 8
		baseCASBackoff = 5 * time.Millisecond
		maxCASBackoff  = 50 * time.Millisecond
	)
	ctx, span := startRedisSpan(ctx, "CAS_UPDATE", key.String())
	rawKey := key.String()
	var err error
	delay := baseCASBackoff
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
			next, op, fnErr := fn(val, exists)
			if fnErr != nil {
				return fnErr
			}
			switch op {
			case OpKeep:
				return nil
			case OpWrite:
				_, pipeErr := tx.TxPipelined(ctx, func(pipe redis.Pipeliner) error {
					pipe.Set(ctx, rawKey, next, ttl)
					return nil
				})
				return pipeErr
			case OpDelete:
				_, pipeErr := tx.TxPipelined(ctx, func(pipe redis.Pipeliner) error {
					pipe.Del(ctx, rawKey)
					return nil
				})
				return pipeErr
			default:
				return fmt.Errorf("store: invalid scalar op %d", op)
			}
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
		if attempt < maxCASAttempts-1 {
			delay = nextCASJitterDelay(baseCASBackoff, maxCASBackoff, delay)
			t := time.NewTimer(delay)
			select {
			case <-ctx.Done():
				t.Stop()
				err = ctx.Err()
				telemetry.EndSpan(span, err)
				return err
			case <-t.C:
			}
		}
	}
	if errors.Is(err, redis.TxFailedErr) {
		err = fmt.Errorf("redis cas conflict on %s: %w", rawKey, ErrCASConflict)
	}
	telemetry.EndSpan(span, err)
	return err
}

func nextCASJitterDelay(baseDelay, maxDelay, prev time.Duration) time.Duration {
	hi := min(prev*3, maxDelay)
	span := hi - baseDelay
	if span <= 0 {
		return baseDelay
	}
	//nolint:gosec // Non-cryptographic jitter for optimistic CAS contention avoidance.
	return baseDelay + rand.N(span)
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
	ctx, span := startRedisSpan(ctx, "LRANGE", key.String())
	out, err := s.client.LRange(ctx, key.String(), start, stop).Result()
	if err == nil {
		span.SetAttributes(attribute.Int("redis.count", len(out)))
	}
	telemetry.EndSpan(span, err)
	return out, err
}

// HGet retrieves field from hash key, returning ("", false, nil) on redis.Nil.
func (s *RedisStore) HGet(ctx context.Context, key HashKey, field string) (string, bool, error) {
	ctx, span := startRedisSpan(ctx, "HGET", key.String(), attribute.String("redis.field", field))
	val, err := s.client.HGet(ctx, key.String(), field).Result()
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
	ctx, span := startRedisSpan(ctx, "HSET", key.String(), attribute.String("redis.field", field))
	n, err := s.client.HSet(ctx, key.String(), field, value).Result()
	telemetry.EndSpan(span, err)
	return n, err
}

// HGetAll returns all fields and values stored in hash key.
func (s *RedisStore) HGetAll(ctx context.Context, key HashKey) (map[string]string, error) {
	ctx, span := startRedisSpan(ctx, "HGETALL", key.String())
	out, err := s.client.HGetAll(ctx, key.String()).Result()
	if err == nil {
		span.SetAttributes(attribute.Int("redis.count", len(out)))
	}
	telemetry.EndSpan(span, err)
	return out, err
}

// HDel removes fields from hash key and returns the number of deleted fields.
func (s *RedisStore) HDel(ctx context.Context, key HashKey, fields ...string) (int64, error) {
	if len(fields) == 0 {
		return 0, nil
	}
	ctx, span := startRedisSpan(ctx, "HDEL", key.String(), attribute.Int("redis.count", len(fields)))
	n, err := s.client.HDel(ctx, key.String(), fields...).Result()
	telemetry.EndSpan(span, err)
	return n, err
}

// HIncrBy atomically increments hash field by incr and returns the updated value.
func (s *RedisStore) HIncrBy(ctx context.Context, key HashKey, field string, incr int64) (int64, error) {
	ctx, span := startRedisSpan(ctx, "HINCRBY", key.String(), attribute.String("redis.field", field))
	n, err := s.client.HIncrBy(ctx, key.String(), field, incr).Result()
	telemetry.EndSpan(span, err)
	return n, err
}

// RecordUsage atomically updates the last usage JSON, cumulative counters, and TTL in one pipeline RTT.
func (s *RedisStore) RecordUsage(ctx context.Context, key HashKey, lastJSON string, inTok, outTok int64, ttl time.Duration) error {
	rawKey := key.String()
	ctx, span := startRedisSpan(ctx, "PIPELINE RECORD_USAGE", rawKey)
	_, err := s.client.TxPipelined(ctx, func(pipe redis.Pipeliner) error {
		pipe.HSet(ctx, rawKey, "last", lastJSON)
		pipe.HIncrBy(ctx, rawKey, "total_calls", 1)
		if inTok > 0 {
			pipe.HIncrBy(ctx, rawKey, "total_in", inTok)
		}
		if outTok > 0 {
			pipe.HIncrBy(ctx, rawKey, "total_out", outTok)
		}
		if ttl > 0 {
			pipe.Expire(ctx, rawKey, ttl)
		}
		return nil
	})
	telemetry.EndSpan(span, err)
	return err
}

// TTL returns the remaining time-to-live of key (or <= 0 if persistent/missing).
func (s *RedisStore) TTL(ctx context.Context, key RedisKey) (time.Duration, error) {
	if key == nil {
		return -2, nil
	}
	rawKey := key.String()
	ctx, span := startRedisSpan(ctx, "TTL", rawKey)
	ttl, err := s.client.TTL(ctx, rawKey).Result()
	telemetry.EndSpan(span, err)
	return ttl, err
}

const maxScanKeys = 100_000

// Scan iterates over keys matching pattern using non-blocking cursor pagination up to maxScanKeys.
func (s *RedisStore) Scan(ctx context.Context, match string, count int64) ([]string, error) {
	ctx, span := redisTracer.Start(ctx, "redis SCAN",
		trace.WithSpanKind(trace.SpanKindClient),
		trace.WithAttributes(
			attribute.String("db.system.name", "redis"),
			attribute.String("db.operation.name", "SCAN"),
		),
	)
	var keys []string
	var cursor uint64
	for {
		batch, nextCursor, err := s.client.Scan(ctx, cursor, match, count).Result()
		if err != nil {
			telemetry.EndSpan(span, err)
			return nil, err
		}
		if len(keys)+len(batch) > maxScanKeys {
			limitErr := fmt.Errorf("redis scan %q exceeded %d keys: %w", match, maxScanKeys, ErrScanLimitExceeded)
			telemetry.EndSpan(span, limitErr)
			return nil, limitErr
		}
		keys = append(keys, batch...)
		cursor = nextCursor
		if cursor == 0 {
			break
		}
	}
	span.SetAttributes(attribute.Int("redis.count", len(keys)))
	telemetry.EndSpan(span, nil)
	return keys, nil
}
