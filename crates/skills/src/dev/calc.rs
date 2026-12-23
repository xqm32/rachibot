//! Safe TDOP (Pratt) mathematical expression calculator (`calc`).

use std::fmt::Write as _;

use rb_core::i18n;
use rb_core::{DomainError, Result, locale_text};

use crate::{SkillContext, SkillOutcome};

const MAX_CALC_TOKENS: usize = 1024;
const MAX_CALC_DEPTH: usize = 64;

locale_text!(CALC_TEXT (CalcText) => {
    syntax: { zh: "/x calc <数学表达式>", en: "/x calc <math expression>" },
    too_many_tokens: {
        zh: "表达式过长（最多 1024 个词法单元）",
        en: "Expression too long (max 1024 tokens)",
    },
    trailing_tokens: {
        zh: "表达式末尾存在多余内容",
        en: "Unexpected trailing tokens in expression",
    },
    out_of_range: { zh: "计算结果超出范围或未定义", en: "Result is out of range or undefined" },
    unbalanced_parens: {
        zh: "括号不匹配或递归过深",
        en: "Mismatched parentheses or nesting too deep",
    },
    div_zero: { zh: "除数或取模不能为 0", en: "Division or modulo by zero" },
    bad_syntax: { zh: "表达式语法有误", en: "Invalid expression syntax" },
    unsupported_fn: {
        zh: "不支持的函数或常量：{name}",
        en: "Unsupported function or identifier: {name}",
    },
});

#[derive(Debug, Clone, Copy, PartialEq)]
enum CalcVal {
    Int(i128),
    Float(f64),
}

impl CalcVal {
    #[allow(
        clippy::cast_precision_loss,
        reason = "floating-point arithmetic fallback in expression evaluator"
    )]
    fn as_f64(self) -> f64 {
        match self {
            Self::Int(n) => n as f64,
            Self::Float(v) => v,
        }
    }

    fn require_bitwise_i128(self, txt: &CalcText) -> Result<i128> {
        let min = i128::from(i64::MIN);
        let max = i128::from(u64::MAX);
        let n = match self {
            Self::Int(n) => n,
            Self::Float(v) => {
                if !v.is_finite() || v.fract() != 0.0 || v < -9_223_372_036_854_775_808.0 {
                    return Err(DomainError::bad_input(txt.out_of_range));
                }
                #[allow(
                    clippy::cast_possible_truncation,
                    reason = "guarded by integer range check before cast"
                )]
                let n = v as i128;
                n
            }
        };
        if !(min..=max).contains(&n) {
            return Err(DomainError::bad_input(txt.out_of_range));
        }
        Ok(n)
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Eof,
    Int(i128),
    Float(f64),
    Ident(String),
    Plus,
    Minus,
    Mul,
    Div,
    Mod,
    Pow,
    Bang,
    BitAnd,
    BitOr,
    Shl,
    Shr,
    Comma,
    LParen,
    RParen,
}

fn unit_factor_int(suf: &str) -> Option<i128> {
    match suf {
        "tib" => Some(1024_i128 * 1024 * 1024 * 1024),
        "gib" => Some(1024_i128 * 1024 * 1024),
        "mib" => Some(1024_i128 * 1024),
        "kib" => Some(1024_i128),
        "tb" => Some(1_000_000_000_000),
        "gb" => Some(1_000_000_000),
        "mb" => Some(1_000_000),
        "kb" => Some(1_000),
        _ => None,
    }
}

fn unit_factor(suf: &str) -> Option<f64> {
    #[allow(
        clippy::cast_precision_loss,
        reason = "floating-point arithmetic fallback in expression evaluator"
    )]
    unit_factor_int(suf).map(|v| v as f64)
}

fn tokenize_calc(txt: &CalcText, src: &str) -> Result<Vec<Tok>> {
    let mut tokens = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0;

    let push_tok = |tokens: &mut Vec<Tok>, tok: Tok| -> Result<()> {
        if tokens.len() >= MAX_CALC_TOKENS {
            return Err(DomainError::bad_input(txt.too_many_tokens));
        }
        tokens.push(tok);
        Ok(())
    };

    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let ch = bytes[i];
        match ch {
            b'+' => {
                push_tok(&mut tokens, Tok::Plus)?;
                i += 1;
            }
            b'-' => {
                push_tok(&mut tokens, Tok::Minus)?;
                i += 1;
            }
            b'*' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                push_tok(&mut tokens, Tok::Pow)?;
                i += 2;
            }
            b'*' => {
                push_tok(&mut tokens, Tok::Mul)?;
                i += 1;
            }
            b'/' => {
                push_tok(&mut tokens, Tok::Div)?;
                i += 1;
            }
            b'%' => {
                push_tok(&mut tokens, Tok::Mod)?;
                i += 1;
            }
            b'^' => {
                push_tok(&mut tokens, Tok::Pow)?;
                i += 1;
            }
            b'!' => {
                push_tok(&mut tokens, Tok::Bang)?;
                i += 1;
            }
            b'&' => {
                push_tok(&mut tokens, Tok::BitAnd)?;
                i += 1;
            }
            b'|' => {
                push_tok(&mut tokens, Tok::BitOr)?;
                i += 1;
            }
            b'<' if i + 1 < bytes.len() && bytes[i + 1] == b'<' => {
                push_tok(&mut tokens, Tok::Shl)?;
                i += 2;
            }
            b'>' if i + 1 < bytes.len() && bytes[i + 1] == b'>' => {
                push_tok(&mut tokens, Tok::Shr)?;
                i += 2;
            }
            b',' => {
                push_tok(&mut tokens, Tok::Comma)?;
                i += 1;
            }
            b'(' => {
                push_tok(&mut tokens, Tok::LParen)?;
                i += 1;
            }
            b')' => {
                push_tok(&mut tokens, Tok::RParen)?;
                i += 1;
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                if ch == b'0'
                    && i + 2 <= bytes.len()
                    && matches!(bytes.get(i + 1), Some(b'x' | b'X' | b'b' | b'B'))
                {
                    let radix = if matches!(bytes[i + 1], b'x' | b'X') {
                        16
                    } else {
                        2
                    };
                    i += 2;
                    let dstart = i;
                    while i < bytes.len()
                        && (bytes[i] == b'_'
                            || (radix == 16 && bytes[i].is_ascii_hexdigit())
                            || (radix == 2 && matches!(bytes[i], b'0' | b'1')))
                    {
                        i += 1;
                    }
                    let clean = src.get(dstart..i).unwrap_or("").replace('_', "");
                    let parsed = u64::from_str_radix(&clean, radix)
                        .map_err(|_| DomainError::bad_input(txt.bad_syntax))?;
                    push_tok(&mut tokens, Tok::Int(i128::from(parsed)))?;
                    continue;
                }
                let mut is_float_lit = false;
                while i < bytes.len()
                    && (bytes[i].is_ascii_digit() || bytes[i] == b'.' || bytes[i] == b'_')
                {
                    if bytes[i] == b'.' {
                        is_float_lit = true;
                    }
                    i += 1;
                }
                if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                    let save = i;
                    i += 1;
                    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                        i += 1;
                    }
                    let mut has_exp = false;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        has_exp = true;
                        i += 1;
                    }
                    if has_exp {
                        is_float_lit = true;
                    } else {
                        i = save;
                    }
                }
                let clean = src.get(start..i).unwrap_or("").replace('_', "");
                let suf_start = i;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                let matched_unit = if i > suf_start {
                    let suf = src.get(suf_start..i).unwrap_or("").to_ascii_lowercase();
                    if unit_factor(&suf).is_some() {
                        Some(suf)
                    } else {
                        i = suf_start;
                        None
                    }
                } else {
                    None
                };

                if !is_float_lit
                    && let Ok(n) = clean.parse::<i128>()
                    && let Some(scaled) = match matched_unit.as_deref().and_then(unit_factor_int) {
                        Some(factor) => n.checked_mul(factor),
                        None => Some(n),
                    }
                {
                    push_tok(&mut tokens, Tok::Int(scaled))?;
                    continue;
                }

                let mut val: f64 = clean
                    .parse()
                    .map_err(|_| DomainError::bad_input(txt.bad_syntax))?;
                if let Some(factor) = matched_unit.as_deref().and_then(unit_factor) {
                    val *= factor;
                }
                if !val.is_finite() {
                    return Err(DomainError::bad_input(txt.out_of_range));
                }
                push_tok(&mut tokens, Tok::Float(val))?;
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let ident = src.get(start..i).unwrap_or("").to_ascii_lowercase();
                push_tok(&mut tokens, Tok::Ident(ident))?;
            }
            _ => return Err(DomainError::bad_input(txt.bad_syntax)),
        }
    }
    tokens.push(Tok::Eof);
    Ok(tokens)
}

struct CalcParser<'a> {
    txt: &'a CalcText,
    tokens: Vec<Tok>,
    pos: usize,
    depth: usize,
}

impl CalcParser<'_> {
    fn peek(&self) -> &Tok {
        self.tokens.get(self.pos).unwrap_or(&Tok::Eof)
    }

    fn next(&mut self) -> Tok {
        let tok = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn parse_expr(&mut self, min_bp: u8) -> Result<CalcVal> {
        self.depth += 1;
        if self.depth > MAX_CALC_DEPTH {
            self.depth -= 1;
            return Err(DomainError::bad_input(self.txt.unbalanced_parens));
        }
        let res = self.parse_expr_inner(min_bp);
        self.depth -= 1;
        res
    }

    fn parse_expr_inner(&mut self, min_bp: u8) -> Result<CalcVal> {
        let mut lhs = match self.next() {
            Tok::Int(v) => CalcVal::Int(v),
            Tok::Float(v) => CalcVal::Float(v),
            Tok::Plus => self.parse_expr(7)?,
            Tok::Minus => match self.parse_expr(7)? {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "floating-point arithmetic fallback in expression evaluator"
                )]
                CalcVal::Int(n) => n
                    .checked_neg()
                    .map_or_else(|| CalcVal::Float(-(n as f64)), CalcVal::Int),
                CalcVal::Float(v) => CalcVal::Float(-v),
            },
            Tok::LParen => {
                let v = self.parse_expr(0)?;
                if !matches!(self.next(), Tok::RParen) {
                    return Err(DomainError::bad_input(self.txt.unbalanced_parens));
                }
                v
            }
            Tok::Ident(name) => {
                if matches!(self.peek(), Tok::LParen) {
                    self.next();
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Tok::RParen) {
                        loop {
                            args.push(self.parse_expr(0)?);
                            if matches!(self.peek(), Tok::Comma) {
                                self.next();
                            } else {
                                break;
                            }
                        }
                    }
                    if !matches!(self.next(), Tok::RParen) {
                        return Err(DomainError::bad_input(self.txt.unbalanced_parens));
                    }
                    eval_func(self.txt, &name, &args)?
                } else {
                    match name.as_str() {
                        "pi" => CalcVal::Float(std::f64::consts::PI),
                        "e" => CalcVal::Float(std::f64::consts::E),
                        "tau" => CalcVal::Float(std::f64::consts::TAU),
                        _ => {
                            return Err(DomainError::bad_input(i18n::render(
                                self.txt.unsupported_fn,
                                &[("name", &name)],
                            )));
                        }
                    }
                }
            }
            _ => return Err(DomainError::bad_input(self.txt.bad_syntax)),
        };

        loop {
            if matches!(self.peek(), Tok::Bang) && 8 >= min_bp {
                self.next();
                lhs = factorial(self.txt, lhs)?;
                continue;
            }
            let (l_bp, r_bp) = match self.peek() {
                Tok::BitOr => (1, 2),
                Tok::BitAnd => (2, 3),
                Tok::Shl | Tok::Shr => (3, 4),
                Tok::Plus | Tok::Minus => (4, 5),
                Tok::Mul | Tok::Div | Tok::Mod => (5, 6),
                Tok::Pow => (7, 7),
                _ => break,
            };
            if l_bp < min_bp {
                break;
            }
            let op = self.next();
            let rhs = self.parse_expr(r_bp)?;
            lhs = apply_bin_op(self.txt, &op, lhs, rhs)?;
        }
        Ok(lhs)
    }
}

fn factorial(txt: &CalcText, val: CalcVal) -> Result<CalcVal> {
    let n: u64 = match val {
        CalcVal::Int(i) if (0..=170).contains(&i) => {
            u64::try_from(i).map_err(|_| DomainError::bad_input(txt.out_of_range))?
        }
        CalcVal::Float(v) if v.is_finite() && v >= 0.0 && v.fract() == 0.0 && v <= 170.0 => {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "guarded by finite non-negative integer range check"
            )]
            let n = v as u64;
            n
        }
        _ => return Err(DomainError::bad_input(txt.out_of_range)),
    };
    if n <= 33 {
        let mut acc = 1_i128;
        for k in 2..=n {
            acc *= i128::from(k);
        }
        return Ok(CalcVal::Int(acc));
    }
    let mut acc = 1.0_f64;
    for k in 2..=n {
        #[allow(
            clippy::cast_precision_loss,
            reason = "floating-point arithmetic fallback in expression evaluator"
        )]
        {
            acc *= k as f64;
        }
    }
    Ok(CalcVal::Float(acc))
}

fn apply_bin_op(txt: &CalcText, op: &Tok, lhs: CalcVal, rhs: CalcVal) -> Result<CalcVal> {
    match op {
        Tok::BitAnd | Tok::BitOr => {
            let l = lhs.require_bitwise_i128(txt)?;
            let r = rhs.require_bitwise_i128(txt)?;
            return Ok(CalcVal::Int(if *op == Tok::BitAnd { l & r } else { l | r }));
        }
        Tok::Shl | Tok::Shr => {
            let l = lhs.require_bitwise_i128(txt)?;
            let r = rhs.require_bitwise_i128(txt)?;
            let Ok(shift) = u32::try_from(r) else {
                return Err(DomainError::bad_input(txt.out_of_range));
            };
            if shift >= 64 {
                return Err(DomainError::bad_input(txt.out_of_range));
            }
            let shifted = if *op == Tok::Shl {
                l.checked_shl(shift)
            } else {
                l.checked_shr(shift)
            }
            .ok_or_else(|| DomainError::bad_input(txt.out_of_range))?;
            if !(i128::from(i64::MIN)..=i128::from(u64::MAX)).contains(&shifted) {
                return Err(DomainError::bad_input(txt.out_of_range));
            }
            return Ok(CalcVal::Int(shifted));
        }
        _ => {}
    }

    if let (CalcVal::Int(a), CalcVal::Int(b)) = (lhs, rhs) {
        let exact = match op {
            Tok::Plus => a.checked_add(b),
            Tok::Minus => a.checked_sub(b),
            Tok::Mul => a.checked_mul(b),
            Tok::Div => {
                if b == 0 {
                    return Err(DomainError::bad_input(txt.div_zero));
                }
                if a.checked_rem(b) == Some(0) {
                    a.checked_div(b)
                } else {
                    None
                }
            }
            Tok::Mod => {
                if b == 0 {
                    return Err(DomainError::bad_input(txt.div_zero));
                }
                a.checked_rem(b)
            }
            Tok::Pow => u32::try_from(b)
                .ok()
                .filter(|&e| e < 128)
                .and_then(|e| a.checked_pow(e)),
            _ => return Err(DomainError::bad_input(txt.bad_syntax)),
        };
        if let Some(res) = exact {
            return Ok(CalcVal::Int(res));
        }
    }

    let lf = lhs.as_f64();
    let rf = rhs.as_f64();
    let val = match op {
        Tok::Plus => lf + rf,
        Tok::Minus => lf - rf,
        Tok::Mul => lf * rf,
        Tok::Div => {
            if rf == 0.0 {
                return Err(DomainError::bad_input(txt.div_zero));
            }
            lf / rf
        }
        Tok::Mod => {
            if rf == 0.0 {
                return Err(DomainError::bad_input(txt.div_zero));
            }
            lf % rf
        }
        Tok::Pow => lf.powf(rf),
        _ => return Err(DomainError::bad_input(txt.bad_syntax)),
    };
    if !val.is_finite() {
        return Err(DomainError::bad_input(txt.out_of_range));
    }
    Ok(CalcVal::Float(val))
}

fn snap_trig_zero(arg: f64, res: f64) -> f64 {
    if arg.abs() >= 1.0 && res.abs() < 1e-12 {
        0.0
    } else {
        res
    }
}

fn eval_func(txt: &CalcText, name: &str, args: &[CalcVal]) -> Result<CalcVal> {
    if name == "abs"
        && let [CalcVal::Int(n)] = args
        && let Some(pos) = n.checked_abs()
    {
        return Ok(CalcVal::Int(pos));
    }
    if matches!(name, "ceil" | "floor" | "round")
        && let [CalcVal::Int(n)] = args
    {
        return Ok(CalcVal::Int(*n));
    }

    let fargs: Vec<f64> = args.iter().map(|v| v.as_f64()).collect();
    let res = match (name, fargs.as_slice()) {
        ("sqrt", [x]) => {
            if !x.is_finite() || *x < 0.0 {
                return Err(DomainError::bad_input(txt.out_of_range));
            }
            x.sqrt()
        }
        ("abs", [x]) => x.abs(),
        ("sin", [x]) => snap_trig_zero(*x, x.sin()),
        ("cos", [x]) => snap_trig_zero(*x, x.cos()),
        ("tan", [x]) => snap_trig_zero(*x, x.tan()),
        ("log", [x]) => {
            if !x.is_finite() || *x <= 0.0 {
                return Err(DomainError::bad_input(txt.out_of_range));
            }
            x.log10()
        }
        ("log", [x, base]) => {
            if !x.is_finite()
                || !base.is_finite()
                || *x <= 0.0
                || *base <= 0.0
                || (*base - 1.0).abs() <= f64::EPSILON
            {
                return Err(DomainError::bad_input(txt.out_of_range));
            }
            x.ln() / base.ln()
        }
        ("ln", [x]) => {
            if !x.is_finite() || *x <= 0.0 {
                return Err(DomainError::bad_input(txt.out_of_range));
            }
            x.ln()
        }
        ("ceil", [x]) => x.ceil(),
        ("floor", [x]) => x.floor(),
        ("round", [x]) => x.round(),
        ("pow", [x, y]) => x.powf(*y),
        ("clamp", [x, lo, hi]) => {
            if !lo.is_finite() || !hi.is_finite() || *lo > *hi {
                return Err(DomainError::bad_input(txt.out_of_range));
            }
            x.clamp(*lo, *hi)
        }
        ("min", rest) => {
            if rest.is_empty() {
                return Err(DomainError::bad_input(txt.bad_syntax));
            }
            rest.iter().copied().fold(f64::INFINITY, f64::min)
        }
        ("max", rest) => {
            if rest.is_empty() {
                return Err(DomainError::bad_input(txt.bad_syntax));
            }
            rest.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        }
        (
            "sqrt" | "abs" | "sin" | "cos" | "tan" | "log" | "ln" | "ceil" | "floor" | "round"
            | "pow" | "clamp",
            _,
        ) => {
            return Err(DomainError::bad_input(txt.bad_syntax));
        }
        _ => {
            return Err(DomainError::bad_input(i18n::render(
                txt.unsupported_fn,
                &[("name", name)],
            )));
        }
    };
    if !res.is_finite() {
        return Err(DomainError::bad_input(txt.out_of_range));
    }
    Ok(CalcVal::Float(res))
}

pub(crate) fn run_calc(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&CALC_TEXT);
    let expr = ctx.arg_or_ref();
    if expr.is_empty() {
        return Err(ctx.usage(txt.syntax, "/x calc (2^10 + 15) * 3"));
    }
    let tokens = tokenize_calc(txt, expr)?;
    let mut parser = CalcParser {
        txt,
        tokens,
        pos: 0,
        depth: 0,
    };
    let val = parser.parse_expr(0)?;
    if !matches!(parser.peek(), Tok::Eof) {
        return Err(DomainError::bad_input(txt.trailing_tokens));
    }

    let (mut out, exact_u64) = match val {
        CalcVal::Int(n) => (n.to_string(), u64::try_from(n).ok()),
        CalcVal::Float(mut f) => {
            if !f.is_finite() {
                return Err(DomainError::bad_input(txt.out_of_range));
            }
            if f == 0.0 {
                f = 0.0;
            }
            let formatted = if f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{f:.0}")
            } else {
                format!("{f}")
            };
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "guarded by finite non-negative integer range check"
            )]
            let u = (f.fract() == 0.0 && (0.0..18_446_744_073_709_551_616.0).contains(&f))
                .then_some(f as u64);
            (formatted, u)
        }
    };
    let lower = expr.to_ascii_lowercase();
    if (lower.contains("0x") || lower.contains("0b"))
        && let Some(u) = exact_u64
    {
        let _ = write!(out, " (0x{u:x})");
    }
    ctx.reply(out)
}

#[cfg(test)]
mod tests {
    use rb_core::Request;
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;

    use super::*;

    #[test]
    fn calc_evaluates_math_safely() {
        let rt = crate::context::test_rt();
        let inv = parse(Request {
            msg: "calc (2^10 + 15) * 3".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx = SkillContext::for_test(
            &rt,
            &inv,
            "calc",
            "(2^10 + 15) * 3",
            Locale::En,
            1_796_947_200,
        );
        assert_eq!(
            run_calc(ctx).unwrap(),
            SkillOutcome::Reply(rb_core::Reply::text("3117"))
        );

        let eval = |expr: &str| {
            let inv = parse(Request {
                msg: format!("calc {expr}"),
                ..Default::default()
            })
            .unwrap();
            run_calc(SkillContext::for_test(
                &rt,
                &inv,
                "calc",
                expr,
                Locale::En,
                1_796_947_200,
            ))
        };
        assert_eq!(
            eval("1 << 4").unwrap(),
            SkillOutcome::Reply(rb_core::Reply::text("16"))
        );
        assert_eq!(
            eval("0xffffffffffffffff & 1").unwrap(),
            SkillOutcome::Reply(rb_core::Reply::text("1 (0x1)"))
        );
        assert_eq!(
            eval("0xffffffffffffffff & 0xffffffffffffffff").unwrap(),
            SkillOutcome::Reply(rb_core::Reply::text(
                "18446744073709551615 (0xffffffffffffffff)"
            ))
        );
        assert_eq!(
            eval("1e-13").unwrap(),
            SkillOutcome::Reply(rb_core::Reply::text("0.0000000000001"))
        );
        assert!(eval("1 << 64").is_err());
        assert!(eval("1 << -1").is_err());
        assert!(eval("3.5 & 1").is_err());
        assert!(eval("1e500").is_err());
        assert!(eval("1e308gb").is_err());
        assert_eq!(
            eval("1 << 63").unwrap(),
            SkillOutcome::Reply(rb_core::Reply::text("9223372036854775808"))
        );
        assert!(eval("0xffffffffffffffff << 1").is_err());

        for domain_expr in [
            "sqrt(-1)",
            "log(0)",
            "log(8, 1)",
            "ln(-1)",
            "clamp(5, 10, 2)",
        ] {
            let err = eval(domain_expr).unwrap_err();
            assert_eq!(
                err.render(Locale::En),
                CALC_TEXT.en.out_of_range,
                "expr={domain_expr}"
            );
        }
        for arity_expr in ["sqrt(1, 2)", "min()", "max()"] {
            let err = eval(arity_expr).unwrap_err();
            assert_eq!(
                err.render(Locale::En),
                CALC_TEXT.en.bad_syntax,
                "expr={arity_expr}"
            );
        }
        let unk = eval("foo(1)").unwrap_err();
        assert!(unk.render(Locale::En).contains("Unsupported function"));
    }
}
