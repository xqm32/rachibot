//! SSRF-safe network diagnostic skills: `ip` (`#z`), `resolve` (`#raw`), and `tls`/`cert`.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rb_core::i18n::{self, LocaleTable};
use rb_core::time::{days_from_civil, format_shanghai_date};
use rb_core::{DomainError, ErrorKind, Result};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::infra::http::netguard::{
    is_blocked_ip, resolve_public_socket_addrs, validate_public_port,
};
use crate::skills::net::percent_encode_component;
use crate::skills::{SkillContext, SkillOutcome};

const IP_API_BASE_URL: &str = "http://ip-api.com/json";
const IP_ZXINC_URL: &str = "https://ip.zxinc.org/api.php";
const DNS_GOOGLE_RESOLVE_URL: &str = "https://dns.google/resolve";

struct NetText {
    ip_syntax: &'static str,
    ip_no_loc: &'static str,
    ip_failed: &'static str,
    resolve_syntax: &'static str,
    resolve_empty: &'static str,
    tls_syntax: &'static str,
    tls_ssrf_blocked: &'static str,
    tls_handshake_failed: &'static str,
    tls_no_certs: &'static str,
    tls_untrusted: &'static str,
    tls_expired: &'static str,
    tls_expired_days: &'static str,
    tls_warn_days: &'static str,
    tls_ok_days: &'static str,
    tls_valid_fmt: &'static str,
}

static NET_TEXT: LocaleTable<NetText> = LocaleTable {
    zh: &NetText {
        ip_syntax: "/x ip <IPv4/IPv6 地址>（加 #z 使用国内库）",
        ip_no_loc: "未查到 {ip} 的归属地信息",
        ip_failed: "IP 归属地查询失败",
        resolve_syntax: "/x resolve <域名或URL>",
        resolve_empty: "未查到 {host} 的 DNS 解析记录 (status {status})",
        tls_syntax: "/x tls <域名[:端口]|URL>",
        tls_ssrf_blocked: "出于安全限制，禁止连接内网或保留地址进行 TLS 检测",
        tls_handshake_failed: "TLS 握手失败：{err}",
        tls_no_certs: "服务端未返回证书",
        tls_untrusted: "⚠️ 证书链验证未通过：{err}",
        tls_expired: "❌ 已过期",
        tls_expired_days: "❌ 已过期 {days} 天",
        tls_warn_days: "⚠️ 仅剩 {days} 天",
        tls_ok_days: "✅ 剩余 {days} 天",
        tls_valid_fmt: "⏳ 有效期: {nb} ~ {na} ({status})",
    },
    en: &NetText {
        ip_syntax: "/x ip <IPv4/IPv6> (add #z for CN DB)",
        ip_no_loc: "No location found for {ip}",
        ip_failed: "IP lookup failed",
        resolve_syntax: "/x resolve <domain or URL>",
        resolve_empty: "No DNS records found for {host} (status {status})",
        tls_syntax: "/x tls <host[:port]|URL>",
        tls_ssrf_blocked: "Refusing TLS inspection against private or reserved addresses",
        tls_handshake_failed: "TLS handshake failed: {err}",
        tls_no_certs: "No peer certificates returned by server",
        tls_untrusted: "⚠️ Certificate trust check failed: {err}",
        tls_expired: "❌ Expired",
        tls_expired_days: "❌ Expired {days} days ago",
        tls_warn_days: "⚠️ Only {days} days left",
        tls_ok_days: "✅ {days} days left",
        tls_valid_fmt: "⏳ Valid: {nb} ~ {na} ({status})",
    },
};

#[derive(Deserialize, Default)]
#[serde(default)]
struct ZxIncResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    data: ZxIncData,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ZxIncData {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    location: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct IpApiResp {
    #[serde(rename = "as", deserialize_with = "rb_core::deserialize_null_default")]
    asn: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    city: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    country: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    country_code: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    isp: String,
    lat: Option<f64>,
    lon: Option<f64>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    org: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    query: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    region: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    region_name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    status: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    timezone: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    zip: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    message: String,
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
    let raw = ctx.arg_or_ref();
    let Ok(addr) = raw.parse::<IpAddr>() else {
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
        let msg = if ip.message.is_empty() {
            txt.ip_failed.to_string()
        } else {
            ip.message
        };
        return Err(DomainError::bad_input(msg));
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
    if !trimmed.contains('.') || trimmed.starts_with('.') || trimmed.contains("..") {
        return None;
    }
    Some(host)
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

#[derive(Deserialize, Default)]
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

#[derive(Deserialize, Default)]
#[serde(default)]
struct DnsAnswer {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    data: String,
}

pub(crate) async fn run_resolve(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if ctx.arg().split_whitespace().count() > 1 {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&NET_TEXT);
    let raw = ctx.arg_or_ref();
    let Some(host) = extract_resolve_host(raw) else {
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

// ---------- SSRF-Hardened TLS Inspector + Zero-Dep ASN.1 DER X.509 Reader ----------

pub(crate) fn parse_tls_target(raw: &str) -> Option<(String, u16)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.contains("://") {
        let u = Url::parse(s).ok()?;
        if !u.username().is_empty() || u.password().is_some() {
            return None;
        }
        if u.port() == Some(0) {
            return None;
        }
        let host = u
            .host_str()?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = u.port().unwrap_or(443);
        return (!host.is_empty() && !host.contains(char::is_whitespace)).then_some((host, port));
    }
    let s = s.split('/').next().unwrap_or("");
    if s.contains('@') {
        return None;
    }
    if let Some((h, p)) = s.rsplit_once(':')
        && !s.starts_with('[')
        && !h.contains(':')
    {
        let port = p.parse::<u16>().ok().filter(|&v| v >= 1)?;
        return (!h.is_empty() && !h.contains(char::is_whitespace))
            .then_some((h.to_string(), port));
    }
    if let Some(rest) = s.strip_prefix('[')
        && let Some((h, tail)) = rest.split_once(']')
    {
        let port = if let Some(p) = tail.strip_prefix(':') {
            p.parse::<u16>().ok().filter(|&v| v >= 1)?
        } else if tail.is_empty() {
            443
        } else {
            return None;
        };
        return (!h.is_empty() && !h.contains(char::is_whitespace))
            .then_some((h.to_string(), port));
    }
    (!s.is_empty() && !s.contains(char::is_whitespace)).then_some((s.to_string(), 443))
}

#[derive(Debug)]
struct InspectCertVerifier {
    inner: Arc<WebPkiServerVerifier>,
    trust_error: Arc<Mutex<Option<String>>>,
}

impl ServerCertVerifier for InspectCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if let Err(err) = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) && let Ok(mut slot) = self.trust_error.lock()
            && slot.is_none()
        {
            *slot = Some(err.to_string());
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

struct SharedTlsMaterial {
    provider: Arc<rustls::crypto::CryptoProvider>,
    webpki: Arc<WebPkiServerVerifier>,
}

fn shared_tls_material() -> std::result::Result<&'static SharedTlsMaterial, &'static str> {
    static TLS_MAT: OnceLock<std::result::Result<SharedTlsMaterial, String>> = OnceLock::new();
    TLS_MAT
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
            let webpki =
                WebPkiServerVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
                    .build()
                    .map_err(|e| format!("tls verifier init: {e}"))?;
            Ok(SharedTlsMaterial { provider, webpki })
        })
        .as_ref()
        .map_err(String::as_str)
}

pub(crate) async fn run_tls(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if ctx.arg().split_whitespace().count() > 1 {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&NET_TEXT);
    let raw = ctx.arg_or_ref();
    let Some((host, port)) = parse_tls_target(raw) else {
        return Err(ctx.usage(txt.tls_syntax, "/x tls example.com"));
    };
    validate_public_port(port)?;

    if let Ok(ip) = host.parse::<IpAddr>()
        && is_blocked_ip(ip)
    {
        return Err(DomainError::bad_input(txt.tls_ssrf_blocked));
    }

    let server_name = ServerName::try_from(host.clone()).map_err(|_| {
        DomainError::bad_input(i18n::render(
            txt.tls_handshake_failed,
            &[("err", "invalid server name")],
        ))
    })?;
    let tls_mat = shared_tls_material().map_err(DomainError::internal)?;
    let trust_error = Arc::new(Mutex::new(None));
    let verifier = Arc::new(InspectCertVerifier {
        inner: Arc::clone(&tls_mat.webpki),
        trust_error: Arc::clone(&trust_error),
    });
    let mut tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::clone(&tls_mat.provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| DomainError::internal(format!("tls protocol versions: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls_cfg.resumption = rustls::client::Resumption::disabled();
    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let host_for_io = host.clone();
    let io_future = async move {
        let safe_addrs: Vec<SocketAddr> = if let Ok(ip) = host_for_io.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, port)]
        } else {
            resolve_public_socket_addrs(&host_for_io, port)
                .await
                .map_err(|e| {
                    if e.kind() == ErrorKind::InvalidInput {
                        DomainError::bad_input(txt.tls_ssrf_blocked)
                    } else {
                        DomainError::unavailable(i18n::render(
                            txt.tls_handshake_failed,
                            &[("err", &e.to_string())],
                        ))
                    }
                })?
        };
        if safe_addrs.is_empty() {
            return Err(DomainError::bad_input(txt.tls_ssrf_blocked));
        }
        let tcp = TcpStream::connect(safe_addrs.as_slice())
            .await
            .map_err(|e| {
                DomainError::unavailable(i18n::render(
                    txt.tls_handshake_failed,
                    &[("err", &e.to_string())],
                ))
            })?;
        connector.connect(server_name, tcp).await.map_err(|e| {
            DomainError::unavailable(i18n::render(
                txt.tls_handshake_failed,
                &[("err", &e.to_string())],
            ))
        })
    };
    let tls_stream = tokio::time::timeout(Duration::from_secs(10), io_future)
        .await
        .map_err(|_| {
            DomainError::unavailable(i18n::render(
                txt.tls_handshake_failed,
                &[("err", "timeout")],
            ))
        })??;

    let recorded_trust_err = trust_error.lock().ok().and_then(|mut g| g.take());
    let (_, conn) = tls_stream.get_ref();
    let ver = conn
        .protocol_version()
        .map_or("TLS", |v| v.as_str().unwrap_or("TLS"));
    let suite = conn
        .negotiated_cipher_suite()
        .map_or_else(String::new, |cs| format!(" · {:?}", cs.suite()));
    let Some(leaf) = conn.peer_certificates().and_then(|c| c.first()) else {
        return Err(DomainError::unavailable(txt.tls_no_certs));
    };
    let info = parse_x509_der(leaf.as_ref()).ok_or_else(|| {
        DomainError::unavailable(i18n::render(
            txt.tls_handshake_failed,
            &[("err", "malformed x509 certificate")],
        ))
    })?;

    let not_before_s = info
        .not_before
        .map_or_else(|| "?".to_string(), format_shanghai_date);
    let not_after_s = info
        .not_after
        .map_or_else(|| "?".to_string(), format_shanghai_date);
    let status = match info.not_after {
        Some(exp) if exp < ctx.now_unix => {
            let days = (ctx.now_unix - exp) / 86_400;
            if days == 0 {
                txt.tls_expired.to_string()
            } else {
                i18n::render(txt.tls_expired_days, &[("days", &days.to_string())])
            }
        }
        Some(exp) => {
            let days = (exp - ctx.now_unix) / 86_400;
            i18n::render(
                if days <= 14 {
                    txt.tls_warn_days
                } else {
                    txt.tls_ok_days
                },
                &[("days", &days.to_string())],
            )
        }
        None => "—".to_string(),
    };

    let sans = if info.sans.is_empty() {
        "—".to_string()
    } else if info.sans.len() > 8 {
        format!(
            "{} (+{} more)",
            info.sans[..8].join(", "),
            info.sans.len() - 8
        )
    } else {
        info.sans.join(", ")
    };
    let subject = if info.subject.is_empty() {
        &host
    } else {
        &info.subject
    };
    let issuer = if info.issuer.is_empty() {
        "—"
    } else {
        &info.issuer
    };

    let mut lines = vec![
        format!("🔒 {host} ({ver}{suite})"),
        format!("📜 Subject: {subject}"),
        format!("🏛️ Issuer: {issuer}"),
        format!("🌐 SANs: {sans}"),
        i18n::render(
            txt.tls_valid_fmt,
            &[
                ("nb", &not_before_s),
                ("na", &not_after_s),
                ("status", &status),
            ],
        ),
    ];
    if let Some(err) = recorded_trust_err {
        lines.push(i18n::render(txt.tls_untrusted, &[("err", &err)]));
    }
    ctx.reply(lines.join("\n"))
}

#[derive(Default)]
struct X509Info {
    subject: String,
    issuer: String,
    sans: Vec<String>,
    not_before: Option<i64>,
    not_after: Option<i64>,
}

fn der_tlv(mut data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let &tag = data.first()?;
    let &len_b = data.get(1)?;
    data = &data[2..];
    let len = if (len_b & 0x80) == 0 {
        usize::from(len_b)
    } else {
        let num_octets = usize::from(len_b & 0x7f);
        if num_octets == 0 || num_octets > 4 || data.len() < num_octets {
            return None;
        }
        let mut l = 0_usize;
        for &b in &data[..num_octets] {
            l = (l << 8) | usize::from(b);
        }
        data = &data[num_octets..];
        l
    };
    if data.len() < len {
        return None;
    }
    let (val, rest) = data.split_at(len);
    Some((tag, val, rest))
}

fn parse_der_name(mut body: &[u8]) -> String {
    let mut cn = None;
    let mut org = None;
    while let Some((tag, rdn, rest)) = der_tlv(body) {
        body = rest;
        if tag != 0x31 {
            continue;
        }
        let mut rdn_cur = rdn;
        while let Some((t2, attr, r2)) = der_tlv(rdn_cur) {
            rdn_cur = r2;
            if t2 != 0x30 {
                continue;
            }
            if let Some((0x06, oid, v_slice)) = der_tlv(attr)
                && let Some((_, val_bytes, _)) = der_tlv(v_slice)
                && let Ok(text) = std::str::from_utf8(val_bytes)
            {
                if oid == [0x55, 0x04, 0x03] {
                    cn = Some(text.to_string());
                } else if oid == [0x55, 0x04, 0x0A] && org.is_none() {
                    org = Some(text.to_string());
                }
            }
        }
    }
    cn.or(org).unwrap_or_default()
}

fn parse_der_time(tag: u8, bytes: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(bytes).ok()?;
    let (year, rest) = if tag == 0x17 && s.len() == 13 {
        let digits = s.strip_suffix('Z')?;
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let yy = digits.get(..2)?.parse::<i64>().ok()?;
        (
            if yy >= 50 { 1900 + yy } else { 2000 + yy },
            digits.get(2..)?,
        )
    } else if tag == 0x18 && s.len() == 15 {
        let digits = s.strip_suffix('Z')?;
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        (digits.get(..4)?.parse::<i64>().ok()?, digits.get(4..)?)
    } else {
        return None;
    };
    let month: u32 = rest.get(..2)?.parse().ok()?;
    let day: u32 = rest.get(2..4)?.parse().ok()?;
    let hour: i64 = rest.get(4..6)?.parse().ok()?;
    let min: i64 = rest.get(6..8)?.parse().ok()?;
    let sec: i64 = rest.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month) {
        return None;
    }
    let max_day = rb_core::time::days_in_month(year, month);
    if !(1..=max_day).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=59).contains(&sec)
    {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + min * 60 + sec)
}

fn parse_x509_der(der: &[u8]) -> Option<X509Info> {
    let (0x30, cert_body, _) = der_tlv(der)? else {
        return None;
    };
    let (0x30, mut tbs, _) = der_tlv(cert_body)? else {
        return None;
    };
    let mut info = X509Info::default();

    // Optional explicit version [0] (tag 0xA0)
    if tbs.first() == Some(&0xA0) {
        let (_, _, rest) = der_tlv(tbs)?;
        tbs = rest;
    }
    let (_, _, rest) = der_tlv(tbs)?; // serialNumber
    let (_, _, rest) = der_tlv(rest)?; // signature
    let (0x30, issuer_body, rest) = der_tlv(rest)? else {
        return None;
    };
    info.issuer = parse_der_name(issuer_body);

    let (0x30, val_body, rest) = der_tlv(rest)? else {
        return None;
    };
    if let Some((t_nb, b_nb, val_rest)) = der_tlv(val_body) {
        info.not_before = parse_der_time(t_nb, b_nb);
        if let Some((t_na, b_na, _)) = der_tlv(val_rest) {
            info.not_after = parse_der_time(t_na, b_na);
        }
    }

    let (0x30, subj_body, mut rest) = der_tlv(rest)? else {
        return None;
    };
    info.subject = parse_der_name(subj_body);

    while let Some((tag, body, next_rest)) = der_tlv(rest) {
        rest = next_rest;
        if tag != 0xA3 {
            continue;
        }
        let Some((0x30, mut exts, _)) = der_tlv(body) else {
            break;
        };
        while let Some((et, ext_body, erest)) = der_tlv(exts) {
            exts = erest;
            if et != 0x30 {
                continue;
            }
            let Some((0x06, oid, mut after_oid)) = der_tlv(ext_body) else {
                continue;
            };
            if oid != [0x55, 0x1D, 0x11] {
                continue;
            }
            if after_oid.first() == Some(&0x01) {
                let Some((_, _, a)) = der_tlv(after_oid) else {
                    continue;
                };
                after_oid = a;
            }
            if let Some((0x04, san_octets, _)) = der_tlv(after_oid)
                && let Some((0x30, mut san_seq, _)) = der_tlv(san_octets)
            {
                while let Some((st, sval, srest)) = der_tlv(san_seq) {
                    san_seq = srest;
                    if st == 0x82
                        && let Ok(dns) = std::str::from_utf8(sval)
                    {
                        info.sans.push(dns.to_string());
                    }
                }
            }
        }
    }
    Some(info)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parse_tls_targets_and_der_time() {
        assert_eq!(
            parse_tls_target("https://example.com:8443/path"),
            Some(("example.com".to_string(), 8443))
        );
        assert_eq!(
            parse_tls_target("https://[2606:4700::1]:8443/path"),
            Some(("2606:4700::1".to_string(), 8443))
        );
        assert_eq!(
            parse_tls_target("example.com"),
            Some(("example.com".to_string(), 443))
        );
        assert_eq!(parse_tls_target("https://user:pass@example.com"), None);
        assert_eq!(parse_der_time(0x17, b"261211000000Z"), Some(1_796_947_200));
        assert_eq!(parse_der_time(0x17, b"261311000000Z"), None);
        assert_eq!(parse_der_time(0x17, b"260229000000Z"), None);
        assert_eq!(parse_der_time(0x17, b"261211250000Z"), None);
        assert_eq!(parse_der_time(0x17, b"261211000000Zextra"), None);
        assert_eq!(parse_der_time(0x17, b"261211000000X"), None);
        assert_eq!(parse_der_time(0x17, b"+61211000000Z"), None);
        assert_eq!(parse_der_time(0x18, b"+0261211000000Z"), None);

        assert_eq!(parse_tls_target("https://example.com:0/path"), None);
        assert_eq!(parse_tls_target("[::1 2]:443"), None);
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
        assert!(ip_null.lon.is_none());
        assert_eq!(ip_null.status, "");

        let doh_arr: DnsGoogleResp =
            serde_json::from_str(r#"{"Status":null,"Answer":null,"Comment":["one","two"]}"#)
                .unwrap();
        assert_eq!(doh_arr.status, 0);
        assert_eq!(doh_arr.answer.len(), 0);
        assert_eq!(doh_arr.comment, "one; two");

        let doh_str: DnsGoogleResp = serde_json::from_str(r#"{"Comment":"solo"}"#).unwrap();
        assert_eq!(doh_str.comment, "solo");

        let doh_null: DnsGoogleResp = serde_json::from_str(r#"{"Comment":null}"#).unwrap();
        assert_eq!(doh_null.comment, "");
    }

    #[tokio::test]
    async fn network_multiword_prose_passes_while_invalid_single_arg_errors() {
        let rt = crate::testing::test_runtime();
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
            let out = crate::skills::dispatch_message(
                &rt,
                &inv,
                &inv.msg,
                rb_core::i18n::Locale::En,
                1_796_947_200,
            )
            .await
            .unwrap();
            assert_eq!(out, crate::skills::SkillOutcome::Pass, "msg={msg}");
        }

        for msg in ["ip notanip", "tls https://example.com:0"] {
            let inv = rb_core::dsl::parse(rb_core::Request {
                msg: msg.to_string(),
                ..Default::default()
            })
            .unwrap();
            let err = crate::skills::dispatch_message(
                &rt,
                &inv,
                &inv.msg,
                rb_core::i18n::Locale::En,
                1_796_947_200,
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), rb_core::ErrorKind::InvalidInput, "msg={msg}");
        }
    }

    #[test]
    fn tls_port_policy_and_cached_verifier_init() {
        assert!(validate_public_port(22).is_err());
        assert!(validate_public_port(3306).is_err());
        assert!(validate_public_port(443).is_ok());
        assert!(shared_tls_material().is_ok());
    }
}
