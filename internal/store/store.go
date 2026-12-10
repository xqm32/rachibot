// Package store defines storage ports and official Redis / S3 adapters.
package store

import (
	"context"
	"errors"
	"time"
)

// ErrCASConflict reports that an optimistic Redis WATCH/MULTI/EXEC update exceeded its retry budget.
var ErrCASConflict = errors.New("cas conflict")

// ObjectInfo describes an object returned from ObjectStore.List.
type ObjectInfo struct {
	Key          string
	LastModified time.Time
	Size         int64
}

// KVReader defines the read-only capability subset of KVStore.
type KVReader interface {
	Get(ctx context.Context, key ScalarKey) (string, bool, error)
	MGet(ctx context.Context, keys ...ScalarKey) ([]string, []bool, error)
	LRange(ctx context.Context, key ListKey, start, stop int64) ([]string, error)
	HGet(ctx context.Context, key HashKey, field string) (string, bool, error)
	HGetAll(ctx context.Context, key HashKey) (map[string]string, error)
}

// KVReadScanner extends KVReader with read-only key inspection (TTL and Scan),
// allowing dry-run migration passes to be statically incapable of mutating Redis.
type KVReadScanner interface {
	KVReader
	TTL(ctx context.Context, key RedisKey) (time.Duration, error)
	Scan(ctx context.Context, match string, count int64) ([]string, error)
}

// ScalarMutation is a sealed Sum Type representing the atomic outcome of a Redis CAS read-modify-write.
// Concrete variants are KeepScalar, SetScalar, and DeleteScalar.
type ScalarMutation interface {
	isScalarMutation()
}

// KeepScalar leaves the watched key untouched (no write performed).
type KeepScalar struct{}

func (KeepScalar) isScalarMutation() {}

// SetScalar writes Value to the watched key within the WATCH/MULTI/EXEC transaction.
type SetScalar struct {
	Value string
}

func (SetScalar) isScalarMutation() {}

// DeleteScalar removes the watched key atomically within the WATCH/MULTI/EXEC transaction.
type DeleteScalar struct{}

func (DeleteScalar) isScalarMutation() {}

// KVStore defines the key-value, list, hash, and optimistic CAS operations needed by rachibot.
type KVStore interface {
	KVReadScanner
	Set(ctx context.Context, key ScalarKey, value string) error
	SetEX(ctx context.Context, key ScalarKey, value string, ttl time.Duration) error
	Expire(ctx context.Context, key RedisKey, ttl time.Duration) error
	Del(ctx context.Context, key RedisKey) (int64, error)
	UpdateScalar(ctx context.Context, key ScalarKey, ttl time.Duration, fn func(cur string, exists bool) (ScalarMutation, error)) error
	AppendCappedList(ctx context.Context, key ListKey, maxLen int64, ttl time.Duration, values ...string) error
	HSet(ctx context.Context, key HashKey, field, value string) (int64, error)
	HDel(ctx context.Context, key HashKey, fields ...string) (int64, error)
	HIncrBy(ctx context.Context, key HashKey, field string, incr int64) (int64, error)
}

// ObjectStore defines the object storage operations needed by rachibot.
type ObjectStore interface {
	List(ctx context.Context, prefix string) ([]ObjectInfo, error)
	Exists(ctx context.Context, key string) (bool, error)
	GetJSON(ctx context.Context, key string, dst any) error
	Put(ctx context.Context, key string, data []byte, contentType string) error
	PresignGet(ctx context.Context, key string, expiry time.Duration) (string, error)
}
