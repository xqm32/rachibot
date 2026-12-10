package command

import (
	"fmt"
	"math"
	"strconv"
	"strings"
	"unicode"

	"github.com/xqm32/rachibot/internal/i18n"
)

const (
	maxMarketQueries = 12
	maxEnrichTickers = 4
)

type quoteQuery struct {
	Raw            string
	Symbol         string
	DisplayName    string
	EastMoneySecID string
}

type marketQuote struct {
	Symbol    string
	Name      string
	Currency  string
	Price     float64
	PrevClose float64
	Change    float64
	ChangePct float64
	High      float64
	Low       float64
	PrePrice  *float64
	PostPrice *float64
}

type fxQuery struct {
	Amount float64
	From   string
	To     string
}

var quoteAliases = map[string]quoteQuery{
	"大盘":       {Symbol: "000001.SS", DisplayName: "上证指数", EastMoneySecID: "1.000001"},
	"上证":       {Symbol: "000001.SS", DisplayName: "上证指数", EastMoneySecID: "1.000001"},
	"上证指数":     {Symbol: "000001.SS", DisplayName: "上证指数", EastMoneySecID: "1.000001"},
	"sse":      {Symbol: "000001.SS", DisplayName: "上证指数", EastMoneySecID: "1.000001"},
	"深证":       {Symbol: "399001.SZ", DisplayName: "深证成指", EastMoneySecID: "0.399001"},
	"深证成指":     {Symbol: "399001.SZ", DisplayName: "深证成指", EastMoneySecID: "0.399001"},
	"创业板":      {Symbol: "399006.SZ", DisplayName: "创业板指", EastMoneySecID: "0.399006"},
	"创业板指":     {Symbol: "399006.SZ", DisplayName: "创业板指", EastMoneySecID: "0.399006"},
	"沪深300":    {Symbol: "000300.SS", DisplayName: "沪深300", EastMoneySecID: "1.000300"},
	"hs300":    {Symbol: "000300.SS", DisplayName: "沪深300", EastMoneySecID: "1.000300"},
	"纳指":       {Symbol: "^IXIC", DisplayName: "纳斯达克综合"},
	"nasdaq":   {Symbol: "^IXIC", DisplayName: "纳斯达克综合"},
	"ixic":     {Symbol: "^IXIC", DisplayName: "纳斯达克综合"},
	"标普":       {Symbol: "^GSPC", DisplayName: "标普500"},
	"标普500":    {Symbol: "^GSPC", DisplayName: "标普500"},
	"sp500":    {Symbol: "^GSPC", DisplayName: "标普500"},
	"spx":      {Symbol: "^GSPC", DisplayName: "标普500"},
	"道指":       {Symbol: "^DJI", DisplayName: "道琼斯"},
	"dow":      {Symbol: "^DJI", DisplayName: "道琼斯"},
	"dji":      {Symbol: "^DJI", DisplayName: "道琼斯"},
	"恒指":       {Symbol: "^HSI", DisplayName: "恒生指数"},
	"hsi":      {Symbol: "^HSI", DisplayName: "恒生指数"},
	"恒科":       {Symbol: "^HSTECH", DisplayName: "恒生科技"},
	"恒生科技":     {Symbol: "^HSTECH", DisplayName: "恒生科技"},
	"hstech":   {Symbol: "^HSTECH", DisplayName: "恒生科技"},
	"黄金":       {Symbol: "GC=F", DisplayName: "黄金期货"},
	"gold":     {Symbol: "GC=F", DisplayName: "黄金期货"},
	"xau":      {Symbol: "GC=F", DisplayName: "黄金期货"},
	"白银":       {Symbol: "SI=F", DisplayName: "白银期货"},
	"silver":   {Symbol: "SI=F", DisplayName: "白银期货"},
	"原油":       {Symbol: "CL=F", DisplayName: "WTI 原油"},
	"oil":      {Symbol: "CL=F", DisplayName: "WTI 原油"},
	"wti":      {Symbol: "CL=F", DisplayName: "WTI 原油"},
	"btc":      {Symbol: "BTC-USD", DisplayName: "Bitcoin"},
	"bitcoin":  {Symbol: "BTC-USD", DisplayName: "Bitcoin"},
	"eth":      {Symbol: "ETH-USD", DisplayName: "Ethereum"},
	"ethereum": {Symbol: "ETH-USD", DisplayName: "Ethereum"},
	"sol":      {Symbol: "SOL-USD", DisplayName: "Solana"},
	"doge":     {Symbol: "DOGE-USD", DisplayName: "Dogecoin"},
}

var supportedCurrencies = map[string]struct{}{
	"USD": {}, "CNY": {}, "HKD": {}, "TWD": {}, "JPY": {},
	"EUR": {}, "GBP": {}, "SGD": {}, "KRW": {}, "AUD": {},
	"CAD": {}, "CHF": {}, "NZD": {}, "MYR": {}, "THB": {},
	"VND": {}, "INR": {}, "RUB": {}, "BRL": {}, "MXN": {},
	"SEK": {}, "NOK": {}, "DKK": {}, "PLN": {}, "TRY": {},
	"AED": {}, "SAR": {},
}

func resolveQuoteSymbol(raw string) (quoteQuery, bool) {
	if !strings.HasPrefix(raw, "$") || len(raw) < 2 {
		return quoteQuery{}, false
	}
	body := strings.TrimSpace(raw[1:])
	if body == "" {
		return quoteQuery{}, false
	}

	lower := strings.ToLower(body)
	if alias, ok := quoteAliases[lower]; ok {
		alias.Raw = raw
		return alias, true
	}

	// Never treat dollar amounts like $100, $99.5 as tickers.
	if looksLikeNumericAmount(body) {
		return quoteQuery{}, false
	}

	if q, ok := resolveExplicitSuffixQuote(raw, body, lower); ok {
		return q, true
	}
	if q, ok := resolvePrefixedQuote(raw, body, lower); ok {
		return q, true
	}

	if len(body) == 5 && isASCIIAlnumDigitsOnly(body) {
		return quoteQuery{
			Raw:            raw,
			Symbol:         formatHKYahoo(body),
			EastMoneySecID: "116." + body,
		}, true
	}
	if len(body) == 6 && isASCIIAlnumDigitsOnly(body) {
		return aShareQuote(raw, body)
	}

	upper := strings.ToUpper(body)
	if isValidDirectSymbol(upper) {
		sym := strings.ReplaceAll(upper, ".", "-")
		if strings.ContainsAny(upper, "^=") {
			sym = upper
		}
		return quoteQuery{Raw: raw, Symbol: sym}, true
	}
	return quoteQuery{}, false
}

func resolveExplicitSuffixQuote(raw, body, lower string) (quoteQuery, bool) {
	base, ext, hasDot := strings.Cut(lower, ".")
	if !hasDot || base == "" {
		return quoteQuery{}, false
	}
	switch ext {
	case "hk":
		if !isASCIIAlnumDigitsOnly(base) || len(base) > 5 {
			return quoteQuery{}, false
		}
		padded := fmt.Sprintf("%05s", base)
		if padded == "00000" {
			return quoteQuery{}, false
		}
		return quoteQuery{
			Raw:            raw,
			Symbol:         formatHKYahoo(padded),
			EastMoneySecID: "116." + padded,
		}, true
	case "ss", "sh":
		if len(base) != 6 || !isASCIIAlnumDigitsOnly(base) {
			return quoteQuery{}, false
		}
		return quoteQuery{Raw: raw, Symbol: base + ".SS", EastMoneySecID: "1." + base}, true
	case "sz":
		if len(base) != 6 || !isASCIIAlnumDigitsOnly(base) {
			return quoteQuery{}, false
		}
		return quoteQuery{Raw: raw, Symbol: base + ".SZ", EastMoneySecID: "0." + base}, true
	case "bj":
		if len(base) != 6 || !isASCIIAlnumDigitsOnly(base) {
			return quoteQuery{}, false
		}
		return quoteQuery{Raw: raw, Symbol: base + ".BJ", EastMoneySecID: "0." + base}, true
	default:
		_ = body
		return quoteQuery{}, false
	}
}

func resolvePrefixedQuote(raw, body, lower string) (quoteQuery, bool) {
	switch {
	case len(lower) == 8 && (strings.HasPrefix(lower, "sh") || strings.HasPrefix(lower, "sz") || strings.HasPrefix(lower, "bj")):
		code := lower[2:]
		if !isASCIIAlnumDigitsOnly(code) {
			return quoteQuery{}, false
		}
		switch lower[:2] {
		case "sh":
			return quoteQuery{Raw: raw, Symbol: code + ".SS", EastMoneySecID: "1." + code}, true
		case "sz":
			return quoteQuery{Raw: raw, Symbol: code + ".SZ", EastMoneySecID: "0." + code}, true
		case "bj":
			return quoteQuery{Raw: raw, Symbol: code + ".BJ", EastMoneySecID: "0." + code}, true
		}
	case strings.HasPrefix(lower, "hk") && len(lower) >= 3 && len(lower) <= 7:
		code := lower[2:]
		if !isASCIIAlnumDigitsOnly(code) {
			return quoteQuery{}, false
		}
		padded := fmt.Sprintf("%05s", code)
		if padded == "00000" {
			return quoteQuery{}, false
		}
		return quoteQuery{Raw: raw, Symbol: formatHKYahoo(padded), EastMoneySecID: "116." + padded}, true
	case (strings.HasPrefix(lower, "us:") || strings.HasPrefix(lower, "us.")) && len(body) >= 4:
		ticker := strings.ToUpper(body[3:])
		if isValidUSTicker(ticker) {
			return quoteQuery{Raw: raw, Symbol: strings.ReplaceAll(ticker, ".", "-")}, true
		}
	}
	return quoteQuery{}, false
}

func aShareQuote(raw, code string) (quoteQuery, bool) {
	switch code[0] {
	case '6', '5', '9':
		if strings.HasPrefix(code, "920") {
			return quoteQuery{Raw: raw, Symbol: code + ".BJ", EastMoneySecID: "0." + code}, true
		}
		return quoteQuery{Raw: raw, Symbol: code + ".SS", EastMoneySecID: "1." + code}, true
	case '0', '1', '2', '3':
		return quoteQuery{Raw: raw, Symbol: code + ".SZ", EastMoneySecID: "0." + code}, true
	case '4', '8':
		return quoteQuery{Raw: raw, Symbol: code + ".BJ", EastMoneySecID: "0." + code}, true
	default:
		return quoteQuery{}, false
	}
}

func formatHKYahoo(padded5 string) string {
	trimmed := strings.TrimLeft(padded5, "0")
	for len(trimmed) < 4 {
		trimmed = "0" + trimmed
	}
	return trimmed + ".HK"
}

func looksLikeNumericAmount(s string) bool {
	cleaned := strings.ReplaceAll(s, ",", "")
	if cleaned == "" {
		return false
	}
	hasDot := false
	digits := 0
	for i := 0; i < len(cleaned); i++ {
		c := cleaned[i]
		if c >= '0' && c <= '9' {
			digits++
			continue
		}
		if c == '.' && !hasDot {
			hasDot = true
			continue
		}
		return false
	}
	if digits == 0 {
		return false
	}
	// Only 5-digit HK and 6-digit integer A-share codes are valid numeric tickers; 1..4 digits or decimals are amounts.
	return hasDot || len(cleaned) <= 4
}

func isASCIIAlnumDigitsOnly(s string) bool {
	if s == "" {
		return false
	}
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return false
		}
	}
	return true
}

func isValidUSTicker(s string) bool {
	if s == "" || len(s) > 7 {
		return false
	}
	base, suffix, hasSep := strings.Cut(s, ".")
	if !hasSep {
		base, suffix, hasSep = strings.Cut(s, "-")
	}
	if len(base) < 1 || len(base) > 5 {
		return false
	}
	for i := 0; i < len(base); i++ {
		if base[i] < 'A' || base[i] > 'Z' {
			return false
		}
	}
	if !hasSep {
		return true
	}
	if len(suffix) < 1 || len(suffix) > 3 {
		return false
	}
	for i := 0; i < len(suffix); i++ {
		if suffix[i] < 'A' || suffix[i] > 'Z' {
			return false
		}
	}
	return true
}

func isValidDirectSymbol(s string) bool {
	if isValidUSTicker(s) {
		return true
	}
	if strings.HasPrefix(s, "^") && len(s) >= 2 && len(s) <= 10 {
		for i := 1; i < len(s); i++ {
			c := s[i]
			if (c < 'A' || c > 'Z') && (c < '0' || c > '9') {
				return false
			}
		}
		return true
	}
	if strings.HasSuffix(s, "=F") || strings.HasSuffix(s, "=X") {
		base := s[:len(s)-2]
		if len(base) >= 2 && len(base) <= 8 {
			for i := 0; i < len(base); i++ {
				if base[i] < 'A' || base[i] > 'Z' {
					return false
				}
			}
			return true
		}
	}
	return false
}

func parseMarketQuery(msg string) ([]quoteQuery, bool) {
	fields := strings.Fields(msg)
	if len(fields) == 0 || len(fields) > maxMarketQueries {
		return nil, false
	}
	seen := make(map[string]struct{}, len(fields))
	out := make([]quoteQuery, 0, len(fields))
	for _, f := range fields {
		q, ok := resolveQuoteSymbol(f)
		if !ok {
			return nil, false
		}
		if _, dup := seen[q.Symbol]; dup {
			continue
		}
		seen[q.Symbol] = struct{}{}
		out = append(out, q)
	}
	return out, len(out) > 0
}

var shellEnvStopwords = map[string]struct{}{
	"PATH": {}, "HOME": {}, "USER": {}, "PWD": {}, "SHELL": {}, "TERM": {}, "LANG": {},
	"PORT": {}, "HOST": {}, "ENV": {}, "APP": {}, "NOW": {}, "KEY": {}, "URL": {},
	"API": {}, "SQL": {}, "LOG": {}, "DIR": {}, "TMP": {}, "VAR": {}, "SRC": {},
	"OUT": {}, "ERR": {}, "EOF": {}, "PID": {}, "UID": {}, "GID": {}, "IFS": {},
	"OPT": {}, "ARG": {}, "ARGS": {}, "VAL": {}, "DATA": {}, "TEST": {}, "PROD": {},
	"DEV": {}, "AUTH": {}, "JWT": {}, "AWS": {}, "GCP": {}, "CI": {}, "CD": {},
	"ID": {}, "OK": {}, "NO": {}, "YES": {}, "ALL": {}, "NEW": {}, "OLD": {},
	"MAX": {}, "MIN": {}, "SUM": {}, "AVG": {}, "LEN": {}, "NUM": {}, "STR": {},
	"INT": {}, "MAP": {}, "SET": {}, "GET": {}, "PUT": {}, "DEL": {}, "RUN": {},
	"END": {}, "TOP": {}, "BOT": {}, "DAY": {}, "TIME": {}, "DATE": {}, "YEAR": {},
	"NAME": {}, "TYPE": {}, "CODE": {}, "FILE": {}, "LINE": {}, "WORD": {}, "TEXT": {},
	"BODY": {}, "HEAD": {}, "ROOT": {}, "BASE": {}, "NODE": {}, "REDIS": {}, "TOKEN": {},
	"DEBUG": {}, "TRACE": {}, "LEVEL": {}, "LIMIT": {}, "COUNT": {}, "INDEX": {},
	"TOTAL": {}, "VALUE": {}, "STATE": {}, "STAGE": {}, "BUILD": {}, "IMAGE": {},
	"MODEL": {}, "GROUP": {}, "QUERY": {}, "TITLE": {}, "LABEL": {}, "ERROR": {},
	"WATCH": {}, "PROXY": {}, "CACHE": {}, "STORE": {}, "QUEUE": {}, "EVENT": {},
	"TOPIC": {}, "SCOPE": {}, "OWNER": {}, "ADMIN": {}, "GUEST": {}, "LOCAL": {},
	"CLOUD": {}, "EMAIL": {}, "PHONE": {}, "PRICE": {}, "SCORE": {}, "ORDER": {},
}

func stripMarkdownCodeSpans(s string) string {
	if !strings.ContainsRune(s, '`') {
		return s
	}
	var b strings.Builder
	b.Grow(len(s))
	for i := 0; i < len(s); {
		if strings.HasPrefix(s[i:], "```") {
			if end := strings.Index(s[i+3:], "```"); end >= 0 {
				i += 3 + end + 3
				b.WriteByte(' ')
				continue
			}
			break
		}
		if s[i] == '`' {
			end := -1
			for j := i + 1; j < len(s) && s[j] != '\n'; j++ {
				if s[j] == '`' {
					end = j
					break
				}
			}
			if end >= 0 {
				i = end + 1
				b.WriteByte(' ')
				continue
			}
		}
		b.WriteByte(s[i])
		i++
	}
	return b.String()
}

func extractMarketTokens(msg string, limit int) []quoteQuery {
	if limit <= 0 {
		limit = maxEnrichTickers
	}
	cleaned := stripMarkdownCodeSpans(msg)
	seen := make(map[string]struct{})
	var out []quoteQuery
	for f := range strings.FieldsSeq(cleaned) {
		lead := strings.TrimLeft(f, "([\"'「（【")
		if !strings.HasPrefix(lead, "$") {
			continue
		}
		tok := strings.TrimRight(lead, ",;!?，。！？）)】」]\"'.")
		body := strings.TrimSpace(tok[1:])
		if body == "" || strings.ContainsRune(body, '_') {
			continue
		}
		if _, isEnv := shellEnvStopwords[strings.ToUpper(body)]; isEnv {
			continue
		}
		q, ok := resolveQuoteSymbol(tok)
		if !ok {
			continue
		}
		if _, dup := seen[q.Symbol]; dup {
			continue
		}
		seen[q.Symbol] = struct{}{}
		out = append(out, q)
		if len(out) >= limit {
			break
		}
	}
	return out
}

var enQuoteDisplayNames = map[string]string{
	"000001.SS": "SSE Composite",
	"399001.SZ": "SZSE Component",
	"399006.SZ": "ChiNext",
	"000300.SS": "CSI 300",
	"^IXIC":     "NASDAQ Composite",
	"^GSPC":     "S&P 500",
	"^DJI":      "Dow Jones",
	"^HSI":      "Hang Seng",
	"^HSTECH":   "Hang Seng TECH",
	"GC=F":      "Gold Futures",
	"SI=F":      "Silver Futures",
	"CL=F":      "WTI Crude",
}

func formatMarketQuoteLines(loc i18n.Locale, quotes []marketQuote) string {
	blocks := make([]string, len(quotes))
	for i, q := range quotes {
		blocks[i] = formatMarketQuoteLocale(loc, q)
	}
	return strings.Join(blocks, "\n\n")
}

func formatMarketQuoteLocale(loc i18n.Locale, q marketQuote) string {
	trend := "➖"
	if q.Change > 0 {
		trend = "📈"
	} else if q.Change < 0 {
		trend = "📉"
	}
	name := q.Name
	if loc == i18n.En {
		if enName, ok := enQuoteDisplayNames[q.Symbol]; ok {
			name = enName
		}
	}
	if name == "" || strings.EqualFold(name, q.Symbol) {
		name = q.Symbol
	} else {
		name = fmt.Sprintf("%s (%s)", name, q.Symbol)
	}

	priceDigits := pricePrecision(q.Price)
	line1 := fmt.Sprintf("%s %s", trend, name)
	line2 := fmt.Sprintf("💵 %s %s · %+.2f (%+.2f%%)",
		formatFloatTrim(q.Price, priceDigits), q.Currency, q.Change, q.ChangePct)

	var details []string
	if q.High > 0 && q.Low > 0 {
		details = append(details, fmt.Sprintf(i18n.ByLocale(loc, "高 %s / 低 %s", "H %s / L %s"),
			formatFloatTrim(q.High, priceDigits), formatFloatTrim(q.Low, priceDigits)))
	}
	if q.PostPrice != nil && *q.PostPrice > 0 {
		base := q.Price
		if base > 0 {
			pct := (*q.PostPrice - base) / base * 100
			details = append(details, fmt.Sprintf(i18n.ByLocale(loc, "盘后 %s (%+.2f%%)", "After %s (%+.2f%%)"), formatFloatTrim(*q.PostPrice, priceDigits), pct))
		}
	} else if q.PrePrice != nil && *q.PrePrice > 0 {
		base := q.Price
		if base > 0 {
			pct := (*q.PrePrice - base) / base * 100
			details = append(details, fmt.Sprintf(i18n.ByLocale(loc, "盘前 %s (%+.2f%%)", "Pre %s (%+.2f%%)"), formatFloatTrim(*q.PrePrice, priceDigits), pct))
		}
	}
	if len(details) > 0 {
		return line1 + "\n" + line2 + "\n📊 " + strings.Join(details, " · ")
	}
	return line1 + "\n" + line2
}

func pricePrecision(p float64) int {
	abs := math.Abs(p)
	switch {
	case abs > 0 && abs < 1:
		return 4
	case abs >= 1 && abs < 10:
		return 3
	default:
		return 2
	}
}

func formatFloatTrim(v float64, decimals int) string {
	return fmt.Sprintf("%.*f", decimals, v)
}

func parseFXQuery(msg string) (fxQuery, bool) {
	trimmed := strings.TrimSpace(msg)
	if trimmed == "" {
		return fxQuery{}, false
	}

	explicitFX := false
	body := trimmed
	if rest, ok := matchWord(trimmed, "fx"); ok {
		explicitFX = true
		body = rest
	}

	fields := strings.Fields(body)
	if len(fields) == 0 {
		return fxQuery{}, false
	}

	// Expand compact "<amount><currency>" like "100usd".
	expanded := make([]string, 0, len(fields)+1)
	for i, f := range fields {
		if i == 0 {
			if amtStr, curStr, ok := splitAmountCurrency(f); ok {
				expanded = append(expanded, amtStr, curStr)
				continue
			}
		}
		expanded = append(expanded, f)
	}
	fields = expanded

	amt := 1.0
	hasAmount := false
	if parsedAmt, err := strconv.ParseFloat(strings.ReplaceAll(fields[0], ",", ""), 64); err == nil && parsedAmt > 0 && !math.IsNaN(parsedAmt) && !math.IsInf(parsedAmt, 0) {
		amt = parsedAmt
		hasAmount = true
		fields = fields[1:]
	}

	// Without explicit "fx" prefix, require an explicit numeric amount to avoid colliding with single words.
	if !explicitFX && !hasAmount {
		return fxQuery{}, false
	}
	if len(fields) == 0 {
		return fxQuery{}, false
	}

	from := strings.ToUpper(fields[0])
	if _, ok := supportedCurrencies[from]; !ok {
		return fxQuery{}, false
	}

	var to string
	rest := fields[1:]
	if len(rest) > 0 && (strings.EqualFold(rest[0], "to") || rest[0] == "->" || rest[0] == "=") {
		rest = rest[1:]
		if len(rest) == 0 {
			return fxQuery{}, false
		}
	}
	switch len(rest) {
	case 0:
		if from == "CNY" {
			to = "USD"
		} else {
			to = "CNY"
		}
	case 1:
		cand := strings.ToUpper(rest[0])
		if _, ok := supportedCurrencies[cand]; !ok {
			return fxQuery{}, false
		}
		to = cand
	default:
		return fxQuery{}, false
	}

	return fxQuery{Amount: amt, From: from, To: to}, true
}

func splitAmountCurrency(s string) (amt, cur string, ok bool) {
	splitAt := 0
	for i, r := range s {
		if unicode.IsDigit(r) || r == '.' || r == ',' {
			splitAt = i + 1
			continue
		}
		break
	}
	if splitAt == 0 || splitAt >= len(s) {
		return "", "", false
	}
	return s[:splitAt], s[splitAt:], true
}

func formatFXResult(q fxQuery, rate float64, updatedDate string) string {
	converted := q.Amount * rate
	line1 := fmt.Sprintf("💱 %s %s = %s %s",
		strconv.FormatFloat(q.Amount, 'f', -1, 64), q.From,
		formatFloatTrim(converted, pricePrecision(converted)), q.To,
	)
	line2 := fmt.Sprintf("📈 1 %s = %.4f %s", q.From, rate, q.To)
	if updatedDate != "" {
		line2 += " (" + updatedDate + ")"
	}
	return line1 + "\n" + line2
}
