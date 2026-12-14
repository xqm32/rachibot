//! 5-field cron schedule inspector (`cron`).

use rb_core::i18n::{self, LocaleTable};
use rb_core::time::{
    SHANGHAI_OFFSET_SECS, days_from_civil, days_in_month, unix_secs_to_utc_parts, weekday_from_days,
};
use rb_core::{DomainError, Result};

use crate::skills::{SkillContext, SkillOutcome};

struct CronText {
    syntax: &'static str,
    header: &'static str,
    next_header: &'static str,
    no_runs: &'static str,
    invalid: &'static str,
}

static CRON_TEXT: LocaleTable<CronText> = LocaleTable {
    zh: &CronText {
        syntax: "/x cron <分 时 日 月 周>（或 @daily 等宏）",
        header: "📋 分({min}) 时({hour}) 日({dom}) 月({mon}) 周({dow})",
        next_header: "📅 接下来 5 次触发 (Asia/Shanghai):",
        no_runs: "该 Cron 表达式在未来 4 年内没有匹配的触发时间",
        invalid: "Cron 表达式无效：{raw}",
    },
    en: &CronText {
        syntax: "/x cron <min hour dom month dow> (or macros like @daily)",
        header: "📋 min({min}) hour({hour}) dom({dom}) month({mon}) dow({dow})",
        next_header: "📅 Next 5 runs (Asia/Shanghai):",
        no_runs: "No matching cron triggers within the next 4 years",
        invalid: "Invalid cron expression: {raw}",
    },
};

#[derive(Clone, Copy)]
struct CronField {
    bits: u64,
    wild: bool,
}

impl CronField {
    const fn matches(self, val: u32) -> bool {
        (self.bits & (1_u64 << val)) != 0
    }
}

fn parse_cron_atom(
    raw: &str,
    min_val: u32,
    max_val: u32,
    is_month: bool,
    is_dow: bool,
) -> Option<u32> {
    let lower = raw.to_ascii_lowercase();
    if is_month {
        let m = match lower.as_str() {
            "jan" => 1,
            "feb" => 2,
            "mar" => 3,
            "apr" => 4,
            "may" => 5,
            "jun" => 6,
            "jul" => 7,
            "aug" => 8,
            "sep" => 9,
            "oct" => 10,
            "nov" => 11,
            "dec" => 12,
            _ => 0,
        };
        if m != 0 {
            return Some(m);
        }
    }
    if is_dow {
        let d = match lower.as_str() {
            "sun" => 0,
            "mon" => 1,
            "tue" => 2,
            "wed" => 3,
            "thu" => 4,
            "fri" => 5,
            "sat" => 6,
            _ => 99,
        };
        if d <= 6 {
            return Some(d);
        }
    }
    let n = raw.parse::<u32>().ok()?;
    let upper = if is_dow { 7 } else { max_val };
    (n >= min_val && n <= upper).then_some(n)
}

fn parse_cron_field(
    field: &str,
    min_val: u32,
    max_val: u32,
    is_month: bool,
    is_dow: bool,
) -> Option<CronField> {
    if field == "*" {
        let mut mask = 0_u64;
        for v in min_val..=max_val {
            mask |= 1_u64 << v;
        }
        return Some(CronField {
            bits: mask,
            wild: true,
        });
    }
    let mut mask = 0_u64;
    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        let (range_s, step) = match part.split_once('/') {
            Some((r, s)) => (r, s.parse::<u32>().ok().filter(|&n| n > 0)?),
            None => (part, 1),
        };
        let (lo, hi) = if range_s == "*" {
            (min_val, max_val)
        } else if let Some((a, b)) = range_s.split_once('-') {
            let va = parse_cron_atom(a, min_val, max_val, is_month, is_dow)?;
            let mut vb = parse_cron_atom(b, min_val, max_val, is_month, is_dow)?;
            if is_dow && vb == 0 && va > 0 {
                vb = 7;
            }
            if va > vb {
                return None;
            }
            (va, vb)
        } else {
            let mut v = parse_cron_atom(range_s, min_val, max_val, is_month, is_dow)?;
            if is_dow && v == 7 {
                v = 0;
            }
            (
                v,
                if step > 1 || part.contains('/') {
                    max_val
                } else {
                    v
                },
            )
        };
        let mut v = lo;
        while v <= hi {
            mask |= 1_u64 << (if is_dow && v == 7 { 0 } else { v });
            let Some(next) = v.checked_add(step) else {
                break;
            };
            v = next;
        }
    }
    (mask != 0).then_some(CronField {
        bits: mask,
        wild: field.trim().starts_with('*'),
    })
}

pub(crate) fn run_cron(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    const WDS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let txt = ctx.text(&CRON_TEXT);
    let raw = ctx.arg_or_ref();
    if raw.is_empty() {
        return Err(ctx.usage(txt.syntax, "/x cron */5 * * * *"));
    }
    let expanded = match raw.to_ascii_lowercase().as_str() {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        "@yearly" | "@annually" => "0 0 1 1 *",
        _ => raw,
    };
    let fields: Vec<&str> = expanded.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(ctx.usage(txt.syntax, "/x cron */5 * * * *"));
    }
    let invalid = || DomainError::bad_input(i18n::render(txt.invalid, &[("raw", raw)]));
    let min_f = parse_cron_field(fields[0], 0, 59, false, false).ok_or_else(invalid)?;
    let hour_f = parse_cron_field(fields[1], 0, 23, false, false).ok_or_else(invalid)?;
    let dom_f = parse_cron_field(fields[2], 1, 31, false, false).ok_or_else(invalid)?;
    let month_f = parse_cron_field(fields[3], 1, 12, true, false).ok_or_else(invalid)?;
    let weekday_f = parse_cron_field(fields[4], 0, 6, false, true).ok_or_else(invalid)?;

    let mut cur_sh = (ctx.now_unix.saturating_add(SHANGHAI_OFFSET_SECS)).div_euclid(60) * 60 + 60;
    let limit_sh = cur_sh + 4 * 366 * 86_400;
    let mut runs = Vec::with_capacity(5);
    while cur_sh < limit_sh && runs.len() < 5 {
        let (y, m, d, h, min, _) = unix_secs_to_utc_parts(cur_sh);
        if !month_f.matches(m) {
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            cur_sh = days_from_civil(ny, nm, 1) * 86_400;
            continue;
        }
        let wd = weekday_from_days(cur_sh.div_euclid(86_400));
        let day_ok = if !dom_f.wild && !weekday_f.wild {
            dom_f.matches(d) || weekday_f.matches(wd)
        } else {
            dom_f.matches(d) && weekday_f.matches(wd)
        };
        if !day_ok {
            let dim = days_in_month(y, m);
            cur_sh = if d < dim {
                days_from_civil(y, m, d + 1) * 86_400
            } else {
                let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
                days_from_civil(ny, nm, 1) * 86_400
            };
            continue;
        }
        if !hour_f.matches(h) {
            cur_sh += (60 - i64::from(min)) * 60;
            continue;
        }
        if !min_f.matches(min) {
            cur_sh += 60;
            continue;
        }
        runs.push(format!(
            "{}. {y:04}-{m:02}-{d:02} {h:02}:{min:02} ({})",
            runs.len() + 1,
            WDS[usize::try_from(wd).unwrap_or(0)]
        ));
        cur_sh += 60;
    }
    if runs.is_empty() {
        return Err(DomainError::bad_input(txt.no_runs));
    }

    let mut lines = vec![
        format!("⏰ Cron: {expanded}"),
        i18n::render(
            txt.header,
            &[
                ("min", fields[0]),
                ("hour", fields[1]),
                ("dom", fields[2]),
                ("mon", fields[3]),
                ("dow", fields[4]),
            ],
        ),
        txt.next_header.to_string(),
    ];
    lines.extend(runs);
    ctx.reply(lines.join("\n"))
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
    fn cron_computes_next_shanghai_runs() {
        let rt = test_runtime();
        let inv = parse(Request {
            msg: "cron */15 * * * *".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx = SkillContext {
            rt: &rt,
            inv: &inv,
            trigger: TriggerKind::Command {
                word: "cron",
                arg: "*/15 * * * *",
            },
            locale: Locale::En,
            now_unix: 1_796_947_200,
        };
        let SkillOutcome::Reply(rb_core::Reply::Text { text, .. }) = run_cron(ctx).unwrap() else {
            panic!();
        };
        assert!(text.contains("1. 2026-12-11 08:15"));
    }

    #[test]
    fn cron_step_near_u32_max_does_not_overflow() {
        let f = parse_cron_field("*/4294967295", 0, 59, false, false).unwrap();
        assert!(f.matches(0));
        assert!(!f.matches(1));

        let dow_every = parse_cron_field("7/1", 0, 6, false, true).unwrap();
        assert!((0..=6).all(|d| dow_every.matches(d)));

        let dow_even = parse_cron_field("7/2", 0, 6, false, true).unwrap();
        assert!(dow_even.matches(0));
        assert!(!dow_even.matches(1));
        assert!(dow_even.matches(2));
        assert!(dow_even.matches(4));
        assert!(dow_even.matches(6));

        let fri_sun = parse_cron_field("fri-sun", 0, 6, false, true).unwrap();
        assert!(fri_sun.matches(5));
        assert!(fri_sun.matches(6));
        assert!(fri_sun.matches(0));
        assert!(!fri_sun.matches(1));

        let stepped_wild = parse_cron_field("*/2", 1, 31, false, false).unwrap();
        assert!(stepped_wild.wild);

        let rt = test_runtime();
        let inv_neg = parse(Request {
            msg: "cron */15 * * * *".to_string(),
            ..Default::default()
        })
        .unwrap();
        let SkillOutcome::Reply(rb_core::Reply::Text { text, .. }) = run_cron(SkillContext {
            rt: &rt,
            inv: &inv_neg,
            trigger: TriggerKind::Command {
                word: "cron",
                arg: "*/15 * * * *",
            },
            locale: Locale::En,
            now_unix: -36_000, // 1969-12-31 14:00:00 UTC == 1969-12-31 22:00:00 +08
        })
        .unwrap() else {
            panic!();
        };
        assert!(text.contains("1. 1969-12-31 22:15"), "{text}");
    }
}
