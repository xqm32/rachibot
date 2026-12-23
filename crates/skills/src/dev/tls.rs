//! SSRF-hardened TLS certificate inspector (`tls` / `cert`) with zero-dep ASN.1 DER X.509 reader.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use rb_core::i18n;
use rb_core::time::{days_from_civil, format_shanghai_date};
use rb_core::{DomainError, ErrorKind, Result, locale_text};
use rb_infra::http::netguard::{is_blocked_ip, resolve_public_socket_addrs, validate_public_port};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::{SkillContext, SkillOutcome};

locale_text!(TLS_TEXT (TlsText) => {
    syntax: {
        zh: "/x tls <域名[:端口]|URL>",
        en: "/x tls <host[:port]|URL>",
    },
    ssrf_blocked: {
        zh: "出于安全限制，禁止连接内网或保留地址进行 TLS 检测",
        en: "Refusing TLS inspection against private or reserved addresses",
    },
    handshake_failed: {
        zh: "TLS 握手失败：{err}",
        en: "TLS handshake failed: {err}",
    },
    no_certs: {
        zh: "服务端未返回证书",
        en: "No peer certificates returned by server",
    },
    untrusted: {
        zh: "⚠️ 证书链验证未通过：{err}",
        en: "⚠️ Certificate trust check failed: {err}",
    },
    expired: { zh: "❌ 已过期", en: "❌ Expired" },
    expired_days: { zh: "❌ 已过期 {days} 天", en: "❌ Expired {days} days ago" },
    warn_days: { zh: "⚠️ 仅剩 {days} 天", en: "⚠️ Only {days} days left" },
    ok_days: { zh: "✅ 剩余 {days} 天", en: "✅ {days} days left" },
    valid_fmt: {
        zh: "⏳ 有效期: {nb} ~ {na} ({status})",
        en: "⏳ Valid: {nb} ~ {na} ({status})",
    },
});

fn is_valid_tls_host(host: &str) -> bool {
    !host.is_empty()
        && !host.contains(char::is_whitespace)
        && (host.contains('.') || host.parse::<IpAddr>().is_ok())
}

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
        let host = u.host_str()?.trim_matches(['[', ']']).to_string();
        let port = u.port_or_known_default().unwrap_or(443);
        return (port > 0 && is_valid_tls_host(&host)).then_some((host, port));
    }
    if let Some(rest) = s.strip_prefix('[') {
        let (h, after) = rest.split_once(']')?;
        let port = if let Some(p_str) = after.strip_prefix(':') {
            p_str.parse::<u16>().ok().filter(|&p| p > 0)?
        } else if after.is_empty() {
            443
        } else {
            return None;
        };
        return is_valid_tls_host(h).then_some((h.to_string(), port));
    }
    if let Some((h, p_str)) = s.rsplit_once(':')
        && !h.contains(':')
        && p_str.bytes().all(|b| b.is_ascii_digit())
    {
        let port = p_str.parse::<u16>().ok().filter(|&p| p > 0)?;
        return is_valid_tls_host(h).then_some((h.to_string(), port));
    }
    is_valid_tls_host(s).then_some((s.to_string(), 443))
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

fn shared_crypto_provider() -> &'static Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: OnceLock<Arc<rustls::crypto::CryptoProvider>> = OnceLock::new();
    PROVIDER.get_or_init(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
}

pub(crate) async fn run_tls(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    if ctx.arg().split_whitespace().count() > 1 {
        return Ok(SkillOutcome::Pass);
    }
    let txt = ctx.text(&TLS_TEXT);
    let Some((host, port)) = parse_tls_target(ctx.arg_or_ref()) else {
        return Err(ctx.usage(txt.syntax, "/x tls example.com"));
    };
    validate_public_port(port)?;
    if let Ok(ip) = host.parse::<IpAddr>()
        && is_blocked_ip(ip)
    {
        return Err(DomainError::bad_input(txt.ssrf_blocked));
    }

    let server_name = ServerName::try_from(host.clone()).map_err(|_| {
        DomainError::bad_input(i18n::render(
            txt.handshake_failed,
            &[("err", "invalid server name")],
        ))
    })?;
    let webpki = rb_infra::shared_tls_verifier()
        .ok_or_else(|| DomainError::internal("tls verifier init failed"))?;
    let trust_error = Arc::new(Mutex::new(None));
    let verifier = Arc::new(InspectCertVerifier {
        inner: Arc::clone(webpki),
        trust_error: Arc::clone(&trust_error),
    });
    let mut tls_cfg =
        rustls::ClientConfig::builder_with_provider(Arc::clone(shared_crypto_provider()))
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
                        DomainError::bad_input(txt.ssrf_blocked)
                    } else {
                        DomainError::unavailable(i18n::render_fmt(
                            txt.handshake_failed,
                            &[("err", &e)],
                        ))
                    }
                })?
        };
        if safe_addrs.is_empty() {
            return Err(DomainError::bad_input(txt.ssrf_blocked));
        }
        let tcp = TcpStream::connect(safe_addrs.as_slice())
            .await
            .map_err(|e| {
                DomainError::unavailable(i18n::render_fmt(txt.handshake_failed, &[("err", &e)]))
            })?;
        connector.connect(server_name, tcp).await.map_err(|e| {
            DomainError::unavailable(i18n::render_fmt(txt.handshake_failed, &[("err", &e)]))
        })
    };
    let tls_stream = tokio::time::timeout(Duration::from_secs(10), io_future)
        .await
        .map_err(|_| {
            DomainError::unavailable(i18n::render(txt.handshake_failed, &[("err", "timeout")]))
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
        return Err(DomainError::unavailable(txt.no_certs));
    };
    let info = parse_x509_der(leaf.as_ref()).ok_or_else(|| {
        DomainError::unavailable(i18n::render(
            txt.handshake_failed,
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
                txt.expired.to_string()
            } else {
                i18n::render_fmt(txt.expired_days, &[("days", &days)])
            }
        }
        Some(exp) => {
            let days = (exp - ctx.now_unix) / 86_400;
            i18n::render_fmt(
                if days <= 14 {
                    txt.warn_days
                } else {
                    txt.ok_days
                },
                &[("days", &days)],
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
    let mut lines = vec![
        format!("🔒 {host} ({ver}{suite})"),
        format!(
            "📜 Subject: {}",
            if info.subject.is_empty() {
                &host
            } else {
                &info.subject
            }
        ),
        format!(
            "🏛️ Issuer: {}",
            if info.issuer.is_empty() {
                "—"
            } else {
                &info.issuer
            }
        ),
        format!("🌐 SANs: {sans}"),
        i18n::render(
            txt.valid_fmt,
            &[
                ("nb", &not_before_s),
                ("na", &not_after_s),
                ("status", &status),
            ],
        ),
    ];
    if let Some(err) = recorded_trust_err {
        lines.push(i18n::render(txt.untrusted, &[("err", &err)]));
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
    data = data.get(2..)?;
    let len = if (len_b & 0x80) == 0 {
        usize::from(len_b)
    } else {
        let num_octets = usize::from(len_b & 0x7f);
        if num_octets == 0 || num_octets > 4 || data.len() < num_octets {
            return None;
        }
        let mut l = 0_usize;
        for &b in data.get(..num_octets)? {
            l = (l << 8) | usize::from(b);
        }
        data = data.get(num_octets..)?;
        l
    };
    let (val, rest) = data.split_at_checked(len)?;
    Some((tag, val, rest))
}

fn parse_der_name(mut body: &[u8]) -> String {
    let (mut cn, mut org) = (None, None);
    while let Some((tag, rdn, rest)) = der_tlv(body) {
        body = rest;
        if tag != 0x31 {
            continue;
        }
        let mut rdn_cur = rdn;
        while let Some((t2, attr, r2)) = der_tlv(rdn_cur) {
            rdn_cur = r2;
            if t2 == 0x30
                && let Some((0x06, oid, v_slice)) = der_tlv(attr)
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
    if !(1..=12).contains(&month)
        || !(1..=rb_core::time::days_in_month(year, month)).contains(&day)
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
    if tbs.first() == Some(&0xA0) {
        let (_, _, rest) = der_tlv(tbs)?;
        tbs = rest;
    }
    let (_, _, rest) = der_tlv(tbs)?;
    let (_, _, rest) = der_tlv(rest)?;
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
    fn parse_tls_targets_der_time_and_shared_verifier() {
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
        assert_eq!(parse_tls_target("https://example.com:0/path"), None);
        assert_eq!(parse_tls_target("[::1 2]:443"), None);
        assert_eq!(parse_tls_target("hello"), None);
        assert_eq!(parse_der_time(0x17, b"261211000000Z"), Some(1_796_947_200));
        assert_eq!(parse_der_time(0x17, b"261311000000Z"), None);
        assert_eq!(parse_der_time(0x17, b"260229000000Z"), None);
        assert_eq!(parse_der_time(0x17, b"261211250000Z"), None);
        assert_eq!(parse_der_time(0x17, b"261211000000Zextra"), None);
        assert_eq!(parse_der_time(0x17, b"261211000000X"), None);
        assert_eq!(parse_der_time(0x17, b"+61211000000Z"), None);
        assert_eq!(parse_der_time(0x18, b"+0261211000000Z"), None);
        assert!(validate_public_port(22).is_err());
        assert!(validate_public_port(3306).is_err());
        assert!(validate_public_port(443).is_ok());
        assert!(rb_infra::shared_tls_verifier().is_some());
    }
}
