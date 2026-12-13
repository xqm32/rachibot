//! Safe TDOP (Pratt) mathematical expression calculator (`calc`).

use std::fmt::Write as _;

use rb_core::i18n::{self, LocaleTable};
use rb_core::{DomainError, Result};

use crate::skills::{SkillContext, SkillOutcome};

const MAX_CALC_TOKENS: usize = 1024;
const MAX_CALC_DEPTH: usize = 64;

struct CalcText {
    syntax: &'static str,
    too_many_tokens: &'static str,
    trailing_tokens: &'static str,
    out_of_range: &'static str,
    unbalanced_parens: &'static str,
    div_zero: &'static str,
    bad_syntax: &'static str,
    unsupported_fn: &'static str,
}

static CALC_TEXT: LocaleTable<CalcText> = LocaleTable {
    zh: &CalcText {
        syntax: "/x calc <数学表达式>",
        too_many_tokens: "表达式过长（最多 1024 个词法单元）",
        trailing_tokens: "表达式末尾存在多余内容",
        out_of_range: "计算结果超出范围或未定义",
        unbalanced_parens: "括号不匹配或递归过深",
        div_zero: "除数或取模不能为 0",
        bad_syntax: "表达式语法有误",
        unsupported_fn: "不支持的函数或常量：{name}",
    },
    en: &CalcText {
        syntax: "/x calc <math expression>",
        too_many_tokens: "Expression too long (max 1024 tokens)",
        trailing_tokens: "Unexpected trailing tokens in expression",
        out_of_range: "Result is out of range or undefined",
        unbalanced_parens: "Mismatched parentheses or nesting too deep",
        div_zero: "Division or modulo by zero",
        bad_syntax: "Invalid expression syntax",
        unsupported_fn: "Unsupported function or identifier: {name}",
    },
};

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Eof,
    Num(f64),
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

fn unit_factor(suf: &str) -> Option<f64> {
    match suf {
        "tib" => Some(1024.0 * 1024.0 * 1024.0 * 1024.0),
        "gib" => Some(1024.0 * 1024.0 * 1024.0),
        "mib" => Some(1024.0 * 1024.0),
        "kib" => Some(1024.0),
        "tb" => Some(1e12),
        "gb" => Some(1e9),
        "mb" => Some(1e6),
        "kb" => Some(1e3),
        _ => None,
    }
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
                    let clean = src[dstart..i].replace('_', "");
                    let parsed = u64::from_str_radix(&clean, radix)
                        .map_err(|_| DomainError::bad_input(txt.bad_syntax))?;
                    #[allow(clippy::cast_precision_loss)]
                    push_tok(&mut tokens, Tok::Num(parsed as f64))?;
                    continue;
                }
                while i < bytes.len()
                    && (bytes[i].is_ascii_digit() || bytes[i] == b'.' || bytes[i] == b'_')
                {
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
                    if !has_exp {
                        i = save;
                    }
                }
                let clean = src[start..i].replace('_', "");
                let mut val: f64 = clean
                    .parse()
                    .map_err(|_| DomainError::bad_input(txt.bad_syntax))?;
                let suf_start = i;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                if i > suf_start {
                    let suf = src[suf_start..i].to_ascii_lowercase();
                    if let Some(factor) = unit_factor(&suf) {
                        val *= factor;
                    } else {
                        i = suf_start;
                    }
                }
                push_tok(&mut tokens, Tok::Num(val))?;
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                push_tok(&mut tokens, Tok::Ident(src[start..i].to_ascii_lowercase()))?;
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

    fn parse_expr(&mut self, min_bp: u8) -> Result<f64> {
        self.depth += 1;
        if self.depth > MAX_CALC_DEPTH {
            self.depth -= 1;
            return Err(DomainError::bad_input(self.txt.unbalanced_parens));
        }
        let res = self.parse_expr_inner(min_bp);
        self.depth -= 1;
        res
    }

    fn parse_expr_inner(&mut self, min_bp: u8) -> Result<f64> {
        let mut lhs = match self.next() {
            Tok::Num(v) => v,
            Tok::Plus => self.parse_expr(7)?,
            Tok::Minus => -self.parse_expr(7)?,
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
                        "pi" => std::f64::consts::PI,
                        "e" => std::f64::consts::E,
                        "tau" => std::f64::consts::TAU,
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

fn factorial(txt: &CalcText, v: f64) -> Result<f64> {
    if !v.is_finite() || v < 0.0 || v.fract() != 0.0 || v > 170.0 {
        return Err(DomainError::bad_input(txt.out_of_range));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let n = v as u64;
    let mut acc = 1.0_f64;
    for k in 2..=n {
        #[allow(clippy::cast_precision_loss)]
        {
            acc *= k as f64;
        }
    }
    Ok(acc)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn apply_bin_op(txt: &CalcText, op: &Tok, lhs: f64, rhs: f64) -> Result<f64> {
    let val = match op {
        Tok::Plus => lhs + rhs,
        Tok::Minus => lhs - rhs,
        Tok::Mul => lhs * rhs,
        Tok::Div => {
            if rhs == 0.0 {
                return Err(DomainError::bad_input(txt.div_zero));
            }
            lhs / rhs
        }
        Tok::Mod => {
            if rhs == 0.0 {
                return Err(DomainError::bad_input(txt.div_zero));
            }
            lhs % rhs
        }
        Tok::Pow => lhs.powf(rhs),
        Tok::BitAnd | Tok::BitOr => {
            let l = require_exact_i64(txt, lhs)?;
            let r = require_exact_i64(txt, rhs)?;
            #[allow(clippy::cast_precision_loss)]
            let res = if *op == Tok::BitAnd { l & r } else { l | r } as f64;
            res
        }
        Tok::Shl | Tok::Shr => {
            let l = require_exact_i64(txt, lhs)?;
            let r = require_exact_i64(txt, rhs)?;
            let Ok(shift) = u32::try_from(r) else {
                return Err(DomainError::bad_input(txt.out_of_range));
            };
            if shift >= 64 {
                return Err(DomainError::bad_input(txt.out_of_range));
            }
            #[allow(clippy::cast_precision_loss)]
            let res = if *op == Tok::Shl {
                l << shift
            } else {
                l >> shift
            } as f64;
            res
        }
        _ => return Err(DomainError::bad_input(txt.bad_syntax)),
    };
    if !val.is_finite() {
        return Err(DomainError::bad_input(txt.out_of_range));
    }
    Ok(val)
}

fn require_exact_i64(txt: &CalcText, val: f64) -> Result<i64> {
    if !val.is_finite()
        || val.fract() != 0.0
        || !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&val)
    {
        return Err(DomainError::bad_input(txt.out_of_range));
    }
    #[allow(clippy::cast_possible_truncation)]
    Ok(val as i64)
}

fn snap_trig_zero(arg: f64, res: f64) -> f64 {
    if arg.abs() >= 1.0 && res.abs() < 1e-12 {
        0.0
    } else {
        res
    }
}

fn eval_func(txt: &CalcText, name: &str, args: &[f64]) -> Result<f64> {
    let res = match (name, args) {
        ("sqrt", [x]) if *x >= 0.0 => x.sqrt(),
        ("abs", [x]) => x.abs(),
        ("sin", [x]) => snap_trig_zero(*x, x.sin()),
        ("cos", [x]) => snap_trig_zero(*x, x.cos()),
        ("tan", [x]) => snap_trig_zero(*x, x.tan()),
        ("log", [x]) if *x > 0.0 => x.log10(),
        ("log", [x, base]) if *x > 0.0 && *base > 0.0 && (*base - 1.0).abs() > f64::EPSILON => {
            x.ln() / base.ln()
        }
        ("ln", [x]) if *x > 0.0 => x.ln(),
        ("ceil", [x]) => x.ceil(),
        ("floor", [x]) => x.floor(),
        ("round", [x]) => x.round(),
        ("pow", [x, y]) => x.powf(*y),
        ("clamp", [x, lo, hi]) if lo <= hi => x.clamp(*lo, *hi),
        ("min", rest) if !rest.is_empty() => rest.iter().copied().fold(f64::INFINITY, f64::min),
        ("max", rest) if !rest.is_empty() => rest.iter().copied().fold(f64::NEG_INFINITY, f64::max),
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
    Ok(res)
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
    let mut val = parser.parse_expr(0)?;
    if !matches!(parser.peek(), Tok::Eof) {
        return Err(DomainError::bad_input(txt.trailing_tokens));
    }
    if !val.is_finite() {
        return Err(DomainError::bad_input(txt.out_of_range));
    }
    let rounded = val.round();
    if rounded != 0.0 && (val - rounded).abs() < 1e-12 && val.abs() < 1e15 {
        val = rounded;
    }
    if val == 0.0 {
        val = 0.0;
    }

    let mut out = if val.fract() == 0.0 && val.abs() < 1e15 {
        format!("{val:.0}")
    } else {
        format!("{val}")
    };
    let lower = expr.to_ascii_lowercase();
    if (lower.contains("0x") || lower.contains("0b"))
        && val.fract() == 0.0
        && (0.0..9_223_372_036_854_775_808.0).contains(&val)
    {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let int_val = val as u64;
        let _ = write!(out, " (0x{int_val:x})");
    }
    ctx.reply(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rb_core::Request;
    use rb_core::dsl::parse;
    use rb_core::i18n::Locale;

    use super::*;
    use crate::skills::TriggerKind;
    use crate::testing::test_runtime;

    #[test]
    fn calc_evaluates_math_safely() {
        let rt = test_runtime();
        let inv = parse(Request {
            msg: "calc (2^10 + 15) * 3".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx = SkillContext {
            rt: &rt,
            inv: &inv,
            trigger: TriggerKind::Command {
                word: "calc",
                arg: "(2^10 + 15) * 3",
            },
            locale: Locale::En,
            now_unix: 1_796_947_200,
        };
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
            run_calc(SkillContext {
                rt: &rt,
                inv: &inv,
                trigger: TriggerKind::Command {
                    word: "calc",
                    arg: expr,
                },
                locale: Locale::En,
                now_unix: 1_796_947_200,
            })
        };
        assert_eq!(
            eval("1 << 4").unwrap(),
            SkillOutcome::Reply(rb_core::Reply::text("16"))
        );
        assert!(eval("1 << 64").is_err());
        assert!(eval("1 << -1").is_err());
        assert!(eval("3.5 & 1").is_err());
    }
}
