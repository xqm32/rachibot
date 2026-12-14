//! Live foreign exchange conversion (`100 usd to jpy`, `fx 100 usd cny`).

use std::collections::HashMap;

use rb_core::Result;
use rb_core::i18n::LocaleTable;
use serde::Deserialize;

use super::quotes::price_precision;
use crate::skills::net::percent_encode_component;
use crate::skills::{SkillContext, SkillOutcome};

const FX_RATES_BASE_URL: &str = "https://open.er-api.com/v6/latest";

const SUPPORTED_CURRENCIES: &[&str] = &[
    "USD", "CNY", "HKD", "TWD", "JPY", "EUR", "GBP", "SGD", "KRW", "AUD", "CAD", "CHF", "NZD",
    "MYR", "THB", "VND", "INR", "RUB", "BRL", "MXN", "SEK", "NOK", "DKK", "PLN", "TRY", "AED",
    "SAR",
];

struct FxText {
    rate_not_found: &'static str,
}

static FX_TEXT: LocaleTable<FxText> = LocaleTable {
    zh: &FxText {
        rate_not_found: "未找到目标币种汇率：{to}",
    },
    en: &FxText {
        rate_not_found: "Exchange rate not found for: {to}",
    },
};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FxQuery {
    pub amount: f64,
    pub from: String,
    pub to: String,
}

fn is_supported_currency(code: &str) -> bool {
    SUPPORTED_CURRENCIES.contains(&code)
}

fn split_amount_currency(s: &str) -> Option<(&str, &str)> {
    let split_at = s
        .char_indices()
        .take_while(|&(_, ch)| ch.is_ascii_digit() || ch == '.' || ch == ',')
        .last()
        .map(|(idx, ch)| idx + ch.len_utf8())?;
    if split_at == 0 || split_at >= s.len() {
        None
    } else {
        s.split_at_checked(split_at)
    }
}

pub(crate) fn parse_fx_query(msg: &str) -> Option<FxQuery> {
    let trimmed = msg.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (explicit_fx, body) = if let Some((prefix, rest)) = trimmed.split_at_checked(2)
        && prefix.eq_ignore_ascii_case("fx")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        (true, rest.trim_start())
    } else {
        (false, trimmed)
    };

    let raw_fields: Vec<&str> = body.split_whitespace().collect();
    if raw_fields.is_empty() {
        return None;
    }
    let mut fields: Vec<&str> = Vec::with_capacity(raw_fields.len() + 1);
    for (i, f) in raw_fields.into_iter().enumerate() {
        if i == 0
            && let Some((amt, cur)) = split_amount_currency(f)
        {
            fields.push(amt);
            fields.push(cur);
            continue;
        }
        fields.push(f);
    }

    let mut idx = 0;
    let mut amount = 1.0_f64;
    let mut has_amount = false;
    if let Ok(parsed) = fields[0].replace(',', "").parse::<f64>()
        && parsed.is_finite()
        && parsed > 0.0
    {
        amount = parsed;
        has_amount = true;
        idx = 1;
    }

    if (!explicit_fx && !has_amount) || idx >= fields.len() {
        return None;
    }

    let from = fields[idx].to_ascii_uppercase();
    if !is_supported_currency(&from) {
        return None;
    }
    let mut rest = &fields[idx + 1..];
    if let Some(&first) = rest.first()
        && (first.eq_ignore_ascii_case("to") || first == "->" || first == "=")
    {
        rest = &rest[1..];
        if rest.is_empty() {
            return None;
        }
    }

    let to = match rest {
        [] => if from == "CNY" { "USD" } else { "CNY" }.to_string(),
        [single] => {
            let cand = single.to_ascii_uppercase();
            if !is_supported_currency(&cand) {
                return None;
            }
            cand
        }
        _ => return None,
    };
    Some(FxQuery { amount, from, to })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ErApiResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    time_last_update_utc: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    rates: HashMap<String, Option<f64>>,
}

pub(crate) async fn run_fx(ctx: SkillContext<'_>, q: &FxQuery) -> Result<SkillOutcome> {
    let txt = ctx.text(&FX_TEXT);
    let url = format!("{FX_RATES_BASE_URL}/{}", percent_encode_component(&q.from));
    let payload: ErApiResp = ctx
        .get_json_with(&url, &[("Accept", "application/json")])
        .await?;
    let Some(rate) = payload
        .rates
        .get(&q.to)
        .copied()
        .flatten()
        .filter(|&r| r.is_finite() && r > 0.0)
    else {
        return Err(ctx.not_found(txt.rate_not_found, &[("to", &q.to)]));
    };
    let converted = q.amount * rate;
    if !converted.is_finite() {
        return Err(ctx.not_found(txt.rate_not_found, &[("to", &q.to)]));
    }
    if ctx.has_tag("raw") {
        return ctx.reply_json(serde_json::json!({
            "amount": q.amount,
            "from": q.from,
            "to": q.to,
            "rate": rate,
            "converted": converted,
            "updatedAt": payload.time_last_update_utc,
        }));
    }
    let prec = price_precision(converted);
    let rate_prec = price_precision(rate).max(4);
    let line1 = format!("💱 {} {} = {converted:.prec$} {}", q.amount, q.from, q.to);
    let fields: Vec<&str> = payload.time_last_update_utc.split_whitespace().collect();
    let line2 = if fields.len() >= 4 {
        format!(
            "📈 1 {} = {rate:.rate_prec$} {} ({} {} {})",
            q.from, q.to, fields[1], fields[2], fields[3]
        )
    } else {
        format!("📈 1 {} = {rate:.rate_prec$} {}", q.from, q.to)
    };
    ctx.reply(format!("{line1}\n{line2}"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn fx_query_parser_handles_compact_and_explicit_forms() {
        let q1 = parse_fx_query("100 usd to jpy").unwrap();
        assert_eq!(q1.amount, 100.0);
        assert_eq!(q1.from, "USD");
        assert_eq!(q1.to, "JPY");

        let q2 = parse_fx_query("100usd").unwrap();
        assert_eq!(q2.amount, 100.0);
        assert_eq!(q2.from, "USD");
        assert_eq!(q2.to, "CNY");

        let q3 = parse_fx_query("fx cny eur").unwrap();
        assert_eq!(q3.amount, 1.0);
        assert_eq!(q3.from, "CNY");
        assert_eq!(q3.to, "EUR");

        let q4 = parse_fx_query("Fx usd eur").unwrap();
        assert_eq!(q4.amount, 1.0);
        assert_eq!(q4.from, "USD");
        assert_eq!(q4.to, "EUR");

        let q5 = parse_fx_query("FX cny").unwrap();
        assert_eq!(q5.amount, 1.0);
        assert_eq!(q5.from, "CNY");
        assert_eq!(q5.to, "USD");

        for input in ["hello world", "你好", "你", "😀 usd", "中文 100 usd"] {
            assert!(
                parse_fx_query(input).is_none(),
                "expected None for {input:?}"
            );
        }

        let resp: ErApiResp = serde_json::from_str(
            r#"{"time_last_update_utc": null, "rates": {"USD": 0.00004, "BAD": null}}"#,
        )
        .unwrap();
        assert_eq!(resp.time_last_update_utc, "");
        let rate = resp.rates.get("USD").copied().flatten().unwrap();
        let rate_prec = price_precision(rate).max(4);
        assert_eq!(format!("{rate:.rate_prec$}"), "0.00004000");
        assert_eq!(price_precision(0.00072), 6);
        assert_eq!(price_precision(0.1452), 4);
    }
}
