package command

import (
	"context"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

const maxWatchTickers = 12

func watchOwner(inv dsl.Invocation) string {
	if inv.QQ != "" {
		return inv.QQ
	}
	return "_default"
}

func groupScope(inv dsl.Invocation) string {
	if inv.Group != "" {
		return inv.Group
	}
	if inv.QQ != "" {
		return inv.QQ
	}
	return "_global"
}

func handleWatch(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	if err := requireKV(ctx, d); err != nil {
		return nil, err
	}
	key := store.WatchKey(watchOwner(inv))
	sub, tail := splitArg(rest)
	subLower := strings.ToLower(sub)

	switch subLower {
	case "":
		list, _, err := store.GetJSON[[]string](ctx, d.KV, key)
		if err != nil {
			return nil, err
		}
		if len(list) == 0 {
			return textResp(i18n.Pick(ctx,
				"📋 自选股/币列表为空\n💡 添加示例：/x watch add NVDA 600519 00700 btc",
				"📋 Watchlist is empty\n💡 Example: /x watch add NVDA 600519 00700 btc",
			)), nil
		}
		queries, ok := parseMarketQuery(strings.Join(list, " "))
		if !ok {
			return nil, model.ErrBadInput(i18n.Pick(ctx,
				"已保存的自选列表包含无效代码，请用 /x watch clear 重置",
				"Saved watchlist contains invalid symbols; reset with /x watch clear",
			))
		}
		quotes, err := fetchMarketQuotes(ctx, d, queries, true)
		if err != nil {
			return nil, err
		}
		return textResp(formatMarketQuoteLines(i18n.FromContext(ctx), quotes)), nil

	case "list", "ls":
		list, _, err := store.GetJSON[[]string](ctx, d.KV, key)
		if err != nil {
			return nil, err
		}
		if len(list) == 0 {
			return textResp(i18n.Pick(ctx, "📋 自选列表为空", "📋 Watchlist is empty")), nil
		}
		return textResp(i18n.PickF(ctx,
			"📋 当前自选 (%d)：%s",
			"📋 Watchlist (%d): %s",
			len(list), strings.Join(list, " "),
		)), nil

	case "clear":
		if _, err := d.KV.Del(ctx, key); err != nil {
			return nil, err
		}
		return textResp(i18n.Pick(ctx, "🧹 已清空自选列表", "🧹 Watchlist cleared")), nil

	case "add":
		tokens := normalizeWatchInputs(tail)
		if len(tokens) == 0 {
			return nil, usageErrorCtx(ctx,
				"/x watch add <标的代码...>", "/x watch add NVDA 600519 btc",
				"/x watch add <tickers...>", "/x watch add NVDA btc",
			)
		}
		var updatedList []string
		if err := store.UpdateJSON(ctx, d.KV, key, 0, func(list []string, _ bool) ([]string, store.ScalarOp, error) {
			seen := make(map[string]struct{}, len(list))
			for _, item := range list {
				seen[strings.ToUpper(item)] = struct{}{}
			}
			changed := false
			for _, tok := range tokens {
				upper := strings.ToUpper(tok)
				if _, ok := seen[upper]; ok {
					continue
				}
				if len(list) >= maxWatchTickers {
					return nil, store.OpKeep, model.ErrBadInput(i18n.PickF(ctx,
						"自选列表已达上限（最多 %d 个）",
						"Watchlist reached max capacity (%d items)",
						maxWatchTickers,
					))
				}
				seen[upper] = struct{}{}
				list = append(list, tok)
				changed = true
			}
			updatedList = list
			if !changed {
				return nil, store.OpKeep, nil
			}
			return list, store.OpWrite, nil
		}); err != nil {
			return nil, err
		}
		return textResp(i18n.Pick(ctx, "✅ 已更新自选：", "✅ Watchlist updated: ") + strings.Join(updatedList, " ")), nil

	case "rm", "del", "remove":
		tokens := normalizeWatchInputs(tail)
		if len(tokens) == 0 {
			return nil, usageErrorCtx(ctx,
				"/x watch rm <标的代码...>", "/x watch rm btc",
				"/x watch rm <tickers...>", "/x watch rm btc",
			)
		}
		drop := make(map[string]struct{}, len(tokens))
		for _, tok := range tokens {
			drop[strings.ToUpper(tok)] = struct{}{}
		}
		var keptList []string
		if err := store.UpdateJSON(ctx, d.KV, key, 0, func(list []string, _ bool) ([]string, store.ScalarOp, error) {
			kept := make([]string, 0, len(list))
			changed := false
			for _, item := range list {
				if _, rm := drop[strings.ToUpper(item)]; !rm {
					kept = append(kept, item)
				} else {
					changed = true
				}
			}
			keptList = kept
			if !changed {
				return nil, store.OpKeep, nil
			}
			if len(kept) == 0 {
				return nil, store.OpDelete, nil
			}
			return kept, store.OpWrite, nil
		}); err != nil {
			return nil, err
		}
		if len(keptList) == 0 {
			return textResp(i18n.Pick(ctx, "🧹 已清空自选列表", "🧹 Watchlist cleared")), nil
		}
		return textResp(i18n.Pick(ctx, "✅ 当前自选：", "✅ Watchlist: ") + strings.Join(keptList, " ")), nil

	default:
		return nil, usageErrorCtx(ctx,
			"/x watch [add|rm|list|clear] [代码...]", "/x watch add NVDA · /x watch list",
			"/x watch [add|rm|list|clear] [tickers...]", "/x watch add NVDA · /x watch list",
		)
	}
}

func normalizeWatchInputs(raw string) []string {
	var out []string
	for field := range strings.FieldsSeq(raw) {
		tok := strings.TrimSpace(field)
		if tok == "" {
			continue
		}
		if !strings.HasPrefix(tok, "$") {
			tok = "$" + tok
		}
		if _, ok := parseMarketQuery(tok); ok {
			out = append(out, tok)
		}
	}
	return out
}
