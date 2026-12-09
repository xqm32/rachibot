package store

import "fmt"

// Key returns the Redis key for a stored scalar value ("key:<k>").
func Key(k string) string { return "key:" + k }

// KeyHistory returns the Redis list key for a key's change history ("key:<k>:history").
func KeyHistory(k string) string { return "key:" + k + ":history" }

// AliasKey returns the Redis key for a model or tag alias ("key:/<alias>").
func AliasKey(alias string) string { return "key:/" + alias }

// TagKey returns the Redis key for a system prompt instruction tag ("key:#<tag>").
func TagKey(tag string) string { return "key:#" + tag }

// FeatureKey returns the Redis hash key for a user's feature flags ("feature:<qq>").
func FeatureKey(qq string) string { return "feature:" + qq }

// ContextKey returns the Redis list key for a user+group conversation history.
func ContextKey(qq, group string) string { return fmt.Sprintf("context:%s:%s", qq, group) }

// UsageKey returns the Redis key for the most recent token usage record.
func UsageKey(qq, group string) string { return fmt.Sprintf("usage:%s:%s:last", qq, group) }

// LogsKey returns the Redis key caching recent log keys for a group.
func LogsKey(group string) string { return "logs:" + group }

// WatchKey returns the Redis key storing a user's market watchlist.
func WatchKey(qq string) string { return "watch:" + qq }

// VoteKey returns the Redis key storing an active group poll.
func VoteKey(group string) string { return "vote:" + group }

// QuotesKey returns the Redis list key storing saved group quotes.
func QuotesKey(group string) string { return "quotes:" + group }

// TodoKey returns the Redis key storing a user or group todo board ("todo:<scope>").
func TodoKey(scope string) string { return "todo:" + scope }

// TodoModelKey returns the Redis key storing the default AI model for a todo scope ("todo:model:<scope>").
func TodoModelKey(scope string) string { return "todo:model:" + scope }
