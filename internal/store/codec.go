package store

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"time"
)

var errNilKV = errors.New("store: nil kv store")

// GetJSON reads key from kv and decodes its JSON payload into T.
// Empty string values decode as the zero value of T.
func GetJSON[T any](ctx context.Context, kv KVReader, key ScalarKey) (T, bool, error) {
	var zero T
	if kv == nil {
		return zero, false, errNilKV
	}
	raw, ok, err := kv.Get(ctx, key)
	if err != nil || !ok {
		return zero, false, err
	}
	if raw == "" {
		return zero, true, nil
	}
	var out T
	if err := json.Unmarshal([]byte(raw), &out); err != nil {
		return zero, false, err
	}
	return out, true, nil
}

// UpdateJSON executes an optimistic linearizable CAS update on a JSON-encoded scalar key.
func UpdateJSON[T any](
	ctx context.Context,
	kv KVStore,
	key ScalarKey,
	ttl time.Duration,
	fn func(cur T, exists bool) (T, ScalarOp, error),
) error {
	if kv == nil {
		return errNilKV
	}
	return kv.UpdateScalar(ctx, key, ttl, func(raw string, exists bool) (string, ScalarOp, error) {
		var cur T
		if exists && raw != "" {
			if err := json.Unmarshal([]byte(raw), &cur); err != nil {
				return "", OpKeep, err
			}
		}
		next, op, err := fn(cur, exists)
		if err != nil {
			return "", OpKeep, err
		}
		switch op {
		case OpKeep, OpDelete:
			return "", op, nil
		case OpWrite:
			encoded, err := json.Marshal(next)
			if err != nil {
				return "", OpKeep, err
			}
			return string(encoded), OpWrite, nil
		default:
			return "", OpKeep, fmt.Errorf("store: invalid scalar op %d", op)
		}
	})
}
