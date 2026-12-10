package store

import (
	"context"
	"slices"
	"strings"

	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

// ResolveAliasChain evaluates the transitive closure over model/tag aliases stored in kv
// until reaching a concrete "provider/model" target, rejecting cycles, empty aliases, and paths
// deeper than maxHops.
func ResolveAliasChain(ctx context.Context, kv KVReader, start []string, maxHops int) (name string, chain []string, err error) {
	chain = slices.Clone(start)
	if len(chain) == 0 {
		return "", nil, model.ErrBadInput(i18n.Pick(ctx,
			"未指定模型，请在消息开头加上 /别名 或 /provider/model\n示例：/x/g 你好",
			"No model specified. Prefix your message with /alias or /provider/model\nExample: /x/g hello",
		))
	}
	name = normalizeAliasName(chain[len(chain)-1])
	seen := make(map[string]struct{}, len(chain))
	for _, entry := range chain {
		seen[normalizeAliasName(entry)] = struct{}{}
	}

	for !strings.Contains(name, "/") {
		if len(chain) > maxHops {
			return "", nil, model.ErrBadInput(i18n.PickF(ctx,
				"模型别名跳转层级过深（最多 %d 层），请检查 /x set 配置",
				"Model alias chain exceeded max depth (%d hops); check your /x set aliases",
				maxHops,
			))
		}
		val, ok, getErr := kv.Get(ctx, AliasKey(name))
		if getErr != nil {
			return "", nil, getErr
		}
		if !ok {
			last := chain[len(chain)-1]
			display := last
			setSuffix := strings.TrimLeft(last, "/")
			if setSuffix == "" {
				display = "/"
			}
			return "", nil, model.ErrMissing(i18n.PickF(ctx,
				"未找到模型别名 %s（调用链：%s），可用 /x set /%s <provider/model> 设置，或发 /x list models 查看可用模型",
				"Model alias %s not found (chain: %s); set it with /x set /%s <provider/model> or run /x list models",
				display, FormatAliasChain(chain), setSuffix,
			))
		}
		trimmed := strings.TrimSpace(val)
		if trimmed == "" {
			return "", nil, model.ErrBadInput(i18n.PickF(ctx,
				"模型别名 /%s 的配置为空，请用 /x set 重新设置",
				"Model alias /%s is empty; reconfigure it with /x set",
				name,
			))
		}
		next := normalizeAliasName(trimmed)
		chain = append(chain, next)
		if _, dup := seen[next]; dup {
			return "", nil, model.ErrBadInput(i18n.PickF(ctx,
				"检测到模型别名循环引用：%s，请用 /x set 修改",
				"Cycle detected in model aliases: %s; fix with /x set",
				FormatAliasChain(chain),
			))
		}
		seen[next] = struct{}{}
		name = next
	}
	return name, chain, nil
}

// FormatAliasChain formats an alias resolution chain as "/a -> /b -> /provider/model".
func FormatAliasChain(chain []string) string {
	parts := make([]string, len(chain))
	for i, c := range chain {
		parts[i] = "/" + c
	}
	return strings.Join(parts, " -> ")
}
