package command

import (
	"context"
	"fmt"
	"math"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

func handleCalc(ctx context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	expr, err := mustNonEmptyArgCtx(ctx, rest, inv.Ref,
		"/x calc <数学表达式>", "/x calc (2^10 + 15) * 3",
		"/x calc <math expression>", "/x calc (2^10 + 15) * 3",
	)
	if err != nil {
		return nil, err
	}
	out, err := evalCalcExprLocale(i18n.FromContext(ctx), expr)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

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

func tokenizeCalc(loc i18n.Locale, src string) ([]calcToken, error) {
	var tokens []calcToken
	push := func(tok calcToken) error {
		if len(tokens) >= maxCalcTokens {
			return fmt.Errorf(i18n.ByLocale(loc,
				"表达式过长（最多 %d 个词法单元）",
				"Expression too long (max %d tokens)",
			), maxCalcTokens)
		}
		tokens = append(tokens, tok)
		return nil
	}

	i := 0
	for i < len(src) {
		r, size := utf8.DecodeRuneInString(src[i:])
		if unicode.IsSpace(r) {
			i += size
			continue
		}
		ch := src[i]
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
				return nil, model.ErrBadInput(i18n.ByLocaleF(loc, "存在意外字符 %q", "unexpected character %q", ch))
			}
		case '>':
			if i+1 < len(src) && src[i+1] == '>' {
				if err := push(calcToken{kind: tokShr}); err != nil {
					return nil, err
				}
				i += 2
			} else {
				return nil, model.ErrBadInput(i18n.ByLocaleF(loc, "存在意外字符 %q", "unexpected character %q", ch))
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
				val, nextIdx, err := scanCalcNumber(loc, src, i)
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
				if _, err := ensureCalcFinite(loc, val); err != nil {
					return nil, err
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
				return nil, model.ErrBadInput(i18n.ByLocaleF(loc, "存在意外字符 %q", "unexpected character %q", r))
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

func scanCalcNumber(loc i18n.Locale, src string, start int) (float64, int, error) {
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
				return 0, 0, model.ErrBadInput(i18n.ByLocaleF(loc, "无效的整数文本 %q", "invalid integer literal %q", src[start:end]))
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
				return finishFloatToken(loc, src, start, end)
			}
		default:
			return finishFloatToken(loc, src, start, end)
		}
	}
	return finishFloatToken(loc, src, start, end)
}

func finishFloatToken(loc i18n.Locale, src string, start, end int) (float64, int, error) {
	lit := src[start:end]
	if !validCalcUnderscores(lit) {
		return 0, 0, model.ErrBadInput(i18n.ByLocaleF(loc, "无效的数字 %q", "invalid number %q", lit))
	}
	raw := strings.ReplaceAll(lit, "_", "")
	v, err := strconv.ParseFloat(raw, 64)
	if err != nil {
		return 0, 0, model.ErrBadInput(i18n.ByLocaleF(loc, "无效的数字 %q", "invalid number %q", lit))
	}
	return v, end, nil
}

func validCalcUnderscores(s string) bool {
	if !strings.ContainsRune(s, '_') {
		return true
	}
	for i := 0; i < len(s); i++ {
		if s[i] != '_' {
			continue
		}
		if i == 0 || i == len(s)-1 || !isCalcDigit(s[i-1]) || !isCalcDigit(s[i+1]) {
			return false
		}
	}
	return true
}

type calcParser struct {
	tokens []calcToken
	pos    int
	depth  int
	loc    i18n.Locale
}

func (p *calcParser) peek() calcToken {
	if p.pos >= len(p.tokens) {
		return calcToken{kind: tokEOF}
	}
	return p.tokens[p.pos]
}

func (p *calcParser) next() calcToken {
	if p.pos >= len(p.tokens) {
		return calcToken{kind: tokEOF}
	}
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
		return 0, model.ErrBadInput(i18n.ByLocale(p.loc, "表达式嵌套过深（最多 64 层）", "Expression nested too deeply (max 64 levels)"))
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
			return 0, model.ErrBadInput(i18n.ByLocale(p.loc, "缺少右括号 )", "Missing closing parenthesis )"))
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
				return 0, model.ErrBadInput(i18n.ByLocale(p.loc, "缺少右括号 )", "Missing closing parenthesis )"))
			}
			return evalCalcFunc(p.loc, tok.text, args)
		}
		switch tok.text {
		case "pi":
			return math.Pi, nil
		case "e":
			return math.E, nil
		default:
			return 0, model.ErrBadInput(i18n.ByLocale(p.loc, "未知常量或标识符：", "Unknown constant or identifier: ") + tok.text)
		}
	default:
		return 0, model.ErrBadInput(i18n.ByLocale(p.loc, "表达式语法有误，请检查运算符或括号", "Invalid expression syntax; check operators or parentheses"))
	}
}

func ensureCalcFinite(loc i18n.Locale, v float64) (float64, error) {
	if math.IsNaN(v) || math.IsInf(v, 0) {
		return 0, model.ErrBadInput(i18n.ByLocale(loc, "计算结果超出范围或未定义", "Result is out of range or undefined"))
	}
	return v, nil
}

func (p *calcParser) led(op calcToken, left float64, lbp int) (float64, error) {
	if op.kind == tokBang {
		return evalCalcFactorial(p.loc, left)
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
		return ensureCalcFinite(p.loc, left+right)
	case tokMinus:
		return ensureCalcFinite(p.loc, left-right)
	case tokMul:
		return ensureCalcFinite(p.loc, left*right)
	case tokDiv:
		if right == 0 {
			return 0, model.ErrBadInput(i18n.ByLocale(p.loc, "除数不能为 0", "Division by zero"))
		}
		return ensureCalcFinite(p.loc, left/right)
	case tokMod:
		if right == 0 {
			return 0, model.ErrBadInput(i18n.ByLocale(p.loc, "取模运算的除数不能为 0", "Modulo by zero"))
		}
		return ensureCalcFinite(p.loc, math.Mod(left, right))
	case tokPow:
		return ensureCalcFinite(p.loc, math.Pow(left, right))
	case tokBitAnd:
		li, ri, err := calcIntPair(p.loc, left, right)
		if err != nil {
			return 0, err
		}
		return float64(li & ri), nil
	case tokBitOr:
		li, ri, err := calcIntPair(p.loc, left, right)
		if err != nil {
			return 0, err
		}
		return float64(li | ri), nil
	case tokShl:
		li, ri, err := calcIntPair(p.loc, left, right)
		if err != nil {
			return 0, err
		}
		if ri < 0 || ri >= 63 {
			return 0, model.ErrBadInput(i18n.ByLocale(p.loc, "移位位数需在 0~62 之间", "Shift count must be between 0 and 62"))
		}
		return float64(li << uint(ri)), nil
	case tokShr:
		li, ri, err := calcIntPair(p.loc, left, right)
		if err != nil {
			return 0, err
		}
		if ri < 0 || ri >= 63 {
			return 0, model.ErrBadInput(i18n.ByLocale(p.loc, "移位位数需在 0~62 之间", "Shift count must be between 0 and 62"))
		}
		return float64(li >> uint(ri)), nil
	default:
		return 0, model.ErrBadInput(i18n.ByLocale(p.loc, "未知运算符", "Unknown operator"))
	}
}

func calcIntPair(loc i18n.Locale, a, b float64) (int64, int64, error) {
	if math.IsNaN(a) || math.IsInf(a, 0) || math.IsNaN(b) || math.IsInf(b, 0) ||
		a != math.Trunc(a) || b != math.Trunc(b) ||
		a < math.MinInt64 || a >= float64(math.MaxInt64) ||
		b < math.MinInt64 || b >= float64(math.MaxInt64) {
		return 0, 0, model.ErrBadInput(i18n.ByLocale(loc, "位运算仅支持 64 位整数参数", "Bitwise operators only accept 64-bit integer operands"))
	}
	return int64(a), int64(b), nil
}

func evalCalcFactorial(loc i18n.Locale, v float64) (float64, error) {
	if math.IsNaN(v) || math.IsInf(v, 0) || v < 0 || v != math.Trunc(v) {
		return 0, model.ErrBadInput(i18n.ByLocale(loc, "阶乘 (!) 仅支持非负整数", "Factorial (!) requires a non-negative integer"))
	}
	if v > 170 {
		return 0, model.ErrBadInput(i18n.ByLocale(loc, "阶乘参数过大（最大 170!）", "Factorial argument too large (max 170!)"))
	}
	n := int(v)
	res := 1.0
	for k := 2; k <= n; k++ {
		res *= float64(k)
	}
	return res, nil
}

func calcArityErr(loc i18n.Locale, name string, want int) error {
	return model.ErrBadInput(fmt.Sprintf(
		i18n.ByLocale(loc, "%s 需要 %d 个参数", "%s expects %d argument(s)"),
		name, want,
	))
}

func evalCalcFunc(loc i18n.Locale, name string, args []float64) (float64, error) {
	v, err := evalCalcFuncRaw(loc, name, args)
	if err != nil {
		return 0, err
	}
	return ensureCalcFinite(loc, v)
}

func evalCalcFuncRaw(loc i18n.Locale, name string, args []float64) (float64, error) {
	switch name {
	case "sqrt":
		if len(args) != 1 {
			return 0, calcArityErr(loc, name, 1)
		}
		if args[0] < 0 {
			return 0, model.ErrBadInput(i18n.ByLocale(loc, "负数不能开平方 (sqrt)", "sqrt of negative number is undefined"))
		}
		return math.Sqrt(args[0]), nil
	case "abs":
		if len(args) != 1 {
			return 0, calcArityErr(loc, name, 1)
		}
		return math.Abs(args[0]), nil
	case "sin":
		if len(args) != 1 {
			return 0, calcArityErr(loc, name, 1)
		}
		return snapTrigZero(args[0], math.Sin(args[0])), nil
	case "cos":
		if len(args) != 1 {
			return 0, calcArityErr(loc, name, 1)
		}
		return snapTrigZero(args[0], math.Cos(args[0])), nil
	case "tan":
		if len(args) != 1 {
			return 0, calcArityErr(loc, name, 1)
		}
		return snapTrigZero(args[0], math.Tan(args[0])), nil
	case "log":
		switch len(args) {
		case 1:
			if args[0] <= 0 {
				return 0, model.ErrBadInput(i18n.ByLocale(loc, "对数 log 的参数必须大于 0", "log argument must be > 0"))
			}
			return math.Log10(args[0]), nil
		case 2:
			if args[0] <= 0 || args[1] <= 0 || args[1] == 1 {
				return 0, model.ErrBadInput(i18n.ByLocale(loc, "对数 log(x, base) 参数无效", "Invalid log(x, base) arguments"))
			}
			return math.Log(args[0]) / math.Log(args[1]), nil
		default:
			return 0, model.ErrBadInput(i18n.ByLocale(loc, "log 需要 1 或 2 个参数", "log expects 1 or 2 arguments"))
		}
	case "ln":
		if len(args) != 1 {
			return 0, calcArityErr(loc, name, 1)
		}
		if args[0] <= 0 {
			return 0, model.ErrBadInput(i18n.ByLocale(loc, "自然对数 ln 的参数必须大于 0", "ln argument must be > 0"))
		}
		return math.Log(args[0]), nil
	case "ceil":
		if len(args) != 1 {
			return 0, calcArityErr(loc, name, 1)
		}
		return math.Ceil(args[0]), nil
	case "floor":
		if len(args) != 1 {
			return 0, calcArityErr(loc, name, 1)
		}
		return math.Floor(args[0]), nil
	case "round":
		if len(args) != 1 {
			return 0, calcArityErr(loc, name, 1)
		}
		return math.Round(args[0]), nil
	case "pow":
		if len(args) != 2 {
			return 0, calcArityErr(loc, name, 2)
		}
		return ensureCalcFinite(loc, math.Pow(args[0], args[1]))
	case "clamp":
		if len(args) != 3 {
			return 0, model.ErrBadInput(i18n.ByLocale(loc, "clamp 需要 3 个参数：clamp(x, lo, hi)", "clamp expects 3 arguments: clamp(x, lo, hi)"))
		}
		if args[1] > args[2] {
			return 0, model.ErrBadInput(i18n.ByLocale(loc, "clamp 下界不能大于上界", "clamp min bound cannot exceed max bound"))
		}
		return min(max(args[0], args[1]), args[2]), nil
	case "min":
		if len(args) == 0 {
			return 0, model.ErrBadInput(i18n.ByLocale(loc, "min 至少需要 1 个参数", "min expects at least 1 argument"))
		}
		best := args[0]
		for _, a := range args[1:] {
			best = min(best, a)
		}
		return best, nil
	case "max":
		if len(args) == 0 {
			return 0, model.ErrBadInput(i18n.ByLocale(loc, "max 至少需要 1 个参数", "max expects at least 1 argument"))
		}
		best := args[0]
		for _, a := range args[1:] {
			best = max(best, a)
		}
		return best, nil
	default:
		return 0, model.ErrBadInput(i18n.ByLocale(loc, "不支持的函数：", "Unsupported function: ") + name)
	}
}

func snapTrigZero(arg, res float64) float64 {
	if math.Abs(arg) >= 1 && math.Abs(res) < 1e-12 {
		return 0
	}
	return res
}

func evalCalcExpr(raw string) (string, error) {
	return evalCalcExprLocale(i18n.Zh, raw)
}

func evalCalcExprLocale(loc i18n.Locale, raw string) (string, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return "", usageErrorLocale(loc,
			i18n.ByLocale(loc, "/x calc <数学表达式>", "/x calc <math expression>"),
			"/x calc (2^10 + 15) * 3",
		)
	}
	tokens, err := tokenizeCalc(loc, trimmed)
	if err != nil {
		return "", model.ErrBadInput(err.Error())
	}
	parser := &calcParser{tokens: tokens, loc: loc}
	val, err := parser.parseExpr(0)
	if err != nil {
		return "", err
	}
	if parser.peek().kind != tokEOF {
		return "", model.ErrBadInput(i18n.ByLocale(loc, "表达式末尾存在多余内容", "Unexpected trailing tokens in expression"))
	}
	if math.IsNaN(val) || math.IsInf(val, 0) {
		return "", model.ErrBadInput(i18n.ByLocale(loc, "计算结果超出范围或未定义", "Result is out of range or undefined"))
	}

	if rounded := math.Round(val); rounded != 0 && math.Abs(val-rounded) < 1e-12 && math.Abs(val) < 1e15 {
		val = rounded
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
		val == math.Trunc(val) && val >= 0 && val < float64(math.MaxInt64) {
		out += fmt.Sprintf(" (0x%x)", int64(val))
	}
	return out, nil
}
