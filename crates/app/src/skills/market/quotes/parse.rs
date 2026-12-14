//! Ticker resolution, alias mapping, inline `$TOKEN` extraction, and display precision helpers.

use std::collections::HashSet;

use rb_core::i18n::LocaleTable;

const MAX_MARKET_QUERIES: usize = 12;

#[derive(Debug, Clone)]
pub(crate) struct QuoteQuery {
    pub symbol: String,
    pub display: Option<&'static LocaleTable<&'static str>>,
    pub eastmoney_secid: String,
}

impl PartialEq for QuoteQuery {
    fn eq(&self, other: &Self) -> bool {
        self.symbol == other.symbol && self.eastmoney_secid == other.eastmoney_secid
    }
}

impl Eq for QuoteQuery {}

static LABEL_SSE: LocaleTable<&str> = LocaleTable {
    zh: &"上证指数",
    en: &"SSE Composite",
};
static LABEL_SZSE: LocaleTable<&str> = LocaleTable {
    zh: &"深证成指",
    en: &"SZSE Component",
};
static LABEL_CHINEXT: LocaleTable<&str> = LocaleTable {
    zh: &"创业板指",
    en: &"ChiNext",
};
static LABEL_CSI300: LocaleTable<&str> = LocaleTable {
    zh: &"沪深300",
    en: &"CSI 300",
};
static LABEL_NASDAQ: LocaleTable<&str> = LocaleTable {
    zh: &"纳斯达克综合",
    en: &"NASDAQ Composite",
};
static LABEL_SP500: LocaleTable<&str> = LocaleTable {
    zh: &"标普500",
    en: &"S&P 500",
};
static LABEL_DOW: LocaleTable<&str> = LocaleTable {
    zh: &"道琼斯",
    en: &"Dow Jones",
};
static LABEL_HSI: LocaleTable<&str> = LocaleTable {
    zh: &"恒生指数",
    en: &"Hang Seng",
};
static LABEL_HSTECH: LocaleTable<&str> = LocaleTable {
    zh: &"恒生科技",
    en: &"Hang Seng TECH",
};
static LABEL_GOLD: LocaleTable<&str> = LocaleTable {
    zh: &"黄金期货",
    en: &"Gold Futures",
};
static LABEL_SILVER: LocaleTable<&str> = LocaleTable {
    zh: &"白银期货",
    en: &"Silver Futures",
};
static LABEL_OIL: LocaleTable<&str> = LocaleTable {
    zh: &"WTI 原油",
    en: &"WTI Crude",
};
static LABEL_BTC: LocaleTable<&str> = LocaleTable {
    zh: &"Bitcoin",
    en: &"Bitcoin",
};
static LABEL_ETH: LocaleTable<&str> = LocaleTable {
    zh: &"Ethereum",
    en: &"Ethereum",
};
static LABEL_SOL: LocaleTable<&str> = LocaleTable {
    zh: &"Solana",
    en: &"Solana",
};
static LABEL_DOGE: LocaleTable<&str> = LocaleTable {
    zh: &"Dogecoin",
    en: &"Dogecoin",
};

fn lookup_alias(lower: &str) -> Option<QuoteQuery> {
    let (sym, disp, em) = match lower {
        "大盘" | "上证" | "上证指数" | "sse" => ("000001.SS", &LABEL_SSE, "1.000001"),
        "深证" | "深证成指" => ("399001.SZ", &LABEL_SZSE, "0.399001"),
        "创业板" | "创业板指" => ("399006.SZ", &LABEL_CHINEXT, "0.399006"),
        "沪深300" | "hs300" => ("000300.SS", &LABEL_CSI300, "1.000300"),
        "纳指" | "nasdaq" | "ixic" => ("^IXIC", &LABEL_NASDAQ, ""),
        "标普" | "标普500" | "sp500" | "spx" => ("^GSPC", &LABEL_SP500, ""),
        "道指" | "dow" | "dji" => ("^DJI", &LABEL_DOW, ""),
        "恒指" | "hsi" => ("^HSI", &LABEL_HSI, ""),
        "恒科" | "恒生科技" | "hstech" => ("^HSTECH", &LABEL_HSTECH, ""),
        "黄金" | "gold" | "xau" => ("GC=F", &LABEL_GOLD, ""),
        "白银" | "silver" => ("SI=F", &LABEL_SILVER, ""),
        "原油" | "oil" | "wti" => ("CL=F", &LABEL_OIL, ""),
        "btc" | "bitcoin" => ("BTC-USD", &LABEL_BTC, ""),
        "eth" | "ethereum" => ("ETH-USD", &LABEL_ETH, ""),
        "sol" => ("SOL-USD", &LABEL_SOL, ""),
        "doge" => ("DOGE-USD", &LABEL_DOGE, ""),
        _ => return None,
    };
    Some(QuoteQuery {
        symbol: sym.to_string(),
        display: Some(disp),
        eastmoney_secid: em.to_string(),
    })
}

fn plain_quote(symbol: String, eastmoney_secid: String) -> QuoteQuery {
    QuoteQuery {
        symbol,
        display: None,
        eastmoney_secid,
    }
}

fn format_hk_yahoo(padded5: &str) -> String {
    let trimmed = padded5.trim_start_matches('0');
    format!("{trimmed:0>4}.HK")
}

fn a_share_quote(code: &str) -> Option<QuoteQuery> {
    let p3 = code.get(..3)?;
    let (suffix, sec_prefix) = match p3 {
        "600" | "601" | "603" | "605" | "688" | "689" | "510" | "511" | "512" | "513" | "514"
        | "515" | "516" | "517" | "518" | "560" | "561" | "562" | "563" | "588" => (".SS", "1."),
        "900" if code != "900000" => (".SS", "1."),
        "000" | "001" | "002" | "003" | "159" | "300" | "301" => (".SZ", "0."),
        "200" if code != "200000" => (".SZ", "0."),
        "430" | "920" => (".BJ", "0."),
        p if ("830"..="839").contains(&p) || ("870"..="879").contains(&p) => (".BJ", "0."),
        _ => return None,
    };
    Some(plain_quote(
        format!("{code}{suffix}"),
        format!("{sec_prefix}{code}"),
    ))
}

fn looks_like_numeric_amount(s: &str) -> bool {
    let cleaned = s.replace(',', "");
    if cleaned.is_empty() {
        return false;
    }
    let mut has_dot = false;
    let mut digits = 0;
    for b in cleaned.bytes() {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b == b'.' && !has_dot {
            has_dot = true;
        } else {
            return false;
        }
    }
    digits > 0 && (has_dot || cleaned.len() <= 4)
}

fn is_valid_us_ticker(s: &str) -> bool {
    if s.is_empty() || s.len() > 10 {
        return false;
    }
    let (base, suffix) = match s.split_once('.').or_else(|| s.split_once('-')) {
        Some((b, suf)) => (b, Some(suf)),
        None => (s, None),
    };
    if !(1..=5).contains(&base.len()) || !base.bytes().all(|b| b.is_ascii_uppercase()) {
        return false;
    }
    match suffix {
        Some(suf) => (1..=4).contains(&suf.len()) && suf.bytes().all(|b| b.is_ascii_uppercase()),
        None => true,
    }
}

fn is_valid_direct_symbol(s: &str) -> bool {
    if is_valid_us_ticker(s) {
        return true;
    }
    if let Some(rest) = s.strip_prefix('^') {
        return !rest.is_empty()
            && rest.len() <= 9
            && rest
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    }
    if let Some(base) = s.strip_suffix("=F").or_else(|| s.strip_suffix("=X")) {
        return (2..=8).contains(&base.len()) && base.bytes().all(|b| b.is_ascii_uppercase());
    }
    false
}

pub(crate) fn resolve_quote_symbol(raw: &str) -> Option<QuoteQuery> {
    let body = raw.strip_prefix('$')?.trim();
    if body.is_empty() {
        return None;
    }
    let lower = body.to_ascii_lowercase();
    if let Some(q) = lookup_alias(&lower) {
        return Some(q);
    }
    if looks_like_numeric_amount(body) {
        return None;
    }

    if let Some((base, ext)) = lower.split_once('.')
        && !base.is_empty()
    {
        match ext {
            "hk" if base.len() <= 5 && base.bytes().all(|b| b.is_ascii_digit()) => {
                let padded = format!("{base:0>5}");
                if padded != "00000" {
                    return Some(plain_quote(
                        format_hk_yahoo(&padded),
                        format!("116.{padded}"),
                    ));
                }
            }
            "ss" | "sh" if base.len() == 6 && base.bytes().all(|b| b.is_ascii_digit()) => {
                return Some(plain_quote(format!("{base}.SS"), format!("1.{base}")));
            }
            "sz" | "bj" if base.len() == 6 && base.bytes().all(|b| b.is_ascii_digit()) => {
                return Some(plain_quote(
                    format!("{base}.{}", ext.to_ascii_uppercase()),
                    format!("0.{base}"),
                ));
            }
            _ => {}
        }
    }

    if lower.len() == 8
        && let (Some(prefix), Some(code)) = (lower.get(..2), lower.get(2..))
        && code.bytes().all(|b| b.is_ascii_digit())
        && matches!(prefix, "sh" | "sz" | "bj")
    {
        let (suf, em) = match prefix {
            "sh" => (".SS", "1."),
            "sz" => (".SZ", "0."),
            _ => (".BJ", "0."),
        };
        return Some(plain_quote(format!("{code}{suf}"), format!("{em}{code}")));
    }
    if let Some(code) = lower.strip_prefix("hk")
        && (1..=5).contains(&code.len())
        && code.bytes().all(|b| b.is_ascii_digit())
    {
        let padded = format!("{code:0>5}");
        if padded != "00000" {
            return Some(plain_quote(
                format_hk_yahoo(&padded),
                format!("116.{padded}"),
            ));
        }
    }
    if let Some(rest) = lower
        .strip_prefix("us:")
        .or_else(|| lower.strip_prefix("us."))
        && !rest.is_empty()
    {
        let ticker = rest.to_ascii_uppercase();
        if is_valid_us_ticker(&ticker) {
            return Some(plain_quote(ticker.replace('.', "-"), String::new()));
        }
    }

    if body.len() == 5
        && body.bytes().all(|b| b.is_ascii_digit())
        && matches!(body.as_bytes().first(), Some(b'0' | b'8'))
        && body != "00000"
        && body != "80000"
    {
        return Some(plain_quote(format_hk_yahoo(body), format!("116.{body}")));
    }
    if body.len() == 6 && body.bytes().all(|b| b.is_ascii_digit()) {
        return a_share_quote(body);
    }

    let upper = body.to_ascii_uppercase();
    if is_valid_direct_symbol(&upper) {
        let sym = if upper.contains(['^', '=']) {
            upper
        } else {
            upper.replace('.', "-")
        };
        return Some(plain_quote(sym, String::new()));
    }
    None
}

fn strip_code_and_math(msg: &str) -> String {
    let bytes = msg.as_bytes();
    let mut out = String::with_capacity(msg.len());
    let mut i = 0;

    while i < bytes.len() {
        let rest = msg.get(i..).unwrap_or("");
        if rest.starts_with("\\$") {
            out.push(' ');
            i += 2;
            continue;
        }
        if rest.starts_with("\\[")
            && let Some(rel) = msg.get(i + 2..).and_then(|s| s.find("\\]"))
        {
            out.push(' ');
            i += 2 + rel + 2;
            continue;
        }
        if rest.starts_with("\\(")
            && let Some(rel) = msg.get(i + 2..).and_then(|s| s.find("\\)"))
        {
            out.push(' ');
            i += 2 + rel + 2;
            continue;
        }
        if bytes[i] == b'`' {
            let tick_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let delim = msg.get(i..i + tick_len).unwrap_or("");
            if !delim.is_empty()
                && let Some(rel) = msg.get(i + tick_len..).and_then(|s| s.find(delim))
            {
                out.push(' ');
                i += tick_len + rel + tick_len;
                while tick_len >= 3 && i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                continue;
            }
            if tick_len >= 3 {
                out.push(' ');
                break;
            }
            out.push(' ');
            i += tick_len;
            continue;
        }
        if rest.starts_with("$$") {
            let mut j = i + 2;
            let mut closed = None;
            while j + 1 < bytes.len() {
                if bytes[j] == b'\\' {
                    let ch_len = msg
                        .get(j + 1..)
                        .and_then(|s| s.chars().next())
                        .map_or(0, char::len_utf8);
                    j += 1 + ch_len;
                    continue;
                }
                if bytes[j] == b'$' && bytes[j + 1] == b'$' {
                    closed = Some(j + 2);
                    break;
                }
                j += 1;
            }
            if let Some(end) = closed {
                out.push(' ');
                i = end;
            } else {
                out.push(' ');
                i += 2;
            }
            continue;
        }
        if bytes[i] == b'$'
            && msg
                .get(i + 1..)
                .and_then(|s| s.chars().next())
                .is_some_and(|c| c != '$' && !c.is_whitespace())
        {
            let mut j = i + 1;
            let mut closed = None;
            while j < bytes.len() {
                if bytes[j] >= 0x80 {
                    let ch_len = msg
                        .get(j..)
                        .and_then(|s| s.chars().next())
                        .map_or(1, char::len_utf8);
                    j += ch_len;
                    continue;
                }
                if bytes[j] == b'`'
                    || (bytes[j] == b'\n' && msg.get(j..).is_some_and(|s| s.starts_with("\n\n")))
                    || (bytes[j] == b'\r'
                        && msg.get(j..).is_some_and(|s| s.starts_with("\r\n\r\n")))
                {
                    break;
                }
                if bytes[j] == b'\\' {
                    let ch_len = msg
                        .get(j + 1..)
                        .and_then(|s| s.chars().next())
                        .map_or(0, char::len_utf8);
                    j += 1 + ch_len;
                    continue;
                }
                if bytes[j] == b'$' {
                    if j + 1 < bytes.len() && bytes[j + 1] == b'$' {
                        break;
                    }
                    let content = msg.get(i + 1..j).unwrap_or("");
                    let prev_ok = msg
                        .get(..j)
                        .and_then(|s| s.chars().next_back())
                        .is_some_and(|c| !c.is_whitespace());
                    let next_ok = match msg.get(j + 1..).and_then(|s| s.chars().next()) {
                        None => true,
                        Some(c) if !c.is_alphanumeric() => true,
                        Some(c) if !c.is_ascii() => content.bytes().any(|b| {
                            matches!(
                                b,
                                b'\\'
                                    | b'^'
                                    | b'_'
                                    | b'='
                                    | b'+'
                                    | b'*'
                                    | b'/'
                                    | b'<'
                                    | b'>'
                                    | b'{'
                                    | b'}'
                            )
                        }),
                        Some(_) => false,
                    };
                    if prev_ok
                        && next_ok
                        && !content
                            .chars()
                            .any(|c| matches!(c, '。' | '！' | '？' | '；'))
                    {
                        closed = Some(j + 1);
                    }
                    break;
                }
                j += 1;
            }
            if let Some(end) = closed {
                out.push(' ');
                i = end;
                continue;
            }
        }

        let Some(ch) = rest.chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_shell_env_var(body: &str) -> bool {
    matches!(
        body,
        "HOME"
            | "PATH"
            | "USER"
            | "SHELL"
            | "PWD"
            | "TERM"
            | "LANG"
            | "HOST"
            | "PORT"
            | "UID"
            | "GID"
            | "EUID"
            | "PPID"
            | "IFS"
            | "ENV"
            | "PS1"
            | "PS2"
            | "PS3"
            | "PS4"
            | "TMP"
            | "TEMP"
            | "SHLVL"
            | "LINES"
            | "COLS"
            | "MAIL"
            | "TTY"
            | "PID"
            | "XDG"
            | "DIR"
            | "FILE"
            | "KEY"
            | "TOKEN"
            | "URL"
            | "URI"
            | "VAR"
            | "ARGS"
            | "ARGV"
    )
}

const CJK_TICKER_ALIASES: &[&str] = &[
    "恒生科技",
    "上证指数",
    "深证成指",
    "创业板指",
    "沪深300",
    "标普500",
    "创业板",
    "大盘",
    "上证",
    "深证",
    "纳指",
    "标普",
    "道指",
    "恒指",
    "恒科",
    "黄金",
    "白银",
    "原油",
];

pub(crate) fn extract_market_tokens(msg: &str, limit: usize) -> Vec<QuoteQuery> {
    if limit == 0 {
        return Vec::new();
    }
    let scrubbed = strip_code_and_math(msg);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (idx, _) in scrubbed.match_indices('$') {
        if idx > 0
            && scrubbed
                .get(..idx)
                .and_then(|s| s.chars().next_back())
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '\\'))
        {
            continue;
        }
        let after = scrubbed.get(idx + 1..).unwrap_or("");
        let Some(&first) = after.as_bytes().first() else {
            continue;
        };
        let body = if first.is_ascii() {
            let ab = after.as_bytes();
            let mut end = 0;
            while end < ab.len()
                && (ab[end].is_ascii_alphanumeric()
                    || matches!(ab[end], b'.' | b'-' | b'^' | b'=' | b':' | b'_')
                    || (ab[end] == b',' && ab.get(end + 1).is_some_and(u8::is_ascii_digit)))
            {
                end += 1;
            }
            let cand = after
                .get(..end)
                .unwrap_or("")
                .trim_end_matches(['.', '-', ':']);
            if cand.is_empty()
                || cand.contains(',')
                || cand.bytes().any(|b| b.is_ascii_lowercase())
                || is_shell_env_var(cand)
            {
                continue;
            }
            cand
        } else {
            let Some(&matched) = CJK_TICKER_ALIASES
                .iter()
                .find(|&&alias| after.starts_with(alias))
            else {
                continue;
            };
            matched
        };
        let Some(tok) = scrubbed.get(idx..idx + 1 + body.len()) else {
            continue;
        };
        if let Some(q) = resolve_quote_symbol(tok)
            && seen.insert(q.symbol.clone())
        {
            out.push(q);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

pub(crate) fn parse_market_query(msg: &str) -> Option<Vec<QuoteQuery>> {
    let fields: Vec<&str> = msg.split_whitespace().collect();
    if fields.is_empty() || fields.len() > MAX_MARKET_QUERIES {
        return None;
    }
    let mut seen = HashSet::with_capacity(fields.len());
    let mut out = Vec::with_capacity(fields.len());
    for f in fields {
        let q = resolve_quote_symbol(f)?;
        if seen.insert(q.symbol.clone()) {
            out.push(q);
        }
    }
    (!out.is_empty()).then_some(out)
}

pub(crate) fn price_precision(p: f64) -> usize {
    let abs = p.abs();
    if abs > 0.0 && abs < 0.0001 {
        8
    } else if abs > 0.0 && abs < 0.01 {
        6
    } else if abs > 0.0 && abs < 1.0 {
        4
    } else if (1.0..10.0).contains(&abs) {
        3
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::extract_market_tokens;

    #[test]
    fn extract_market_tokens_ignores_code_latex_lowercase_and_env_vars() {
        let msg = "Compare $NVDA and $AAPL ($100,000), skip $nvda $btc $HOME $PATH $USER $DB_PATH, \
                   ignore `$TSLA` and ```\n$MSFT\n```, ignore $x + y$ and $$\\$AMD + E$$.";
        let got: Vec<String> = extract_market_tokens(msg, 8)
            .into_iter()
            .map(|q| q.symbol)
            .collect();
        assert_eq!(got, vec!["NVDA", "AAPL"]);
    }

    #[test]
    fn extract_market_tokens_keeps_hk_ashare_and_preserves_multi_ticker_lines() {
        let msg = "看下 $00700 和 $600519！另外看下$黄金与 $BTC 如何？公式 \\(a + b = $X\\) 不算。";
        let got: Vec<String> = extract_market_tokens(msg, 8)
            .into_iter()
            .map(|q| q.symbol)
            .collect();
        assert_eq!(got, vec!["0700.HK", "600519.SS", "GC=F", "BTC-USD"]);
    }
}
