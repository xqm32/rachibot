//! IPv4 / IPv6 CIDR subnetting skill (`cidr`).

use std::net::IpAddr;

use rb_core::i18n::LocaleTable;
use rb_core::{DomainError, Result};

use crate::skills::{SkillContext, SkillOutcome};

struct CidrText {
    syntax: &'static str,
    invalid: &'static str,
}

static CIDR_TEXT: LocaleTable<CidrText> = LocaleTable {
    zh: &CidrText {
        syntax: "/x cidr <IP/前缀长度>",
        invalid: "CIDR 网段格式无效，请检查 IP 与掩码长度\n示例：/x cidr 192.168.1.0/24",
    },
    en: &CidrText {
        syntax: "/x cidr <IP/prefix>",
        invalid: "Invalid CIDR prefix; check IP and mask length\nExample: /x cidr 192.168.1.0/24",
    },
};

pub(crate) fn run_cidr(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&CIDR_TEXT);
    let raw = ctx.arg_or_ref();
    if raw.is_empty() {
        return Err(ctx.usage(txt.syntax, "/x cidr 192.168.1.0/24"));
    }
    let Some((ip_s, prefix_s)) = raw.split_once('/') else {
        return Err(DomainError::bad_input(txt.invalid));
    };
    let Ok(ip) = ip_s.trim().parse::<IpAddr>() else {
        return Err(DomainError::bad_input(txt.invalid));
    };
    let Ok(bits) = prefix_s.trim().parse::<u32>() else {
        return Err(DomainError::bad_input(txt.invalid));
    };

    match ip {
        IpAddr::V4(v4) if bits <= 32 => {
            let mask = if bits == 0 {
                0_u32
            } else {
                !0_u32 << (32 - bits)
            };
            let wildcard = !mask;
            let net_int = u32::from(v4) & mask;
            let bcast_int = net_int | wildcard;
            let total = 1_u64 << (32 - bits);
            let (usable, first, last) = match bits {
                32 => (1, net_int, net_int),
                31 => (2, net_int, bcast_int),
                _ => (total - 2, net_int + 1, bcast_int - 1),
            };
            let fmt4 = |n: u32| std::net::Ipv4Addr::from(n).to_string();
            ctx.reply(
                [
                    format!("🌐 CIDR: {}/{bits}", fmt4(net_int)),
                    format!("🎭 Netmask: {} (Wildcard: {})", fmt4(mask), fmt4(wildcard)),
                    format!(
                        "📡 Network: {} | Broadcast: {}",
                        fmt4(net_int),
                        fmt4(bcast_int)
                    ),
                    format!("🖥️ Range: {} - {}", fmt4(first), fmt4(last)),
                    format!("🔢 Hosts: {total} total ({usable} usable)"),
                ]
                .join("\n"),
            )
        }
        IpAddr::V6(v6) if bits <= 128 => {
            let mask = if bits == 0 {
                0_u128
            } else {
                !0_u128 << (128 - bits)
            };
            let net_int = u128::from(v6) & mask;
            let end_int = net_int | !mask;
            let total_text = if bits == 0 {
                "340282366920938463463374607431768211456".to_string()
            } else {
                (1_u128 << (128 - bits)).to_string()
            };
            let start_addr = std::net::Ipv6Addr::from(net_int);
            let end_addr = std::net::Ipv6Addr::from(end_int);
            ctx.reply(
                [
                    format!("🌐 CIDR (IPv6): {start_addr}/{bits}"),
                    format!("📡 Start: {start_addr}"),
                    format!("🏁 End: {end_addr}"),
                    format!("🔢 Addresses: {total_text}"),
                ]
                .join("\n"),
            )
        }
        _ => Err(DomainError::bad_input(txt.invalid)),
    }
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
    fn cidr_formats_ipv4_subnet() {
        let rt = test_runtime();
        let inv = parse(Request {
            msg: "cidr 192.168.1.42/24".to_string(),
            ..Default::default()
        })
        .unwrap();
        let ctx = SkillContext {
            rt: &rt,
            inv: &inv,
            trigger: TriggerKind::Command {
                word: "cidr",
                arg: "192.168.1.42/24",
            },
            locale: Locale::En,
            now_unix: 1_796_947_200,
        };
        let SkillOutcome::Reply(rb_core::Reply::Text { text, .. }) = run_cidr(ctx).unwrap() else {
            panic!();
        };
        assert!(text.contains("Network: 192.168.1.0 | Broadcast: 192.168.1.255"));
    }
}
