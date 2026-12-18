//! Stock/crypto market quotes (`$NVDA`, `$00700`, `$600519`, `$btc`) and persistent `watch` lists.

mod fetch;
mod parse;

use std::collections::HashSet;

use crate::infra::HttpClients;
use rb_core::i18n::{self, Locale, LocaleTable};
use rb_core::{DomainError, Result};

use crate::skills::{SkillContext, SkillOutcome};
use fetch::{MarketQuote, fetch_quotes};
pub(crate) use parse::{QuoteQuery, extract_market_tokens, parse_market_query, price_precision};

const MAX_WATCH_TICKERS: usize = 12;

struct MarketText {
    ticker_not_found: &'static str,
    no_quote: &'static str,
    high_low: &'static str,
    after_hours: &'static str,
    pre_market: &'static str,
    watch_empty_hint: &'static str,
    watch_invalid: &'static str,
    watch_empty: &'static str,
    watch_list: &'static str,
    watch_cleared: &'static str,
    watch_add_syntax: &'static str,
    watch_full: &'static str,
    watch_updated: &'static str,
    watch_rm_syntax: &'static str,
    watch_current: &'static str,
}

static MARKET_TEXT: LocaleTable<MarketText> = LocaleTable {
    zh: &MarketText {
        ticker_not_found: "未找到该标的行情：{sym}",
        no_quote: "暂无该标的报价：{sym}",
        high_low: "高 {hi} / 低 {lo}",
        after_hours: "盘后 {p} ({pct}%)",
        pre_market: "盘前 {p} ({pct}%)",
        watch_empty_hint: "📋 自选股/币列表为空\n💡 添加示例：/x watch add NVDA 600519 00700 btc",
        watch_invalid: "已保存的自选列表包含无效代码，请用 /x watch clear 重置",
        watch_empty: "📋 自选列表为空",
        watch_list: "📋 当前自选 ({n})：{list}",
        watch_cleared: "🧹 已清空自选列表",
        watch_add_syntax: "/x watch add <标的代码...>",
        watch_full: "自选列表已达上限（最多 {max} 个）",
        watch_updated: "✅ 已更新自选：{list}",
        watch_rm_syntax: "/x watch rm <标的代码...>",
        watch_current: "✅ 当前自选：{list}",
    },
    en: &MarketText {
        ticker_not_found: "Ticker not found: {sym}",
        no_quote: "No quote available for: {sym}",
        high_low: "H {hi} / L {lo}",
        after_hours: "After {p} ({pct}%)",
        pre_market: "Pre {p} ({pct}%)",
        watch_empty_hint: "📋 Watchlist is empty\n💡 Example: /x watch add NVDA 600519 00700 btc",
        watch_invalid: "Saved watchlist contains invalid symbols; reset with /x watch clear",
        watch_empty: "📋 Watchlist is empty",
        watch_list: "📋 Watchlist ({n}): {list}",
        watch_cleared: "🧹 Watchlist cleared",
        watch_add_syntax: "/x watch add <tickers...>",
        watch_full: "Watchlist reached max capacity ({max} items)",
        watch_updated: "✅ Watchlist updated: {list}",
        watch_rm_syntax: "/x watch rm <tickers...>",
        watch_current: "✅ Watchlist: {list}",
    },
};

fn format_quote(loc: Locale, q: &MarketQuote) -> String {
    let txt = MARKET_TEXT.get(loc);
    let trend = if q.change > 0.0 {
        "📈"
    } else if q.change < 0.0 {
        "📉"
    } else {
        "➖"
    };
    let title = if q.name.is_empty() || q.name.eq_ignore_ascii_case(&q.symbol) {
        q.symbol.clone()
    } else {
        format!("{} ({})", q.name, q.symbol)
    };
    let prec = price_precision(q.price);
    let mut lines = vec![
        format!("{trend} {title}"),
        format!(
            "💵 {:.prec$} {} · {:+.prec$} ({:+.2}%)",
            q.price, q.currency, q.change, q.change_pct
        ),
    ];

    let mut details = Vec::new();
    if q.high > 0.0 && q.low > 0.0 {
        let hi_s = format!("{:.prec$}", q.high);
        let lo_s = format!("{:.prec$}", q.low);
        details.push(i18n::render(txt.high_low, &[("hi", &hi_s), ("lo", &lo_s)]));
    }
    if let Some(post) = q.post_price
        && post > 0.0
        && q.price > 0.0
    {
        let p_s = format!("{post:.prec$}");
        let pct_s = format!("{:+.2}", (post - q.price) / q.price * 100.0);
        details.push(i18n::render(
            txt.after_hours,
            &[("p", &p_s), ("pct", &pct_s)],
        ));
    } else if let Some(pre) = q.pre_price
        && pre > 0.0
        && q.price > 0.0
    {
        let p_s = format!("{pre:.prec$}");
        let pct_s = format!("{:+.2}", (pre - q.price) / q.price * 100.0);
        details.push(i18n::render(
            txt.pre_market,
            &[("p", &p_s), ("pct", &pct_s)],
        ));
    }
    if !details.is_empty() {
        lines.push(format!("📊 {}", details.join(" · ")));
    }
    lines.join("\n")
}

pub(crate) async fn run_quotes(
    ctx: SkillContext<'_>,
    queries: &[QuoteQuery],
) -> Result<SkillOutcome> {
    let quotes = fetch_quotes(&ctx.rt.http, ctx.locale, queries).await?;
    if ctx.has_tag("raw") {
        let raw_json = serde_json::to_value(&quotes)
            .map_err(|e| DomainError::internal(format!("encode quotes json: {e}")))?;
        return ctx.reply_json(raw_json);
    }
    let formatted: Vec<String> = quotes.iter().map(|q| format_quote(ctx.locale, q)).collect();
    ctx.reply(formatted.join("\n\n"))
}

pub(crate) async fn format_inline_market_context(
    http: &HttpClients,
    loc: Locale,
    queries: &[QuoteQuery],
) -> Option<String> {
    if queries.is_empty() {
        return None;
    }
    let quotes = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        fetch_quotes(http, loc, queries),
    )
    .await
    .ok()?
    .ok()?;
    if quotes.is_empty() {
        return None;
    }
    let formatted: Vec<String> = quotes.iter().map(|q| format_quote(loc, q)).collect();
    Some(format!(
        "<market-quotes>\n{}\n</market-quotes>",
        formatted.join("\n\n")
    ))
}

fn canonical_watch_symbol(tok: &str) -> Option<String> {
    let trimmed = tok.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.starts_with('$') {
        trimmed.to_string()
    } else {
        format!("${trimmed}")
    };
    parse::resolve_quote_symbol(&normalized).map(|q| format!("${}", q.symbol))
}

fn watch_entry_key(tok: &str) -> String {
    canonical_watch_symbol(tok)
        .unwrap_or_else(|| tok.trim().to_string())
        .to_ascii_uppercase()
}

fn normalize_watch_inputs(raw: &str) -> Vec<String> {
    raw.split_whitespace()
        .filter_map(canonical_watch_symbol)
        .collect()
}

pub(crate) async fn run_watch(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&MARKET_TEXT);
    let owner = ctx.owner();
    let (sub, tail) = ctx.split_arg();
    let sub_lower = sub.to_ascii_lowercase();
    let now = ctx.now_unix;

    match sub_lower.as_str() {
        "" => {
            let owner_owned = owner.to_string();
            let list = ctx
                .db()
                .read(move |db| {
                    db.namespace::<Vec<String>>("watch")
                        .get(&owner_owned, "symbols", now)
                })
                .await?
                .unwrap_or_default();
            if list.is_empty() {
                return ctx.reply(txt.watch_empty_hint);
            }
            let Some(queries) = parse_market_query(&list.join(" ")) else {
                return Err(DomainError::bad_input(txt.watch_invalid));
            };
            run_quotes(ctx, &queries).await
        }
        "list" | "ls" => {
            if !tail.trim().is_empty() {
                return Ok(SkillOutcome::Pass);
            }
            let owner_owned = owner.to_string();
            let list = ctx
                .db()
                .read(move |db| {
                    db.namespace::<Vec<String>>("watch")
                        .get(&owner_owned, "symbols", now)
                })
                .await?
                .unwrap_or_default();
            if ctx.has_tag("raw") {
                return ctx.reply_json(serde_json::json!(list));
            }
            if list.is_empty() {
                return ctx.reply(txt.watch_empty);
            }
            let n_s = list.len().to_string();
            ctx.reply(ctx.render(txt.watch_list, &[("n", &n_s), ("list", &list.join(" "))]))
        }
        "clear" => {
            if !tail.trim().is_empty() {
                return Ok(SkillOutcome::Pass);
            }
            let owner_owned = owner.to_string();
            ctx.db()
                .write(move |db| {
                    let _ = db
                        .namespace::<Vec<String>>("watch")
                        .delete(&owner_owned, "symbols")?;
                    Ok(())
                })
                .await?;
            ctx.reply(txt.watch_cleared)
        }
        "add" => {
            let tokens = normalize_watch_inputs(tail);
            if tokens.is_empty() {
                return Err(ctx.usage(txt.watch_add_syntax, "/x watch add NVDA 600519 btc"));
            }
            let max_s = MAX_WATCH_TICKERS.to_string();
            let watch_full_msg = i18n::render(txt.watch_full, &[("max", &max_s)]);
            let owner_owned = owner.to_string();
            let updated = ctx
                .db()
                .write(move |db| {
                    db.namespace::<Vec<String>>("watch").update(
                        &owner_owned,
                        "symbols",
                        now,
                        None,
                        |slot| {
                            let mut list = slot.take().unwrap_or_default();
                            let mut seen: HashSet<String> =
                                list.iter().map(|s| watch_entry_key(s)).collect();
                            for tok in &tokens {
                                let key = watch_entry_key(tok);
                                if !seen.insert(key) {
                                    continue;
                                }
                                if list.len() >= MAX_WATCH_TICKERS {
                                    return Err(DomainError::bad_input(watch_full_msg.clone()));
                                }
                                list.push(tok.clone());
                            }
                            let ret = list.clone();
                            *slot = Some(list);
                            Ok(ret)
                        },
                    )
                })
                .await?;
            ctx.reply(ctx.render(txt.watch_updated, &[("list", &updated.join(" "))]))
        }
        "rm" | "del" | "remove" => {
            let tokens = normalize_watch_inputs(tail);
            if tokens.is_empty() {
                return Err(ctx.usage(txt.watch_rm_syntax, "/x watch rm btc"));
            }
            let drop_set: HashSet<String> = tokens.iter().map(|s| watch_entry_key(s)).collect();
            let owner_owned = owner.to_string();
            let kept = ctx
                .db()
                .write(move |db| {
                    db.namespace::<Vec<String>>("watch").update(
                        &owner_owned,
                        "symbols",
                        now,
                        None,
                        |slot| {
                            let mut list = slot.take().unwrap_or_default();
                            list.retain(|s| !drop_set.contains(&watch_entry_key(s)));
                            let ret = list.clone();
                            *slot = (!list.is_empty()).then_some(list);
                            Ok(ret)
                        },
                    )
                })
                .await?;
            if kept.is_empty() {
                return ctx.reply(txt.watch_cleared);
            }
            ctx.reply(ctx.render(txt.watch_current, &[("list", &kept.join(" "))]))
        }
        _ => Ok(SkillOutcome::Pass),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use parse::resolve_quote_symbol;

    #[test]
    fn parse_various_market_tickers_and_ignores_prices() {
        assert_eq!(resolve_quote_symbol("$100"), None);
        assert_eq!(resolve_quote_symbol("$99.5"), None);
        assert_eq!(resolve_quote_symbol("$10000"), None);
        assert_eq!(resolve_quote_symbol("$50000"), None);
        assert_eq!(resolve_quote_symbol("$100000"), None);
        assert_eq!(resolve_quote_symbol("$500000"), None);
        assert_eq!(resolve_quote_symbol("$NVDA").unwrap().symbol, "NVDA");
        assert_eq!(
            resolve_quote_symbol("$DOGE-USD").unwrap().symbol,
            "DOGE-USD"
        );
        assert_eq!(resolve_quote_symbol("$00700").unwrap().symbol, "0700.HK");
        assert_eq!(resolve_quote_symbol("$600519").unwrap().symbol, "600519.SS");
        assert_eq!(resolve_quote_symbol("$btc").unwrap().symbol, "BTC-USD");

        assert_eq!(normalize_watch_inputs("btc"), vec!["$BTC-USD"]);
        assert_eq!(watch_entry_key("$btc"), watch_entry_key("$BTC-USD"));
        assert_eq!(watch_entry_key("600519"), watch_entry_key("$sh600519"));

        let parsed = parse_market_query("$NVDA $00700 $600519 $btc").unwrap();
        assert_eq!(parsed.len(), 4);

        let doge = MarketQuote {
            symbol: "DOGE-USD".to_string(),
            name: "Dogecoin".to_string(),
            currency: "USD".to_string(),
            price: 0.1452,
            change: 0.0023,
            change_pct: 1.61,
            high: 0.1480,
            low: 0.1410,
            pre_price: None,
            post_price: None,
        };
        let rendered = format_quote(Locale::En, &doge);
        assert!(
            rendered.contains("0.1452 USD · +0.0023 (+1.61%)"),
            "{rendered}"
        );
    }
}
