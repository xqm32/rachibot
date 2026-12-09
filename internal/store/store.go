// Package store defines storage ports and official Redis / S3 adapters.
package store

import (
	"context"
	"time"
)

// ObjectInfo describes an object returned from ObjectStore.List.
type ObjectInfo struct {
	Key          string
	LastModified time.Time
	Size         int64
}

// KVStore defines the key-value, list, and hash operations needed by rachibot.
type KVStore interface {
	Exists(ctx context.Context, key string) (bool, error)
	Get(ctx context.Context, key string) (string, bool, error)
	MGet(ctx context.Context, keys ...string) ([]string, []bool, error)
	Set(ctx context.Context, key, value string) error
	SetEX(ctx context.Context, key, value string, ttl time.Duration) error
	Expire(ctx context.Context, key string, ttl time.Duration) error
	Del(ctx context.Context, key string) (int64, error)
	RPush(ctx context.Context, key string, values ...string) error
	AppendCappedList(ctx context.Context, key string, maxLen int64, ttl time.Duration, values ...string) error
	LRange(ctx context.Context, key string, start, stop int64) ([]string, error)
	LTrim(ctx context.Context, key string, start, stop int64) error
	HGet(ctx context.Context, key, field string) (string, bool, error)
	HSet(ctx context.Context, key, field, value string) (int64, error)
	HGetAll(ctx context.Context, key string) (map[string]string, error)
}

// ObjectStore defines the object storage operations needed by rachibot.
type ObjectStore interface {
	List(ctx context.Context, prefix string) ([]ObjectInfo, error)
	GetJSON(ctx context.Context, key string, dst any) error
	Put(ctx context.Context, key string, data []byte, contentType string) error
	PresignGet(ctx context.Context, key string, expiry time.Duration) (string, error)
}
