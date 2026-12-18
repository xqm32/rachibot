//! Upstream quote fetchers (Yahoo Finance + `EastMoney` fallback for CN/HK equities).

use crate::infra::HttpClients;
use futures_util::future::join_all;
use rb_core::i18n::{self, Locale};
use rb_core::{DomainError, Result};
use serde::{Deserialize, Serialize};

use super::MARKET_TEXT;
use super::parse::QuoteQuery;
use crate::skills::net::{BROWSER_UA, fetch_public_json, percent_encode_component};

const YAHOO_CHART_BASE: &str = "https://query1.finance.yahoo.com/v8/finance/chart";
const EASTMONEY_QUOTE_URL: &str = "https://push2.eastmoney.com/api/qt/stock/get";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MarketQuote {
    pub symbol: String,
    pub name: String,
    pub currency: String,
    pub price: f64,
    pub change: f64,
    pub change_pct: f64,
    pub high: f64,
    pub low: f64,
    pub pre_price: Option<f64>,
    pub post_price: Option<f64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct YahooChartResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    chart: YahooChartBody,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct YahooChartBody {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    result: Vec<YahooChartResult>,
    error: Option<YahooChartErr>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct YahooChartErr {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    description: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct YahooChartResult {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    meta: YahooMeta,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct YahooMeta {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    symbol: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    currency: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    short_name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    long_name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    regular_market_price: f64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    previous_close: f64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    chart_previous_close: f64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    regular_market_day_high: f64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    regular_market_day_low: f64,
    pre_market_price: Option<f64>,
    post_market_price: Option<f64>,
}

fn deserialize_eastmoney_f64<'de, D>(deserializer: D) -> std::result::Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(val) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(0.0);
    };
    Ok(match val {
        serde_json::Value::Number(n) => n.as_f64().filter(|v| v.is_finite()).unwrap_or(0.0),
        serde_json::Value::String(s) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or(0.0),
        _ => 0.0,
    })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EastMoneyResp {
    data: Option<EastMoneyData>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EastMoneyData {
    #[serde(deserialize_with = "deserialize_eastmoney_f64")]
    f43: f64,
    #[serde(deserialize_with = "deserialize_eastmoney_f64")]
    f44: f64,
    #[serde(deserialize_with = "deserialize_eastmoney_f64")]
    f45: f64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    f57: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    f58: String,
    #[serde(deserialize_with = "deserialize_eastmoney_f64")]
    f60: f64,
    #[serde(deserialize_with = "deserialize_eastmoney_f64")]
    f169: f64,
    #[serde(deserialize_with = "deserialize_eastmoney_f64")]
    f170: f64,
}

async fn fetch_single_quote(
    http: &HttpClients,
    loc: Locale,
    q: &QuoteQuery,
) -> Result<MarketQuote> {
    let txt = MARKET_TEXT.get(loc);
    let url = format!(
        "{YAHOO_CHART_BASE}/{}?interval=1d&range=1d&includePrePost=true",
        percent_encode_component(&q.symbol)
    );
    let yahoo_res = fetch_public_json::<YahooChartResp>(
        http,
        &url,
        &[("User-Agent", BROWSER_UA), ("Accept", "application/json")],
    )
    .await
    .and_then(|payload| {
        if let Some(err) = payload.chart.error
            && !err.description.is_empty()
        {
            return Err(DomainError::not_found(err.description));
        }
        let first = payload.chart.result.into_iter().next().ok_or_else(|| {
            DomainError::not_found(i18n::render(txt.ticker_not_found, &[("sym", &q.symbol)]))
        })?;
        let m = first.meta;
        if !m.regular_market_price.is_finite() || m.regular_market_price <= 0.0 {
            return Err(DomainError::not_found(i18n::render(
                txt.no_quote,
                &[("sym", &q.symbol)],
            )));
        }
        let prev = if m.previous_close > 0.0 {
            m.previous_close
        } else {
            m.chart_previous_close
        };
        let (chg, pct) = if prev > 0.0 {
            let c = m.regular_market_price - prev;
            (c, c / prev * 100.0)
        } else {
            (0.0, 0.0)
        };
        let display = match q.display {
            Some(tbl) => (*tbl.get(loc)).to_string(),
            None if !m.short_name.is_empty() => m.short_name,
            None => m.long_name,
        };
        Ok(MarketQuote {
            symbol: if m.symbol.is_empty() {
                q.symbol.clone()
            } else {
                m.symbol
            },
            name: display,
            currency: m.currency,
            price: m.regular_market_price,
            change: chg,
            change_pct: pct,
            high: m.regular_market_day_high,
            low: m.regular_market_day_low,
            pre_price: m.pre_market_price,
            post_price: m.post_market_price,
        })
    });

    if yahoo_res.is_ok() || q.eastmoney_secid.is_empty() {
        return yahoo_res;
    }

    let em_url = format!(
        "{EASTMONEY_QUOTE_URL}?ut=fa5fd1943c7b386f172d6893dbfba10b&fltt=2&invt=2&fields=f57,f58,f43,f44,f45,f60,f169,f170&secid={}",
        percent_encode_component(&q.eastmoney_secid)
    );
    if let Ok(resp) =
        fetch_public_json::<EastMoneyResp>(http, &em_url, &[("User-Agent", BROWSER_UA)]).await
        && let Some(d) = resp.data
        && d.f43 > 0.0
    {
        let (chg, pct) = if d.f169 != 0.0 || d.f170 != 0.0 {
            (d.f169, d.f170)
        } else if d.f60 > 0.0 {
            let c = d.f43 - d.f60;
            (c, c / d.f60 * 100.0)
        } else {
            (0.0, 0.0)
        };
        let currency = if q.eastmoney_secid.starts_with("116.") {
            "HKD"
        } else {
            "CNY"
        };
        return Ok(MarketQuote {
            symbol: if d.f57.is_empty() {
                q.symbol.clone()
            } else {
                d.f57
            },
            name: if d.f58.is_empty() {
                q.display
                    .map_or_else(String::new, |tbl| (*tbl.get(loc)).to_string())
            } else {
                d.f58
            },
            currency: currency.to_string(),
            price: d.f43,
            change: chg,
            change_pct: pct,
            high: d.f44,
            low: d.f45,
            pre_price: None,
            post_price: None,
        });
    }
    yahoo_res
}

pub(crate) async fn fetch_quotes(
    http: &HttpClients,
    loc: Locale,
    queries: &[QuoteQuery],
) -> Result<Vec<MarketQuote>> {
    let futs: Vec<_> = queries
        .iter()
        .map(|q| fetch_single_quote(http, loc, q))
        .collect();
    let results = join_all(futs).await;
    let mut out = Vec::with_capacity(results.len());
    let mut first_err = None;
    for res in results {
        match res {
            Ok(q) => out.push(q),
            Err(e) if first_err.is_none() => first_err = Some(e),
            Err(_) => {}
        }
    }
    if out.is_empty()
        && let Some(e) = first_err
    {
        return Err(e);
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn decodes_yahoo_null_result_and_eastmoney_dashes() {
        let yahoo: YahooChartResp = serde_json::from_str(
            r#"{"chart":{"result":null,"error":{"description":"Not Found"}}}"#,
        )
        .unwrap();
        assert!(yahoo.chart.result.is_empty());
        assert_eq!(yahoo.chart.error.unwrap().description, "Not Found");

        let em: EastMoneyResp = serde_json::from_str(
            r#"{"data":{"f43":150.5,"f44":"-","f45":null,"f57":"00700","f58":"腾讯","f60":"149.0","f169":"-","f170":"-"}}"#,
        )
        .unwrap();
        let d = em.data.unwrap();
        assert!((d.f43 - 150.5).abs() < f64::EPSILON);
        assert_eq!(d.f44, 0.0);
        assert_eq!(d.f45, 0.0);
        assert!((d.f60 - 149.0).abs() < f64::EPSILON);
        assert_eq!(d.f169, 0.0);
        assert_eq!(d.f170, 0.0);
        assert_eq!(d.f57, "00700");
        assert_eq!(d.f58, "腾讯");
    }
}
