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

// KVStore defines the key-value, list, hash, and optimistic CAS operations needed by rachibot.
type KVStore interface {
	KVReader
	Set(ctx context.Context, key ScalarKey, value string) error
	SetEX(ctx context.Context, key ScalarKey, value string, ttl time.Duration) error
	Expire(ctx context.Context, key RedisKey, ttl time.Duration) error
	Del(ctx context.Context, key RedisKey) (int64, error)
	UpdateScalar(ctx context.Context, key ScalarKey, ttl time.Duration, fn func(cur string, exists bool) (next string, write bool, err error)) error
	AppendCappedList(ctx context.Context, key ListKey, maxLen int64, ttl time.Duration, values ...string) error
	HSet(ctx context.Context, key HashKey, field, value string) (int64, error)
}

// ObjectStore defines the object storage operations needed by rachibot.
type ObjectStore interface {
	List(ctx context.Context, prefix string) ([]ObjectInfo, error)
	GetJSON(ctx context.Context, key string, dst any) error
	Put(ctx context.Context, key string, data []byte, contentType string) error
	PresignGet(ctx context.Context, key string, expiry time.Duration) (string, error)
}
