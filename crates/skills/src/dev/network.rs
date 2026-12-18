//! SSRF-safe network diagnostic skills: `ip` (`#z`), `resolve` (`#raw`), and re-exported `tls`/`cert`.

use std::net::IpAddr;

use rb_core::{DomainError, ErrorKind, Result, json_struct, locale_text};
use serde::Deserialize;
use url::Url;

pub(crate) use super::tls::run_tls;
use crate::net::percent_encode_component;
use crate::{SkillContext, SkillOutcome};

const IP_API_BASE_URL: &str = "http://ip-api.com/json";
const IP_ZXINC_URL: &str = "https://ip.zxinc.org/api.php";
const DNS_GOOGLE_RESOLVE_URL: &str = "https://dns.google/resolve";

locale_text!(NET_TEXT (NetText) => {
    ip_syntax: {
        zh: "/x ip <IPv4/IPv6 地址>（加 #z 使用国内库）",
        en: "/x ip <IPv4/IPv6> (add #z for CN DB)",
    },
    ip_no_loc: {
        zh: "未查到 {ip} 的归属地信息",
        en: "No location found for {ip}",
    },
    ip_failed: { zh: "IP 归属地查询失败", en: "IP lookup failed" },
    resolve_syntax: {
        zh: "/x resolve <域名或URL>",
        en: "/x resolve <domain or URL>",
    },
    resolve_empty: {
        zh: "未查到 {host} 的 DNS 解析记录 (status {status})",
        en: "No DNS records found for {host} (status {status})",
    },
});

json_struct! {
    struct ZxIncResp {
        data: ZxIncData,
    }
}

json_struct! {
    struct ZxIncData {
        location: String,
    }
}

json_struct! {
    #[serde(rename_all = "camelCase")]
    struct IpApiResp {
        #[serde(rename = "as")]
        asn: String,
        city: String,
        country: String,
        country_code: String,
        isp: String,
        lat: Option<f64>,
        lon: Option<f64>,
        org: String,
        query: String,
        region: String,
        region_name: String,
        status: String,
        timezone: String,
        zip: String,
        message: String,
    }
}

fn ip_with_code(name: &str, code: &str) -> String {
    if !name.is_empty() && !code.is_empty() {
        format!("{name} ({code})")
    } else if !name.is_empty() {
        name.to_string()
    } else {
        code.to_string()
    }
}

pub(crate) async fn run_ip(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if ctx.arg().split_whitespace().count() > 1 {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&NET_TEXT);
    let Ok(addr) = ctx.arg_or_ref().parse::<IpAddr>() else {
        return Err(ctx.usage(txt.ip_syntax, "/x ip 1.1.1.1"));
    };
    let target = addr.to_string();

    if ctx.has_tag("z") {
        let url = format!(
            "{IP_ZXINC_URL}?type=json&ip={}",
            percent_encode_component(&target)
        );
        let out: ZxIncResp = ctx.get_json(&url).await?;
        let loc_text = out.data.location.trim();
        if loc_text.is_empty() {
            return Err(ctx.not_found(txt.ip_no_loc, &[("ip", &target)]));
        }
        return ctx.reply(loc_text.to_string());
    }

    let url = format!("{IP_API_BASE_URL}/{}", percent_encode_component(&target));
    let ip: IpApiResp = ctx.get_json(&url).await?;
    if ip.status != "success" {
        return Err(DomainError::bad_input(if ip.message.is_empty() {
            txt.ip_failed.to_string()
        } else {
            ip.message
        }));
    }

    let c1 = ip_with_code(&ip.country, &ip.country_code);
    let c2 = ip_with_code(&ip.region_name, &ip.region);
    let c3 = format!("{} {}", ip.city, ip.zip).trim().to_string();
    let loc_parts: Vec<&str> = [c1.as_str(), c2.as_str(), c3.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    let mut lines = vec![
        format!("🧭 {}", ip.query),
        format!("🌍 {}", loc_parts.join(" · ")),
    ];
    if !ip.timezone.is_empty() {
        lines.push(format!("🕰️ {}", ip.timezone));
    }
    let net_parts: Vec<&str> = [ip.isp.as_str(), ip.org.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    if !net_parts.is_empty() {
        lines.push(format!("📡 {}", net_parts.join(" · ")));
    }
    if !ip.asn.is_empty() {
        lines.push(format!("🪪 {}", ip.asn));
    }
    if let (Some(lat), Some(lon)) = (ip.lat, ip.lon)
        && lat.is_finite()
        && lon.is_finite()
    {
        lines.push(format!("📍 https://maps.google.com/?q={lat},{lon}"));
    }
    ctx.reply(lines.join("\n"))
}

fn extract_resolve_host(raw: &str) -> Option<String> {
    let host = if raw.contains("://") {
        Url::parse(raw).ok()?.host_str()?.to_string()
    } else {
        raw.to_string()
    };
    if host.is_empty()
        || host.contains(['/', '?', '#', '\\', ':'])
        || host.contains(char::is_whitespace)
    {
        return None;
    }
    let trimmed = host.trim_end_matches('.');
    (trimmed.contains('.') && !trimmed.starts_with('.') && !trimmed.contains("..")).then_some(host)
}

fn deserialize_string_or_vec<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        Str(String),
        Vec(Vec<String>),
    }
    match Option::<StringOrVec>::deserialize(deserializer)? {
        None => Ok(String::new()),
        Some(StringOrVec::Str(s)) => Ok(s),
        Some(StringOrVec::Vec(items)) => Ok(items
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("; ")),
    }
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct DnsGoogleResp {
    #[serde(
        rename = "Status",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    status: i64,
    #[serde(
        rename = "Answer",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    answer: Vec<DnsAnswer>,
    #[serde(rename = "Comment", deserialize_with = "deserialize_string_or_vec")]
    comment: String,
}

json_struct! {
    struct DnsAnswer {
        data: String,
    }
}

pub(crate) async fn run_resolve(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if ctx.arg().split_whitespace().count() > 1 {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&NET_TEXT);
    let Some(host) = extract_resolve_host(ctx.arg_or_ref()) else {
        return Err(ctx.usage(txt.resolve_syntax, "/x resolve example.com"));
    };
    let url = format!(
        "{DNS_GOOGLE_RESOLVE_URL}?name={}",
        percent_encode_component(&host)
    );
    let bytes = ctx.get_bytes(&url, &[]).await?;
    if ctx.has_tag("raw") {
        let val: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| {
            DomainError::wrap(ErrorKind::Unavailable, format!("decode dns json: {e}"), e)
        })?;
        return ctx.reply_json(val);
    }
    let data: DnsGoogleResp = serde_json::from_slice(&bytes).map_err(|e| {
        DomainError::wrap(ErrorKind::Unavailable, format!("decode dns json: {e}"), e)
    })?;
    if data.answer.is_empty() {
        if !data.comment.is_empty() {
            return Err(DomainError::not_found(data.comment));
        }
        let st = data.status.to_string();
        return Err(ctx.not_found(txt.resolve_empty, &[("host", &host), ("status", &st)]));
    }
    let lines: Vec<String> = data.answer.into_iter().map(|a| a.data).collect();
    ctx.reply(lines.join("\n"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn ip_and_dns_dtos_and_host_validation() {
        assert_eq!(extract_resolve_host("bad host.com"), None);
        assert_eq!(extract_resolve_host("example.com:80"), None);
        assert_eq!(
            extract_resolve_host("example.com"),
            Some("example.com".to_string())
        );

        let ip_null: IpApiResp =
            serde_json::from_str(r#"{"status":null,"lat":null,"lon":null,"query":"1.1.1.1"}"#)
                .unwrap();
        assert!(ip_null.lat.is_none());
        assert_eq!(ip_null.status, "");

        let doh_arr: DnsGoogleResp =
            serde_json::from_str(r#"{"Status":null,"Answer":null,"Comment":["one","two"]}"#)
                .unwrap();
        assert_eq!(doh_arr.status, 0);
        assert_eq!(doh_arr.comment, "one; two");
        assert_eq!(
            serde_json::from_str::<DnsGoogleResp>(r#"{"Comment":"solo"}"#)
                .unwrap()
                .comment,
            "solo"
        );
        assert_eq!(
            serde_json::from_str::<DnsGoogleResp>(r#"{"Comment":null}"#)
                .unwrap()
                .comment,
            ""
        );
    }

    #[tokio::test]
    async fn network_multiword_prose_passes_while_invalid_single_arg_errors() {
        let rt = crate::context::test_rt();
        let pref = rb_store::UserPref::default();
        for msg in [
            "ip forwarding on linux",
            "tls 1.3 handshake explained",
            "cert rotation with certbot",
        ] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let out = crate::dispatch_message(
                &rt,
                &inv,
                &pref,
                &inv.msg,
                rb_core::i18n::Locale::En,
                1_796_947_200,
            )
            .await
            .unwrap();
            assert_eq!(out, crate::SkillOutcome::Pass, "msg={msg}");
        }
        for msg in ["ip notanip", "tls https://example.com:0"] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let err = crate::dispatch_message(
                &rt,
                &inv,
                &pref,
                &inv.msg,
                rb_core::i18n::Locale::En,
                1_796_947_200,
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "msg={msg}");
        }
    }
}
