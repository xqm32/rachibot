package store

import "fmt"

// RedisKey is a sealed interface implemented by opaque, phantom-typed Redis key wrappers
// so scalar, list, and hash keys cannot be forged or mixed across incompatible Redis commands.
type RedisKey interface {
	isRedisKey()
	String() string
}

// ScalarKey identifies a Redis string/scalar key (GET/MGET/SET/SETEX/DEL).
// Its unexported field ensures callers can only obtain valid keys from keys.go constructors.
type ScalarKey struct {
	raw string
}

func (ScalarKey) isRedisKey() {}

// String returns the raw Redis key string.
func (k ScalarKey) String() string { return k.raw }

// IsZero reports whether the key is empty/uninitialized.
func (k ScalarKey) IsZero() bool { return k.raw == "" }

// ListKey identifies a Redis list key (RPUSH/LTRIM/LRANGE/DEL).
type ListKey struct {
	raw string
}

func (ListKey) isRedisKey() {}

// String returns the raw Redis key string.
func (k ListKey) String() string { return k.raw }

// IsZero reports whether the key is empty/uninitialized.
func (k ListKey) IsZero() bool { return k.raw == "" }

// HashKey identifies a Redis hash key (HGET/HSET/HGETALL/DEL).
type HashKey struct {
	raw string
}

func (HashKey) isRedisKey() {}

// String returns the raw Redis key string.
func (k HashKey) String() string { return k.raw }

// IsZero reports whether the key is empty/uninitialized.
func (k HashKey) IsZero() bool { return k.raw == "" }

// Key returns the Redis scalar key for a stored scalar value ("key:<k>").
func Key(k string) ScalarKey { return ScalarKey{raw: "key:" + k} }

// KeyHistory returns the Redis list key for a key's change history ("key:<k>:history").
func KeyHistory(k string) ListKey { return ListKey{raw: "key:" + k + ":history"} }

// AliasKey returns the Redis scalar key for a model or tag alias ("key:/<alias>").
func AliasKey(alias string) ScalarKey { return ScalarKey{raw: "key:/" + alias} }

// TagKey returns the Redis scalar key for a system prompt instruction tag ("key:#<tag>").
func TagKey(tag string) ScalarKey { return ScalarKey{raw: "key:#" + tag} }

// FeatureKey returns the Redis hash key for a user's feature flags ("feature:<qq>").
func FeatureKey(qq string) HashKey { return HashKey{raw: "feature:" + qq} }

// ContextKey returns the Redis list key for a user+group conversation history.
func ContextKey(qq, group string) ListKey {
	return ListKey{raw: fmt.Sprintf("context:%s:%s", qq, group)}
}

// UsageKey returns the Redis scalar key for the most recent token usage record.
func UsageKey(qq, group string) ScalarKey {
	return ScalarKey{raw: fmt.Sprintf("usage:%s:%s:last", qq, group)}
}

// LogsKey returns the Redis scalar key caching recent log keys for a group.
func LogsKey(group string) ScalarKey { return ScalarKey{raw: "logs:" + group} }

// WatchKey returns the Redis scalar key storing a user's market watchlist.
func WatchKey(qq string) ScalarKey { return ScalarKey{raw: "watch:" + qq} }

// VoteKey returns the Redis scalar key storing an active group poll metadata.
func VoteKey(group string) ScalarKey { return ScalarKey{raw: "vote:" + group} }

// VoteVotesKey returns the Redis hash key storing per-voter choices for an active group poll.
func VoteVotesKey(group string) HashKey { return HashKey{raw: "vote:" + group + ":votes"} }

// QuotesKey returns the Redis list key storing saved group quotes.
func QuotesKey(group string) ListKey { return ListKey{raw: "quotes:" + group} }

// TodoKey returns the Redis scalar key storing a user or group todo board ("todo:<scope>").
func TodoKey(scope string) ScalarKey { return ScalarKey{raw: "todo:" + scope} }

// TodoModelKey returns the Redis scalar key storing the default AI model for a todo scope ("todo:model:<scope>").
func TodoModelKey(scope string) ScalarKey { return ScalarKey{raw: "todo:model:" + scope} }
