//! SSRF guard: IPv4/IPv6 CIDR filtering, URL validation, redirect policy, and DNS resolver.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rb_core::{DomainError, ErrorKind, Result};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use tokio::sync::Semaphore;
use url::Url;

const MAX_SAFE_REDIRECTS: usize = 10;
const PUBLIC_DNS_CONCURRENCY: usize = 2;
const PUBLIC_DNS_TIMEOUT: Duration = Duration::from_secs(10);

fn public_dns_sem() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(PUBLIC_DNS_CONCURRENCY)))
}

/// Reports whether `ip` targets loopback, private, link-local, CGNAT, NAT64, multicast,
/// unspecified, or documentation/reserved ranges that must never be reached by untrusted fetches.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    let normalized = match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 @ IpAddr::V4(_) => v4,
    };

    match normalized {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(ip: Ipv4Addr) -> bool {
    if ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_unspecified()
    {
        return true;
    }
    let [a, b, c, _] = ip.octets();
    // 0.0.0.0/8 ("this network")
    if a == 0 {
        return true;
    }
    // 100.64.0.0/10 (CGNAT RFC 6598)
    if a == 100 && (64..=127).contains(&b) {
        return true;
    }
    // 192.0.0.0/24 (IETF protocol assignments)
    if a == 192 && b == 0 && c == 0 {
        return true;
    }
    // 192.0.2.0/24 (TEST-NET-1)
    if a == 192 && b == 0 && c == 2 {
        return true;
    }
    // 198.18.0.0/15 (Benchmarking)
    if a == 198 && (b == 18 || b == 19) {
        return true;
    }
    // 198.51.100.0/24 (TEST-NET-2)
    if a == 198 && b == 51 && c == 100 {
        return true;
    }
    // 203.0.113.0/24 (TEST-NET-3)
    if a == 203 && b == 0 && c == 113 {
        return true;
    }
    // 240.0.0.0/4 (Reserved / Class E)
    if a >= 240 {
        return true;
    }
    false
}

fn is_blocked_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback()
        || ip.is_multicast()
        || ip.is_unspecified()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
    {
        return true;
    }
    let segs = ip.segments();
    // Strict allowlist: only global unicast 2000::/3 is eligible.
    if (segs[0] & 0xe000) != 0x2000 {
        return true;
    }
    // 2001::/32 (Teredo) and 2001:db8::/32 (Documentation)
    if segs[0] == 0x2001 && (segs[1] == 0x0000 || segs[1] == 0x0db8) {
        return true;
    }
    // 2001:2::/48 (Benchmarking) and 2001:3::/32 (AMT)
    if segs[0] == 0x2001 && ((segs[1] == 0x0002 && segs[2] == 0x0000) || segs[1] == 0x0003) {
        return true;
    }
    // 2001:10::/28 (ORCHID) and 2001:20::/28 (ORCHIDv2)
    if segs[0] == 0x2001 && ((segs[1] & 0xfff0) == 0x0010 || (segs[1] & 0xfff0) == 0x0020) {
        return true;
    }
    // 2002::/16 (6to4 embeds IPv4)
    if segs[0] == 0x2002 {
        return true;
    }
    // 3fff::/20 (Documentation, RFC 9637)
    if segs[0] == 0x3fff && (segs[1] & 0xf000) == 0x0000 {
        return true;
    }
    false
}

/// Validates that `u` uses `http`/`https`, has a host, carries no embedded credentials,
/// and does not directly reference a blocked literal IP address.
pub fn validate_public_url(u: &Url) -> Result<()> {
    if !matches!(u.scheme(), "http" | "https") {
        return Err(DomainError::bad_input(format!(
            "disallowed URL scheme {:?}",
            u.scheme()
        )));
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err(DomainError::bad_input("disallowed URL with credentials"));
    }
    let Some(host) = u.host_str().filter(|h| !h.is_empty()) else {
        return Err(DomainError::bad_input("disallowed URL with empty host"));
    };
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = clean_host.parse::<IpAddr>()
        && is_blocked_ip(ip)
    {
        return Err(DomainError::bad_input(format!(
            "ssrf blocked: target ip {ip} is not allowed"
        )));
    }
    Ok(())
}

/// Builds a bounded redirect [`Policy`] (`<= 10` hops) enforcing [`validate_public_url`] on every hop.
pub fn safe_redirect_policy() -> Policy {
    Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_SAFE_REDIRECTS {
            return attempt.error(format!("stopped after {MAX_SAFE_REDIRECTS} redirects"));
        }
        if let Err(err) = validate_public_url(attempt.url()) {
            return attempt.error(err);
        }
        attempt.follow()
    })
}

/// Resolves `(host, port)` and rejects the entire lookup if no public addresses exist or any IP is blocked.
pub async fn resolve_public_socket_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    let deadline = Instant::now() + PUBLIC_DNS_TIMEOUT;
    let permit = tokio::time::timeout(
        PUBLIC_DNS_TIMEOUT,
        Arc::clone(public_dns_sem()).acquire_owned(),
    )
    .await
    .map_err(|_| {
        DomainError::unavailable(format!(
            "dns lookup timed out after {}s",
            PUBLIC_DNS_TIMEOUT.as_secs()
        ))
    })?
    .map_err(|e| {
        DomainError::wrap(
            ErrorKind::Unavailable,
            format!("dns semaphore closed: {e}"),
            e,
        )
    })?;
    let host_owned = host.to_string();
    let remaining = deadline.saturating_duration_since(Instant::now());
    let join_res = tokio::time::timeout(
        remaining,
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            (host_owned.as_str(), port)
                .to_socket_addrs()
                .map(Vec::from_iter)
        }),
    )
    .await
    .map_err(|_| {
        DomainError::unavailable(format!(
            "dns lookup timed out after {}s",
            PUBLIC_DNS_TIMEOUT.as_secs()
        ))
    })?;
    let addrs = join_res
        .map_err(|e| DomainError::wrap(ErrorKind::Unavailable, format!("dns task failed: {e}"), e))?
        .map_err(|e| {
            DomainError::wrap(ErrorKind::Unavailable, format!("dns lookup failed: {e}"), e)
        })?;

    if addrs.is_empty() {
        return Err(DomainError::unavailable(format!(
            "dns returned no addresses for {host}"
        )));
    }
    for addr in &addrs {
        if is_blocked_ip(addr.ip()) {
            return Err(DomainError::bad_input(format!(
                "ssrf blocked: target ip {} is not allowed",
                addr.ip()
            )));
        }
    }
    Ok(addrs)
}

/// DNS resolver for untrusted public fetches that rejects any hostname resolving to a blocked IP.
#[derive(Debug, Default, Clone, Copy)]
pub struct SafePublicResolver;

impl Resolve for SafePublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = resolve_public_socket_addrs(&host, 0)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Reports whether an untrusted fetch failure was caused by SSRF/DNS/URL policy blocking.
pub fn is_blocked_fetch_error(err: &reqwest::Error) -> bool {
    if err.is_builder() || err.is_redirect() {
        return true;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(cur) = source {
        if let Some(domain_err) = cur.downcast_ref::<DomainError>()
            && domain_err.kind() == ErrorKind::InvalidInput
        {
            return true;
        }
        source = cur.source();
    }
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("ssrf blocked") || lower.contains("disallowed") || lower.contains("invalid url")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn blocked_ip_ranges() {
        for raw in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.5",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "198.18.0.1",
            "240.0.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "64:ff9b::1",
            "100::1",
            "2001:db8::1",
            "2001:2::1",
            "2001:10::1",
            "2002:c0a8:0101::",
            "3fff::1",
            "4000::1",
        ] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_blocked_ip(ip), "expected {raw} to be blocked");
        }

        for raw in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!is_blocked_ip(ip), "expected {raw} to be allowed");
        }
    }

    #[test]
    fn validate_urls() {
        assert!(validate_public_url(&Url::parse("https://example.com/a").unwrap()).is_ok());
        assert!(validate_public_url(&Url::parse("http://127.0.0.1/").unwrap()).is_err());
        assert!(
            validate_public_url(&Url::parse("http://[::ffff:169.254.169.254]/").unwrap()).is_err()
        );
        assert!(validate_public_url(&Url::parse("file:///etc/passwd").unwrap()).is_err());
        assert!(
            validate_public_url(&Url::parse("https://user:pass@example.com/").unwrap()).is_err()
        );
    }
}
