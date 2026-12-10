package command

import (
	"crypto/sha256"
	"crypto/sha512"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"fmt"
	"hash/crc32"
	"math"
	"math/big"
	"net/netip"
	"strconv"
	"strings"
	"time"
	"unicode"

	"github.com/google/uuid"
	"github.com/xqm32/rachibot/internal/model"
)

// ---------- Safe TDOP (Pratt) Calculator ----------

const (
	maxCalcTokens = 1024
	maxCalcDepth  = 64
)

type calcTokKind uint8

const (
	tokEOF calcTokKind = iota
	tokNum
	tokIdent
	tokPlus
	tokMinus
	tokMul
	tokDiv
	tokMod
	tokPow
	tokBang
	tokBitAnd
	tokBitOr
	tokShl
	tokShr
	tokComma
	tokLParen
	tokRParen
)

type calcToken struct {
	kind calcTokKind
	val  float64
	text string
}

var unitMultipliers = []struct {
	suffix string
	factor float64
}{
	{"tib", 1024 * 1024 * 1024 * 1024},
	{"gib", 1024 * 1024 * 1024},
	{"mib", 1024 * 1024},
	{"kib", 1024},
	{"tb", 1e12},
	{"gb", 1e9},
	{"mb", 1e6},
	{"kb", 1e3},
}

func tokenizeCalc(src string) ([]calcToken, error) {
	var tokens []calcToken
	push := func(tok calcToken) error {
		if len(tokens) >= maxCalcTokens {
			return fmt.Errorf("表达式过长（最多 %d 个词法单元）", maxCalcTokens)
		}
		tokens = append(tokens, tok)
		return nil
	}

	i := 0
	for i < len(src) {
		ch := src[i]
		if unicode.IsSpace(rune(ch)) {
			i++
			continue
		}
		switch ch {
		case '+':
			if err := push(calcToken{kind: tokPlus}); err != nil {
				return nil, err
			}
			i++
		case '-':
			if err := push(calcToken{kind: tokMinus}); err != nil {
				return nil, err
			}
			i++
		case '*':
			if i+1 < len(src) && src[i+1] == '*' {
				if err := push(calcToken{kind: tokPow}); err != nil {
					return nil, err
				}
				i += 2
			} else {
				if err := push(calcToken{kind: tokMul}); err != nil {
					return nil, err
				}
				i++
			}
		case '/':
			if err := push(calcToken{kind: tokDiv}); err != nil {
				return nil, err
			}
			i++
		case '%':
			if err := push(calcToken{kind: tokMod}); err != nil {
				return nil, err
			}
			i++
		case '^':
			if err := push(calcToken{kind: tokPow}); err != nil {
				return nil, err
			}
			i++
		case '!':
			if err := push(calcToken{kind: tokBang}); err != nil {
				return nil, err
			}
			i++
		case '&':
			if err := push(calcToken{kind: tokBitAnd}); err != nil {
				return nil, err
			}
			i++
		case '|':
			if err := push(calcToken{kind: tokBitOr}); err != nil {
				return nil, err
			}
			i++
		case '<':
			if i+1 < len(src) && src[i+1] == '<' {
				if err := push(calcToken{kind: tokShl}); err != nil {
					return nil, err
				}
				i += 2
			} else {
				return nil, fmt.Errorf("unexpected character %q", ch)
			}
		case '>':
			if i+1 < len(src) && src[i+1] == '>' {
				if err := push(calcToken{kind: tokShr}); err != nil {
					return nil, err
				}
				i += 2
			} else {
				return nil, fmt.Errorf("unexpected character %q", ch)
			}
		case ',':
			if err := push(calcToken{kind: tokComma}); err != nil {
				return nil, err
			}
			i++
		case '(':
			if err := push(calcToken{kind: tokLParen}); err != nil {
				return nil, err
			}
			i++
		case ')':
			if err := push(calcToken{kind: tokRParen}); err != nil {
				return nil, err
			}
			i++
		default:
			switch {
			case isCalcDigit(ch) || (ch == '.' && i+1 < len(src) && isCalcDigit(src[i+1])):
				val, nextIdx, err := scanCalcNumber(src, i)
				if err != nil {
					return nil, err
				}
				i = nextIdx
				for _, u := range unitMultipliers {
					if len(src)-i >= len(u.suffix) && strings.EqualFold(src[i:i+len(u.suffix)], u.suffix) {
						nextAfter := i + len(u.suffix)
						if nextAfter == len(src) || !isIdentChar(src[nextAfter]) {
							val *= u.factor
							i = nextAfter
							break
						}
					}
				}
				if err := push(calcToken{kind: tokNum, val: val}); err != nil {
					return nil, err
				}
			case isIdentStart(ch):
				start := i
				for i < len(src) && isIdentChar(src[i]) {
					i++
				}
				if err := push(calcToken{kind: tokIdent, text: strings.ToLower(src[start:i])}); err != nil {
					return nil, err
				}
			default:
				return nil, fmt.Errorf("unexpected character %q", ch)
			}
		}
	}
	tokens = append(tokens, calcToken{kind: tokEOF})
	return tokens, nil
}

func isCalcDigit(b byte) bool {
	return b >= '0' && b <= '9'
}

func isIdentStart(b byte) bool {
	return (b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z') || b == '_'
}

func isIdentChar(b byte) bool {
	return isIdentStart(b) || isCalcDigit(b)
}

func scanCalcNumber(src string, start int) (float64, int, error) {
	if start+2 <= len(src) && src[start] == '0' {
		switch src[start+1] {
		case 'x', 'X', 'b', 'B', 'o', 'O':
			end := start + 2
			for end < len(src) {
				c := src[end]
				if isCalcDigit(c) || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F') || c == '_' {
					end++
					continue
				}
				break
			}
			n, err := strconv.ParseInt(src[start:end], 0, 64)
			if err != nil {
				return 0, 0, fmt.Errorf("invalid integer literal %q", src[start:end])
			}
			return float64(n), end, nil
		}
	}

	end := start
	hasDot := false
	hasExp := false
	for end < len(src) {
		c := src[end]
		switch {
		case isCalcDigit(c) || c == '_':
			end++
		case c == '.' && !hasDot && !hasExp:
			hasDot = true
			end++
		case (c == 'e' || c == 'E') && !hasExp:
			if end+1 < len(src) && (src[end+1] == '+' || src[end+1] == '-' || isCalcDigit(src[end+1])) {
				hasExp = true
				end++
				if src[end] == '+' || src[end] == '-' {
					end++
				}
			} else {
				return finishFloatToken(src, start, end)
			}
		default:
			return finishFloatToken(src, start, end)
		}
	}
	return finishFloatToken(src, start, end)
}

func finishFloatToken(src string, start, end int) (float64, int, error) {
	raw := strings.ReplaceAll(src[start:end], "_", "")
	v, err := strconv.ParseFloat(raw, 64)
	if err != nil {
		return 0, 0, fmt.Errorf("invalid number %q", src[start:end])
	}
	return v, end, nil
}

type calcParser struct {
	tokens []calcToken
	pos    int
	depth  int
}

func (p *calcParser) peek() calcToken {
	return p.tokens[p.pos]
}

func (p *calcParser) next() calcToken {
	tok := p.tokens[p.pos]
	p.pos++
	return tok
}

const (
	bpBitOr   = 10
	bpBitAnd  = 20
	bpShift   = 30
	bpAdd     = 40
	bpMul     = 50
	bpUnary   = 60
	bpPow     = 70
	bpPostfix = 80
)

func infixBindingPower(k calcTokKind) int {
	switch k {
	case tokBitOr:
		return bpBitOr
	case tokBitAnd:
		return bpBitAnd
	case tokShl, tokShr:
		return bpShift
	case tokPlus, tokMinus:
		return bpAdd
	case tokMul, tokDiv, tokMod:
		return bpMul
	case tokPow:
		return bpPow
	case tokBang:
		return bpPostfix
	default:
		return 0
	}
}

func (p *calcParser) parseExpr(minBP int) (float64, error) {
	p.depth++
	if p.depth > maxCalcDepth {
		return 0, model.ErrBadInput("表达式嵌套过深（最多 64 层）")
	}
	defer func() { p.depth-- }()

	left, err := p.nud()
	if err != nil {
		return 0, err
	}
	for {
		lbp := infixBindingPower(p.peek().kind)
		if lbp <= minBP {
			break
		}
		op := p.next()
		left, err = p.led(op, left, lbp)
		if err != nil {
			return 0, err
		}
	}
	return left, nil
}

func (p *calcParser) nud() (float64, error) {
	tok := p.next()
	switch tok.kind {
	case tokNum:
		return tok.val, nil
	case tokPlus:
		return p.parseExpr(bpUnary)
	case tokMinus:
		v, err := p.parseExpr(bpUnary)
		if err != nil {
			return 0, err
		}
		return -v, nil
	case tokLParen:
		v, err := p.parseExpr(0)
		if err != nil {
			return 0, err
		}
		if p.next().kind != tokRParen {
			return 0, model.ErrBadInput("缺少右括号 )")
		}
		return v, nil
	case tokIdent:
		if p.peek().kind == tokLParen {
			p.next()
			var args []float64
			if p.peek().kind != tokRParen {
				for {
					arg, err := p.parseExpr(0)
					if err != nil {
						return 0, err
					}
					args = append(args, arg)
					if p.peek().kind != tokComma {
						break
					}
					p.next()
				}
			}
			if p.next().kind != tokRParen {
				return 0, model.ErrBadInput("缺少右括号 )")
			}
			return evalCalcFunc(tok.text, args)
		}
		switch tok.text {
		case "pi":
			return math.Pi, nil
		case "e":
			return math.E, nil
		default:
			return 0, model.ErrBadInput("未知常量或标识符：" + tok.text)
		}
	default:
		return 0, model.ErrBadInput("表达式语法有误，请检查运算符或括号")
	}
}

func (p *calcParser) led(op calcToken, left float64, lbp int) (float64, error) {
	if op.kind == tokBang {
		return evalCalcFactorial(left)
	}
	rbp := lbp
	if op.kind == tokPow {
		rbp = lbp - 1 // right-associative exponentiation
	}
	right, err := p.parseExpr(rbp)
	if err != nil {
		return 0, err
	}
	switch op.kind {
	case tokPlus:
		return left + right, nil
	case tokMinus:
		return left - right, nil
	case tokMul:
		return left * right, nil
	case tokDiv:
		if right == 0 {
			return 0, model.ErrBadInput("除数不能为 0")
		}
		return left / right, nil
	case tokMod:
		if right == 0 {
			return 0, model.ErrBadInput("取模运算的除数不能为 0")
		}
		return math.Mod(left, right), nil
	case tokPow:
		return math.Pow(left, right), nil
	case tokBitAnd:
		li, ri, err := calcIntPair(left, right)
		if err != nil {
			return 0, err
		}
		return float64(li & ri), nil
	case tokBitOr:
		li, ri, err := calcIntPair(left, right)
		if err != nil {
			return 0, err
		}
		return float64(li | ri), nil
	case tokShl:
		li, ri, err := calcIntPair(left, right)
		if err != nil {
			return 0, err
		}
		if ri < 0 || ri >= 63 {
			return 0, model.ErrBadInput("移位位数需在 0~62 之间")
		}
		return float64(li << uint(ri)), nil
	case tokShr:
		li, ri, err := calcIntPair(left, right)
		if err != nil {
			return 0, err
		}
		if ri < 0 || ri >= 63 {
			return 0, model.ErrBadInput("移位位数需在 0~62 之间")
		}
		return float64(li >> uint(ri)), nil
	default:
		return 0, model.ErrBadInput("未知运算符")
	}
}

func calcIntPair(a, b float64) (int64, int64, error) {
	if math.IsNaN(a) || math.IsInf(a, 0) || math.IsNaN(b) || math.IsInf(b, 0) ||
		a != math.Trunc(a) || b != math.Trunc(b) ||
		a < math.MinInt64 || a >= float64(math.MaxInt64) ||
		b < math.MinInt64 || b >= float64(math.MaxInt64) {
		return 0, 0, model.ErrBadInput("位运算仅支持 64 位整数参数")
	}
	return int64(a), int64(b), nil
}

func evalCalcFactorial(v float64) (float64, error) {
	if math.IsNaN(v) || math.IsInf(v, 0) || v < 0 || v != math.Trunc(v) {
		return 0, model.ErrBadInput("阶乘 (!) 仅支持非负整数")
	}
	if v > 170 {
		return 0, model.ErrBadInput("阶乘参数过大（最大 170!）")
	}
	n := int(v)
	res := 1.0
	for k := 2; k <= n; k++ {
		res *= float64(k)
	}
	return res, nil
}

func evalCalcFunc(name string, args []float64) (float64, error) {
	switch name {
	case "sqrt":
		if len(args) != 1 {
			return 0, model.ErrBadInput("sqrt 需要 1 个参数")
		}
		if args[0] < 0 {
			return 0, model.ErrBadInput("负数不能开平方 (sqrt)")
		}
		return math.Sqrt(args[0]), nil
	case "abs":
		if len(args) != 1 {
			return 0, model.ErrBadInput("abs 需要 1 个参数")
		}
		return math.Abs(args[0]), nil
	case "sin":
		if len(args) != 1 {
			return 0, model.ErrBadInput("sin 需要 1 个参数")
		}
		return math.Sin(args[0]), nil
	case "cos":
		if len(args) != 1 {
			return 0, model.ErrBadInput("cos 需要 1 个参数")
		}
		return math.Cos(args[0]), nil
	case "tan":
		if len(args) != 1 {
			return 0, model.ErrBadInput("tan 需要 1 个参数")
		}
		return math.Tan(args[0]), nil
	case "log":
		switch len(args) {
		case 1:
			if args[0] <= 0 {
				return 0, model.ErrBadInput("对数 log 的参数必须大于 0")
			}
			return math.Log10(args[0]), nil
		case 2:
			if args[0] <= 0 || args[1] <= 0 || args[1] == 1 {
				return 0, model.ErrBadInput("对数 log(x, base) 参数无效")
			}
			return math.Log(args[0]) / math.Log(args[1]), nil
		default:
			return 0, model.ErrBadInput("log 需要 1 或 2 个参数")
		}
	case "ln":
		if len(args) != 1 {
			return 0, model.ErrBadInput("ln 需要 1 个参数")
		}
		if args[0] <= 0 {
			return 0, model.ErrBadInput("自然对数 ln 的参数必须大于 0")
		}
		return math.Log(args[0]), nil
	case "ceil":
		if len(args) != 1 {
			return 0, model.ErrBadInput("ceil 需要 1 个参数")
		}
		return math.Ceil(args[0]), nil
	case "floor":
		if len(args) != 1 {
			return 0, model.ErrBadInput("floor 需要 1 个参数")
		}
		return math.Floor(args[0]), nil
	case "round":
		if len(args) != 1 {
			return 0, model.ErrBadInput("round 需要 1 个参数")
		}
		return math.Round(args[0]), nil
	case "pow":
		if len(args) != 2 {
			return 0, model.ErrBadInput("pow 需要 2 个参数")
		}
		return math.Pow(args[0], args[1]), nil
	case "clamp":
		if len(args) != 3 {
			return 0, model.ErrBadInput("clamp 需要 3 个参数：clamp(x, lo, hi)")
		}
		if args[1] > args[2] {
			return 0, model.ErrBadInput("clamp 下界不能大于上界")
		}
		return min(max(args[0], args[1]), args[2]), nil
	case "min":
		if len(args) == 0 {
			return 0, model.ErrBadInput("min 至少需要 1 个参数")
		}
		best := args[0]
		for _, a := range args[1:] {
			best = min(best, a)
		}
		return best, nil
	case "max":
		if len(args) == 0 {
			return 0, model.ErrBadInput("max 至少需要 1 个参数")
		}
		best := args[0]
		for _, a := range args[1:] {
			best = max(best, a)
		}
		return best, nil
	default:
		return 0, model.ErrBadInput("不支持的函数：" + name)
	}
}

func evalCalcExpr(raw string) (string, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return "", usageError("/xcalc <数学表达式>", "/xcalc (2^10 + 15) * 3")
	}
	tokens, err := tokenizeCalc(trimmed)
	if err != nil {
		return "", model.ErrBadInput(err.Error())
	}
	parser := &calcParser{tokens: tokens}
	val, err := parser.parseExpr(0)
	if err != nil {
		return "", err
	}
	if parser.peek().kind != tokEOF {
		return "", model.ErrBadInput("表达式末尾存在多余内容")
	}
	if math.IsNaN(val) || math.IsInf(val, 0) {
		return "", model.ErrBadInput("计算结果超出范围或未定义")
	}

	if math.Abs(val-math.Round(val)) < 1e-12 && math.Abs(val) < 1e15 {
		val = math.Round(val)
	}
	if val == 0 {
		val = 0
	}

	var out string
	if val == math.Trunc(val) && math.Abs(val) < 1e15 {
		out = strconv.FormatFloat(val, 'f', 0, 64)
	} else {
		out = strconv.FormatFloat(val, 'g', 12, 64)
	}
	lower := strings.ToLower(trimmed)
	if (strings.Contains(lower, "0x") || strings.Contains(lower, "0b")) &&
		val == math.Trunc(val) && val >= 0 && val <= float64(math.MaxInt64) {
		out += fmt.Sprintf(" (0x%x)", int64(val))
	}
	return out, nil
}

// ---------- CIDR / Subnet Calculator ----------

func formatCIDRInfo(raw string) (string, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return "", usageError("/xcidr <IP/前缀长度>", "/xcidr 192.168.1.0/24")
	}
	pfx, err := netip.ParsePrefix(trimmed)
	if err != nil {
		return "", model.WrapDomainError(model.ErrInvalidInput, "CIDR 网段格式无效，请检查 IP 与掩码长度\n示例：/xcidr 192.168.1.0/24", err)
	}
	netPfx := pfx.Masked()
	bits := netPfx.Bits()

	if netPfx.Addr().Is4() {
		a4 := netPfx.Addr().As4()
		netInt := binary.BigEndian.Uint32(a4[:])
		var mask uint32
		if bits > 0 {
			mask = ^uint32(0) << (32 - bits)
		}
		wildcard := ^mask
		bcastInt := netInt | wildcard
		total := uint64(1) << (32 - bits)

		var usable uint64
		var firstHost, lastHost string
		switch bits {
		case 32:
			usable = 1
			firstHost = formatUint32IPv4(netInt)
			lastHost = firstHost
		case 31:
			usable = 2
			firstHost = formatUint32IPv4(netInt)
			lastHost = formatUint32IPv4(bcastInt)
		default:
			usable = total - 2
			firstHost = formatUint32IPv4(netInt + 1)
			lastHost = formatUint32IPv4(bcastInt - 1)
		}

		return strings.Join([]string{
			fmt.Sprintf("🌐 CIDR: %s", netPfx.String()),
			fmt.Sprintf("🎭 Netmask: %s (Wildcard: %s)", formatUint32IPv4(mask), formatUint32IPv4(wildcard)),
			fmt.Sprintf("📡 Network: %s | Broadcast: %s", formatUint32IPv4(netInt), formatUint32IPv4(bcastInt)),
			fmt.Sprintf("🖥️ Range: %s - %s", firstHost, lastHost),
			fmt.Sprintf("🔢 Hosts: %d total (%d usable)", total, usable),
		}, "\n"), nil
	}

	// IPv6
	a16 := netPfx.Addr().As16()
	startInt := new(big.Int).SetBytes(a16[:])
	hostBits := uint(128 - bits) //nolint:gosec // bits is in [0, 128] for valid IPv6 prefix
	total := new(big.Int).Lsh(big.NewInt(1), hostBits)
	endInt := new(big.Int).Add(startInt, new(big.Int).Sub(total, big.NewInt(1)))
	var endBytes [16]byte
	endInt.FillBytes(endBytes[:])
	endAddr := netip.AddrFrom16(endBytes)

	return strings.Join([]string{
		fmt.Sprintf("🌐 CIDR (IPv6): %s", netPfx.String()),
		fmt.Sprintf("📡 Start: %s", netPfx.Addr().String()),
		fmt.Sprintf("🏁 End: %s", endAddr.String()),
		fmt.Sprintf("🔢 Addresses: %s", total.String()),
	}, "\n"), nil
}

func formatUint32IPv4(v uint32) string {
	var b [4]byte
	binary.BigEndian.PutUint32(b[:], v)
	return netip.AddrFrom4(b).String()
}

// ---------- 5-Field Cron Parser & Next-5 Schedule ----------

type cronField struct {
	bits uint64
	wild bool
}

func (f cronField) matches(val int) bool {
	return f.bits&(uint64(1)<<val) != 0
}

type cronSpec struct {
	raw    string
	minute cronField
	hour   cronField
	dom    cronField
	month  cronField
	dow    cronField
}

var cronMacros = map[string]string{
	"@hourly":   "0 * * * *",
	"@daily":    "0 0 * * *",
	"@midnight": "0 0 * * *",
	"@weekly":   "0 0 * * 0",
	"@monthly":  "0 0 1 * *",
	"@yearly":   "0 0 1 1 *",
	"@annually": "0 0 1 1 *",
}

var cronMonthNames = map[string]int{
	"jan": 1, "feb": 2, "mar": 3, "apr": 4, "may": 5, "jun": 6,
	"jul": 7, "aug": 8, "sep": 9, "oct": 10, "nov": 11, "dec": 12,
}

var cronDOWNames = map[string]int{
	"sun": 0, "mon": 1, "tue": 2, "wed": 3, "thu": 4, "fri": 5, "sat": 6,
}

func parseCronField(field string, minVal, maxVal int, names map[string]int, wrapSevenToZero bool) (cronField, error) {
	if field == "*" {
		var mask uint64
		for i := minVal; i <= maxVal; i++ {
			mask |= uint64(1) << i
		}
		return cronField{bits: mask, wild: true}, nil
	}

	var mask uint64
	for part := range strings.SplitSeq(field, ",") {
		part = strings.TrimSpace(part)
		if part == "" {
			return cronField{}, fmt.Errorf("empty cron segment in %q", field)
		}
		rangeStr, stepStr, hasStep := strings.Cut(part, "/")
		step := 1
		if hasStep {
			n, err := strconv.Atoi(stepStr)
			if err != nil || n <= 0 {
				return cronField{}, fmt.Errorf("invalid cron step %q", stepStr)
			}
			step = n
		}

		lo, hi := minVal, maxVal
		switch {
		case rangeStr == "*":
		case strings.Contains(rangeStr, "-"):
			aStr, bStr, _ := strings.Cut(rangeStr, "-")
			a, err := parseCronAtom(aStr, minVal, maxVal, names, wrapSevenToZero)
			if err != nil {
				return cronField{}, err
			}
			b, err := parseCronAtom(bStr, minVal, maxVal, names, wrapSevenToZero)
			if err != nil {
				return cronField{}, err
			}
			if a > b {
				return cronField{}, fmt.Errorf("invalid cron range %q", rangeStr)
			}
			lo, hi = a, b
		default:
			v, err := parseCronAtom(rangeStr, minVal, maxVal, names, wrapSevenToZero)
			if err != nil {
				return cronField{}, err
			}
			lo = v
			if hasStep {
				hi = maxVal
			} else {
				hi = v
			}
		}

		for v := lo; v <= hi; v += step {
			bitVal := v
			if wrapSevenToZero && bitVal == 7 {
				bitVal = 0
			}
			mask |= uint64(1) << bitVal
		}
	}
	if mask == 0 {
		return cronField{}, fmt.Errorf("empty cron schedule for %q", field)
	}
	return cronField{bits: mask, wild: false}, nil
}

func parseCronAtom(raw string, minVal, maxVal int, names map[string]int, allowSeven bool) (int, error) {
	if names != nil {
		if v, ok := names[strings.ToLower(raw)]; ok {
			return v, nil
		}
	}
	n, err := strconv.Atoi(raw)
	if err != nil {
		return 0, fmt.Errorf("invalid cron token %q", raw)
	}
	upper := maxVal
	if allowSeven && upper < 7 {
		upper = 7
	}
	if n < minVal || n > upper {
		return 0, fmt.Errorf("cron value %d out of range [%d,%d]", n, minVal, upper)
	}
	return n, nil
}

func parseCronSpec(expr string) (cronSpec, error) {
	trimmed := strings.TrimSpace(expr)
	if macro, ok := cronMacros[strings.ToLower(trimmed)]; ok {
		trimmed = macro
	}
	fields := strings.Fields(trimmed)
	if len(fields) != 5 {
		return cronSpec{}, usageError("/xcron <分 时 日 月 周>", "/xcron */5 * * * *")
	}
	minute, err := parseCronField(fields[0], 0, 59, nil, false)
	if err != nil {
		return cronSpec{}, model.ErrBadInput(err.Error())
	}
	hour, err := parseCronField(fields[1], 0, 23, nil, false)
	if err != nil {
		return cronSpec{}, model.ErrBadInput(err.Error())
	}
	dom, err := parseCronField(fields[2], 1, 31, nil, false)
	if err != nil {
		return cronSpec{}, model.ErrBadInput(err.Error())
	}
	month, err := parseCronField(fields[3], 1, 12, cronMonthNames, false)
	if err != nil {
		return cronSpec{}, model.ErrBadInput(err.Error())
	}
	dow, err := parseCronField(fields[4], 0, 6, cronDOWNames, true)
	if err != nil {
		return cronSpec{}, model.ErrBadInput(err.Error())
	}
	return cronSpec{
		raw:    trimmed,
		minute: minute,
		hour:   hour,
		dom:    dom,
		month:  month,
		dow:    dow,
	}, nil
}

func (s cronSpec) dayMatches(t time.Time) bool {
	domMatch := s.dom.matches(t.Day())
	dowMatch := s.dow.matches(int(t.Weekday()))
	if !s.dom.wild && !s.dow.wild {
		return domMatch || dowMatch
	}
	return domMatch && dowMatch
}

func (s cronSpec) nextRuns(from time.Time, count int) []time.Time {
	cur := from.In(shanghaiLoc).Truncate(time.Minute).Add(time.Minute)
	limit := cur.AddDate(4, 0, 0)
	out := make([]time.Time, 0, count)

	for cur.Before(limit) && len(out) < count {
		if !s.month.matches(int(cur.Month())) {
			cur = time.Date(cur.Year(), cur.Month()+1, 1, 0, 0, 0, 0, shanghaiLoc)
			continue
		}
		if !s.dayMatches(cur) {
			cur = time.Date(cur.Year(), cur.Month(), cur.Day()+1, 0, 0, 0, 0, shanghaiLoc)
			continue
		}
		if !s.hour.matches(cur.Hour()) {
			cur = time.Date(cur.Year(), cur.Month(), cur.Day(), cur.Hour()+1, 0, 0, 0, shanghaiLoc)
			continue
		}
		if !s.minute.matches(cur.Minute()) {
			cur = cur.Add(time.Minute)
			continue
		}
		out = append(out, cur)
		cur = cur.Add(time.Minute)
	}
	return out
}

func formatCronSchedule(expr string, now time.Time) (string, error) {
	spec, err := parseCronSpec(expr)
	if err != nil {
		return "", err
	}
	runs := spec.nextRuns(now, 5)
	if len(runs) == 0 {
		return "", model.ErrBadInput("该 Cron 表达式在未来 4 年内没有匹配的触发时间")
	}
	fields := strings.Fields(spec.raw)
	lines := []string{
		fmt.Sprintf("⏰ Cron: %s", spec.raw),
		fmt.Sprintf("📋 分(%s) 时(%s) 日(%s) 月(%s) 周(%s)", fields[0], fields[1], fields[2], fields[3], fields[4]),
		"📅 接下来 5 次触发 (Asia/Shanghai):",
	}
	for i, r := range runs {
		lines = append(lines, fmt.Sprintf("%d. %s (%s)", i+1, r.Format("2006-01-02 15:04"), r.Weekday().String()[:3]))
	}
	return strings.Join(lines, "\n"), nil
}

// ---------- Encoding, Hash & UUID Helpers ----------

func encodeBase64(text string) string {
	return base64.StdEncoding.EncodeToString([]byte(text))
}

func decodeBase64Flexible(raw string) (string, error) {
	cleaned := strings.TrimSpace(raw)
	if cleaned == "" {
		return "", usageError("/xb64d <Base64字符串>", "/xb64d aGVsbG8=")
	}
	for _, enc := range []*base64.Encoding{
		base64.StdEncoding,
		base64.RawStdEncoding,
		base64.URLEncoding,
		base64.RawURLEncoding,
	} {
		if b, err := enc.DecodeString(cleaned); err == nil {
			return string(b), nil
		}
	}
	return "", model.ErrBadInput("无效的 Base64 编码内容")
}

func computeHash(algo, text string) (string, error) {
	switch strings.ToLower(strings.TrimSpace(algo)) {
	case "", "sha256":
		sum := sha256.Sum256([]byte(text))
		return hex.EncodeToString(sum[:]), nil
	case "sha384":
		sum := sha512.Sum384([]byte(text))
		return hex.EncodeToString(sum[:]), nil
	case "sha512":
		sum := sha512.Sum512([]byte(text))
		return hex.EncodeToString(sum[:]), nil
	case "crc32":
		return fmt.Sprintf("%08x", crc32.ChecksumIEEE([]byte(text))), nil
	default:
		return "", model.ErrBadInput("不支持的摘要算法（仅支持 sha256、sha384、sha512、crc32）")
	}
}

func generateUUIDs(arg string) (string, error) {
	version := "v7"
	count := 1
	for field := range strings.FieldsSeq(arg) {
		switch strings.ToLower(field) {
		case "v4", "4":
			version = "v4"
		case "v7", "7":
			version = "v7"
		default:
			n, err := strconv.Atoi(field)
			if err != nil || n < 1 || n > 10 {
				return "", usageError("/xuuid [v4|v7] [数量 1~10]", "/xuuid v7 3")
			}
			count = n
		}
	}
	out := make([]string, count)
	for i := range count {
		var (
			id  uuid.UUID
			err error
		)
		if version == "v4" {
			id, err = uuid.NewRandom()
		} else {
			id, err = uuid.NewV7()
		}
		if err != nil {
			return "", err
		}
		out[i] = id.String()
	}
	return strings.Join(out, "\n"), nil
}

func firstNonEmptyArg(rest, ref string) string {
	if s := strings.TrimSpace(rest); s != "" {
		return s
	}
	return strings.TrimSpace(ref)
}
