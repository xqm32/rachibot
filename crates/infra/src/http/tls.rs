//! SSRF-hardened TLS certificate inspection handshake helper.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rb_core::{DomainError, Result};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::netguard::{is_blocked_ip, resolve_public_socket_addrs, validate_public_port};

/// Result of inspecting a remote server's TLS handshake and leaf certificate.
#[derive(Debug, Clone)]
pub struct TlsInspection {
    /// Negotiated TLS protocol version label (e.g. `"TLSv1_3"`).
    pub protocol_version: String,
    /// Negotiated cipher suite display suffix (e.g. `" · TLS13_AES_256_GCM_SHA384"`).
    pub cipher_suite: String,
    /// Raw DER bytes of the server's leaf certificate.
    pub leaf_cert_der: Vec<u8>,
    /// Trust verification error message when chain validation failed, if any.
    pub trust_error: Option<String>,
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

/// Performs an SSRF-guarded TLS handshake against `host:port` (10s timeout) and returns metadata
/// plus the raw leaf certificate DER for offline inspection.
///
/// Blocked private/reserved targets return [`rb_core::ErrorKind::InvalidInput`]; transport/TLS failures
/// return [`rb_core::ErrorKind::Unavailable`].
pub async fn inspect_public_tls(host: &str, port: u16) -> Result<TlsInspection> {
    validate_public_port(port)?;
    let trimmed = host.trim();
    let normalized = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .filter(|inner| inner.parse::<std::net::Ipv6Addr>().is_ok())
        .unwrap_or(trimmed);
    let parsed_ip = normalized.parse::<IpAddr>().ok();
    if let Some(ip) = parsed_ip
        && is_blocked_ip(ip)
    {
        return Err(DomainError::bad_input(
            "blocked private or reserved target address",
        ));
    }
    let server_name = match parsed_ip {
        Some(ip) => ServerName::IpAddress(ip.into()),
        None => ServerName::try_from(normalized.to_string())
            .map_err(|_| DomainError::unavailable("invalid server name"))?,
    };
    let webpki = super::shared_tls_verifier()
        .ok_or_else(|| DomainError::internal("tls verifier init failed"))?;
    let trust_error = Arc::new(Mutex::new(None));
    let verifier = Arc::new(InspectCertVerifier {
        inner: Arc::clone(webpki),
        trust_error: Arc::clone(&trust_error),
    });
    let mut tls_cfg =
        rustls::ClientConfig::builder_with_provider(Arc::clone(super::shared_crypto_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| DomainError::internal(format!("tls protocol versions: {e}")))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
    tls_cfg.resumption = rustls::client::Resumption::disabled();
    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let host_for_io = normalized.to_string();

    let io_future = async move {
        let safe_addrs: Vec<SocketAddr> = if let Some(ip) = parsed_ip {
            vec![SocketAddr::new(ip, port)]
        } else {
            resolve_public_socket_addrs(&host_for_io, port).await?
        };
        if safe_addrs.is_empty() {
            return Err(DomainError::bad_input(
                "blocked private or reserved target address",
            ));
        }
        let tcp = TcpStream::connect(safe_addrs.as_slice())
            .await
            .map_err(|e| DomainError::unavailable(e.to_string()))?;
        connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| DomainError::unavailable(e.to_string()))
    };

    let tls_stream = tokio::time::timeout(Duration::from_secs(10), io_future)
        .await
        .map_err(|_| DomainError::unavailable("timeout"))??;

    let recorded_trust_err = trust_error.lock().ok().and_then(|mut g| g.take());
    let (_, conn) = tls_stream.get_ref();
    let protocol_version = conn
        .protocol_version()
        .map_or("TLS", |v| v.as_str().unwrap_or("TLS"))
        .to_string();
    let cipher_suite = conn
        .negotiated_cipher_suite()
        .map_or_else(String::new, |cs| format!(" · {:?}", cs.suite()));
    let Some(leaf) = conn.peer_certificates().and_then(|c| c.first()) else {
        return Ok(TlsInspection {
            protocol_version,
            cipher_suite,
            leaf_cert_der: Vec::new(),
            trust_error: recorded_trust_err,
        });
    };
    Ok(TlsInspection {
        protocol_version,
        cipher_suite,
        leaf_cert_der: leaf.as_ref().to_vec(),
        trust_error: recorded_trust_err,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_core::ErrorKind;

    #[tokio::test]
    async fn inspect_public_tls_validates_ip_literals_brackets_and_ports() {
        let ipv6_err = inspect_public_tls("[::1]", 443).await.unwrap_err();
        assert_eq!(ipv6_err.kind(), ErrorKind::InvalidInput);

        let ipv4_err = inspect_public_tls("127.0.0.1", 443).await.unwrap_err();
        assert_eq!(ipv4_err.kind(), ErrorKind::InvalidInput);

        let bracket_host_err = inspect_public_tls("[example.com]", 443).await.unwrap_err();
        assert_eq!(bracket_host_err.kind(), ErrorKind::Unavailable);

        let port_err = inspect_public_tls("example.com", 22).await.unwrap_err();
        assert_eq!(port_err.kind(), ErrorKind::InvalidInput);
    }
}
