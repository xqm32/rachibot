package store

import (
	"fmt"
	"strings"
)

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

func rawScalarKey(raw string) ScalarKey { return ScalarKey{raw: raw} }
func rawListKey(raw string) ListKey     { return ListKey{raw: raw} }
func rawHashKey(raw string) HashKey     { return HashKey{raw: raw} }

func normalizeAliasName(alias string) string {
	cleaned := strings.TrimPrefix(alias, "/")
	if cleaned == "" {
		return "default"
	}
	return cleaned
}

// MetaKey returns the Redis hash key recording schema metadata ("rb:v2:meta").
func MetaKey() HashKey { return HashKey{raw: "rb:v2:meta"} }

// AliasKey returns the Redis scalar key for a model or tag alias ("rb:v2:alias:<name>").
func AliasKey(alias string) ScalarKey {
	return ScalarKey{raw: "rb:v2:alias:" + normalizeAliasName(alias)}
}

// TagKey returns the Redis scalar key for a system prompt instruction tag ("rb:v2:prompt:<tag>").
func TagKey(tag string) ScalarKey { return ScalarKey{raw: "rb:v2:prompt:" + tag} }

// CfgKey returns the Redis scalar key for non-secret runtime configuration ("rb:v2:cfg:<name>").
func CfgKey(name string) ScalarKey {
	return ScalarKey{raw: "rb:v2:cfg:" + strings.TrimPrefix(name, "$")}
}

// KVKey returns the Redis scalar key for general user-managed key-value data ("rb:v2:kv:<name>").
func KVKey(name string) ScalarKey { return ScalarKey{raw: "rb:v2:kv:" + name} }

// ConfigKind identifies the closed logical domain of a user configuration key.
type ConfigKind uint8

// Closed configuration key domains.
const (
	KindKV ConfigKind = iota
	KindAlias
	KindPrompt
	KindCfg
)

// String returns the canonical rb:v2 key segment for k ("alias", "prompt", "cfg", or "kv").
func (k ConfigKind) String() string {
	switch k {
	case KindAlias:
		return "alias"
	case KindPrompt:
		return "prompt"
	case KindCfg:
		return "cfg"
	default:
		return "kv"
	}
}

// AuditKey returns the Redis list key recording change history for a configuration entry ("rb:v2:audit:<kind>:<name>").
func AuditKey(kind ConfigKind, name string) ListKey {
	return ListKey{raw: fmt.Sprintf("rb:v2:audit:%s:%s", kind.String(), name)}
}

// ParseConfigKey routes a logical user key ("/alias", "#prompt", "$cfg", or plain KV)
// into its typed ConfigKind ADT, scalar key, and audit list key.
func ParseConfigKey(raw string) (kind ConfigKind, key ScalarKey, audit ListKey) {
	switch {
	case strings.HasPrefix(raw, "/"):
		name := normalizeAliasName(raw[1:])
		return KindAlias, ScalarKey{raw: "rb:v2:alias:" + name}, AuditKey(KindAlias, name)
	case strings.HasPrefix(raw, "#"):
		name := raw[1:]
		return KindPrompt, TagKey(name), AuditKey(KindPrompt, name)
	case strings.HasPrefix(raw, "$"):
		name := strings.TrimPrefix(raw[1:], "$")
		return KindCfg, ScalarKey{raw: "rb:v2:cfg:" + name}, AuditKey(KindCfg, name)
	default:
		return KindKV, KVKey(raw), AuditKey(KindKV, raw)
	}
}

// Key resolves raw into its corresponding v2 ScalarKey via ParseConfigKey.
func Key(k string) ScalarKey {
	_, key, _ := ParseConfigKey(k)
	return key
}

// KeyHistory resolves raw into its corresponding v2 audit ListKey via ParseConfigKey.
func KeyHistory(k string) ListKey {
	_, _, audit := ParseConfigKey(k)
	return audit
}

// PrefGlobalKey returns the global user preference fallback hash key ("rb:v2:pref:<qq>:global").
func PrefGlobalKey(qq string) HashKey {
	return HashKey{raw: fmt.Sprintf("rb:v2:pref:%s:global", qq)}
}

// PrefKey returns the scoped user preference hash key ("rb:v2:pref:<qq>:<scope>").
func PrefKey(qq, group string) HashKey {
	scope := group
	if scope == "" {
		scope = "global"
	}
	return HashKey{raw: fmt.Sprintf("rb:v2:pref:%s:%s", qq, scope)}
}

// ContextKey returns the Redis list key for a user+group conversation history ("rb:v2:ctx:<qq>:<group>").
func ContextKey(qq, group string) ListKey {
	return ListKey{raw: fmt.Sprintf("rb:v2:ctx:%s:%s", qq, group)}
}

// UsageKey returns the Redis hash key for a user+group token usage stats ("rb:v2:usage:<qq>:<group>").
func UsageKey(qq, group string) HashKey {
	return HashKey{raw: fmt.Sprintf("rb:v2:usage:%s:%s", qq, group)}
}

// LogsKey returns the Redis scalar key caching recent log keys for a group ("rb:v2:logs:<group>").
func LogsKey(group string) ScalarKey { return ScalarKey{raw: "rb:v2:logs:" + group} }

// WatchKey returns the Redis scalar key storing a user's market watchlist ("rb:v2:watch:<qq>").
func WatchKey(qq string) ScalarKey { return ScalarKey{raw: "rb:v2:watch:" + qq} }

// VoteKey returns the single Redis hash key storing an active group poll metadata and voter choices ("rb:v2:vote:<group>").
func VoteKey(group string) HashKey { return HashKey{raw: "rb:v2:vote:" + group} }

// QuoteKey returns the Redis hash key storing saved group quotes by numeric ID ("rb:v2:quote:<group>").
func QuoteKey(group string) HashKey { return HashKey{raw: "rb:v2:quote:" + group} }

// TodoKey returns the Redis scalar key storing a user or group todo board ("rb:v2:todo:<scope>").
func TodoKey(scope string) ScalarKey { return ScalarKey{raw: "rb:v2:todo:" + scope} }

// TodoModelKey returns the Redis scalar key storing the default AI model for a todo scope ("rb:v2:todo:model:<scope>").
func TodoModelKey(scope string) ScalarKey { return ScalarKey{raw: "rb:v2:todo:model:" + scope} }
