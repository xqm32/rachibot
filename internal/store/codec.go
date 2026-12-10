package store

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"time"
)

var errNilCodec = errors.New("store: nil typed scalar codec")

// Codec encodes and decodes a domain value of type T to/from its serialized Redis scalar representation.
type Codec[T any] interface {
	Encode(T) (string, error)
	Decode(string) (T, error)
}

// StringCodec implements Codec[string] without JSON escaping overhead.
type StringCodec struct{}

// Encode returns v verbatim.
func (StringCodec) Encode(v string) (string, error) { return v, nil }

// Decode returns raw verbatim.
func (StringCodec) Decode(raw string) (string, error) { return raw, nil }

// JSONCodec implements Codec[T] using encoding/json.
type JSONCodec[T any] struct{}

// Encode serializes v as JSON.
func (JSONCodec[T]) Encode(v T) (string, error) {
	raw, err := json.Marshal(v)
	if err != nil {
		return "", err
	}
	return string(raw), nil
}

// Decode parses raw JSON into T.
func (JSONCodec[T]) Decode(raw string) (T, error) {
	var out T
	if raw == "" {
		return out, nil
	}
	err := json.Unmarshal([]byte(raw), &out)
	return out, err
}

// ScalarOp specifies the atomic outcome returned by UpdateTyped without boolean blindness.
type ScalarOp uint8

// Atomic typed CAS update actions.
const (
	OpKeep ScalarOp = iota
	OpWrite
	OpDelete
)

// TypedScalar pairs a phantom-typed ScalarKey with a schema Codec[T] so reads and CAS updates
// cannot mismatch schemas or key namespaces at compile time.
type TypedScalar[T any] struct {
	Key   ScalarKey
	Codec Codec[T]
}

// NewJSONScalar constructs a TypedScalar[T] backed by encoding/json.
func NewJSONScalar[T any](key ScalarKey) TypedScalar[T] {
	return TypedScalar[T]{Key: key, Codec: JSONCodec[T]{}}
}

// NewStringScalar constructs a TypedScalar[string] storing raw string scalars.
func NewStringScalar(key ScalarKey) TypedScalar[string] {
	return TypedScalar[string]{Key: key, Codec: StringCodec{}}
}

// GetTyped reads and decodes ts.Key using ts.Codec.
func GetTyped[T any](ctx context.Context, kv KVReader, ts TypedScalar[T]) (T, bool, error) {
	var zero T
	if ts.Codec == nil {
		return zero, false, errNilCodec
	}
	raw, ok, err := kv.Get(ctx, ts.Key)
	if err != nil || !ok {
		return zero, false, err
	}
	val, err := ts.Codec.Decode(raw)
	if err != nil {
		return zero, false, err
	}
	return val, true, nil
}

// SetTyped encodes val and persists it to ts.Key without expiration.
func SetTyped[T any](ctx context.Context, kv KVStore, ts TypedScalar[T], val T) error {
	if ts.Codec == nil {
		return errNilCodec
	}
	raw, err := ts.Codec.Encode(val)
	if err != nil {
		return err
	}
	return kv.Set(ctx, ts.Key, raw)
}

// SetEXTyped encodes val and persists it to ts.Key with ttl.
func SetEXTyped[T any](ctx context.Context, kv KVStore, ts TypedScalar[T], val T, ttl time.Duration) error {
	if ts.Codec == nil {
		return errNilCodec
	}
	raw, err := ts.Codec.Encode(val)
	if err != nil {
		return err
	}
	return kv.SetEX(ctx, ts.Key, raw, ttl)
}

// UpdateTyped executes an optimistic linearizable CAS update on ts.Key using ts.Codec.
func UpdateTyped[T any](
	ctx context.Context,
	kv KVStore,
	ts TypedScalar[T],
	ttl time.Duration,
	fn func(cur T, exists bool) (next T, op ScalarOp, err error),
) error {
	if ts.Codec == nil {
		return errNilCodec
	}
	return kv.UpdateScalar(ctx, ts.Key, ttl, func(raw string, exists bool) (ScalarMutation, error) {
		var cur T
		if exists {
			decoded, err := ts.Codec.Decode(raw)
			if err != nil {
				return nil, err
			}
			cur = decoded
		}
		next, op, err := fn(cur, exists)
		if err != nil {
			return nil, err
		}
		switch op {
		case OpKeep:
			return KeepScalar{}, nil
		case OpDelete:
			return DeleteScalar{}, nil
		case OpWrite:
			encoded, err := ts.Codec.Encode(next)
			if err != nil {
				return nil, err
			}
			return SetScalar{Value: encoded}, nil
		default:
			return nil, fmt.Errorf("store: invalid scalar op %d", op)
		}
	})
}
