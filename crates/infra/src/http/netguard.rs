//! SSRF guard: IPv4/IPv6 CIDR filtering, URL validation, redirect policy, and DNS resolver.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rb_core::{DomainError, ErrorKind, Result};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use tokio::sync::{Semaphore, watch};
use url::Url;

const MAX_SAFE_REDIRECTS: usize = 5;
const PUBLIC_DNS_CONCURRENCY: usize = 6;
const PUBLIC_DNS_TIMEOUT: Duration = Duration::from_secs(10);
const DNS_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_DNS_CACHE_ENTRIES: usize = 256;
const BLOCKED_DB_ADMIN_PORTS: &[u16] = &[
    1433, 1521, 2375, 2376, 3306, 5432, 6379, 6380, 9200, 11211, 27017,
];

fn public_dns_sem() -> &'static Arc<Semaphore> {
    static SEM: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(Semaphore::new(PUBLIC_DNS_CONCURRENCY)))
}

#[derive(Debug, Clone)]
enum DnsResolveError {
    Blocked(String),
    Timeout(String),
    Unavailable(String),
}

impl DnsResolveError {
    fn to_domain_error(&self) -> DomainError {
        match self {
            Self::Blocked(msg) => DomainError::bad_input(msg.clone()),
            Self::Timeout(msg) | Self::Unavailable(msg) => DomainError::unavailable(msg.clone()),
        }
    }
}

type DnsOutcome = std::result::Result<Arc<[IpAddr]>, DnsResolveError>;
type DnsCacheMap = Mutex<HashMap<String, (Arc<[IpAddr]>, Instant)>>;
type InFlightMap = Mutex<HashMap<String, Arc<watch::Sender<Option<DnsOutcome>>>>>;

fn dns_cache() -> &'static DnsCacheMap {
    static CACHE: OnceLock<DnsCacheMap> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn dns_in_flight() -> &'static InFlightMap {
    static IN_FLIGHT: OnceLock<InFlightMap> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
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
    // 192.88.99.0/24 (Deprecated 6to4 relay anycast)
    if a == 192 && b == 88 && c == 99 {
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
    // NAT64: 64:ff9b::/96 and 64:ff9b:1::/48, plus Discard-Only 100::/64
    if (segs[0] == 0x0064 && segs[1] == 0xff9b)
        || (segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0)
    {
        return true;
    }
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

/// Validates that an untrusted public fetch or TLS diagnostic port is allowed
/// (`80`, `443`, or non-DB/admin port `>= 1024`).
pub fn validate_public_port(port: u16) -> Result<()> {
    let port_ok = match port {
        0 => false,
        80 | 443 => true,
        p if p < 1024 => false,
        p => !BLOCKED_DB_ADMIN_PORTS.contains(&p),
    };
    if !port_ok {
        return Err(DomainError::bad_input(format!(
            "disallowed URL port {port}"
        )));
    }
    Ok(())
}

/// Validates that `u` uses `http`/`https`, has a host, carries no embedded credentials,
/// targets a permitted port (`80`, `443`, or non-DB/admin `>= 1024`), and does not directly
/// reference a blocked literal IP address.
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
    if let Some(port) = u.port() {
        validate_public_port(port)?;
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

/// Builds a bounded redirect [`Policy`] (`<= 5` hops) enforcing [`validate_public_url`] on every hop.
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

struct InFlightGuard {
    key: String,
    tx: Option<Arc<watch::Sender<Option<DnsOutcome>>>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        dns_in_flight().lock().remove(&self.key);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(Err(DnsResolveError::Unavailable(
                "dns lookup cancelled".to_string(),
            ))));
        }
    }
}

const MAX_DNS_IN_FLIGHT: usize = 128;
const MIN_DNS_LOOKUP_BUDGET: Duration = Duration::from_millis(500);

async fn perform_dns_lookup(
    normalized_host: String,
    tx: &watch::Sender<Option<DnsOutcome>>,
) -> DnsOutcome {
    let deadline = Instant::now() + PUBLIC_DNS_TIMEOUT;
    if tx.receiver_count() == 0 {
        return Err(DnsResolveError::Unavailable(
            "dns lookup cancelled".to_string(),
        ));
    }
    let permit = tokio::time::timeout(
        PUBLIC_DNS_TIMEOUT,
        Arc::clone(public_dns_sem()).acquire_owned(),
    )
    .await
    .map_err(|_| {
        DnsResolveError::Timeout(format!(
            "dns lookup timed out after {}s",
            PUBLIC_DNS_TIMEOUT.as_secs()
        ))
    })?
    .map_err(|e| DnsResolveError::Unavailable(format!("dns semaphore closed: {e}")))?;

    if tx.receiver_count() == 0 {
        return Err(DnsResolveError::Unavailable(
            "dns lookup cancelled".to_string(),
        ));
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining < MIN_DNS_LOOKUP_BUDGET {
        return Err(DnsResolveError::Timeout(format!(
            "dns lookup timed out after {}s",
            PUBLIC_DNS_TIMEOUT.as_secs()
        )));
    }
    let host_lookup = normalized_host.clone();
    let join_res = tokio::time::timeout(
        remaining,
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            (host_lookup.as_str(), 0)
                .to_socket_addrs()
                .map(|it| it.map(|sa| sa.ip()).collect::<Vec<_>>())
        }),
    )
    .await
    .map_err(|_| {
        DnsResolveError::Timeout(format!(
            "dns lookup timed out after {}s",
            PUBLIC_DNS_TIMEOUT.as_secs()
        ))
    })?;

    let ips = join_res
        .map_err(|e| DnsResolveError::Unavailable(format!("dns task failed: {e}")))?
        .map_err(|e| DnsResolveError::Unavailable(format!("dns lookup failed: {e}")))?;

    if ips.is_empty() {
        return Err(DnsResolveError::Unavailable(format!(
            "dns returned no addresses for {normalized_host}"
        )));
    }
    for &ip in &ips {
        if is_blocked_ip(ip) {
            return Err(DnsResolveError::Blocked(format!(
                "ssrf blocked: target ip {ip} is not allowed"
            )));
        }
    }
    let arc_ips: Arc<[IpAddr]> = Arc::from(ips);
    let now = Instant::now();
    {
        let mut cache = dns_cache().lock();
        if cache.len() >= MAX_DNS_CACHE_ENTRIES {
            cache.retain(|_, (_, exp)| *exp > now);
            while cache.len() >= MAX_DNS_CACHE_ENTRIES {
                let oldest = cache
                    .iter()
                    .min_by_key(|(_, (_, exp))| *exp)
                    .map(|(k, _)| k.clone());
                let Some(evict_key) = oldest else {
                    break;
                };
                cache.remove(&evict_key);
            }
        }
        cache.insert(normalized_host, (Arc::clone(&arc_ips), now + DNS_CACHE_TTL));
    }
    Ok(arc_ips)
}

async fn resolve_public_ips(host: &str) -> Result<Arc<[IpAddr]>> {
    let key = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if key.is_empty() {
        return Err(DomainError::bad_input("disallowed empty host"));
    }

    if let Ok(ip) = key.parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            return Err(DomainError::bad_input(format!(
                "ssrf blocked: target ip {ip} is not allowed"
            )));
        }
        return Ok(Arc::from([ip]));
    }

    let now = Instant::now();
    {
        let cache = dns_cache().lock();
        if let Some((ips, exp)) = cache.get(&key)
            && *exp > now
        {
            return Ok(Arc::clone(ips));
        }
    }

    let mut rx = {
        let mut in_flight = dns_in_flight().lock();
        if let Some(existing_tx) = in_flight.get(&key) {
            existing_tx.subscribe()
        } else {
            if in_flight.len() >= MAX_DNS_IN_FLIGHT {
                return Err(DomainError::unavailable("too many concurrent dns lookups"));
            }
            let (raw_tx, rx) = watch::channel(None);
            let tx = Arc::new(raw_tx);
            in_flight.insert(key.clone(), Arc::clone(&tx));
            let task_key = key.clone();
            tokio::spawn(async move {
                let mut guard = InFlightGuard {
                    key: task_key.clone(),
                    tx: Some(tx),
                };
                let outcome = match guard.tx.as_deref() {
                    Some(sender) => perform_dns_lookup(task_key, sender).await,
                    None => Err(DnsResolveError::Unavailable(
                        "dns lookup cancelled".to_string(),
                    )),
                };
                if let Some(sender) = guard.tx.take() {
                    let _ = sender.send(Some(outcome));
                }
            });
            rx
        }
    };

    let outcome = tokio::time::timeout(PUBLIC_DNS_TIMEOUT, async move {
        loop {
            if let Some(res) = rx.borrow_and_update().clone() {
                return Ok::<DnsOutcome, DomainError>(res);
            }
            if rx.changed().await.is_err() {
                return Err(DomainError::unavailable("dns lookup task dropped"));
            }
        }
    })
    .await
    .map_err(|_| {
        DomainError::unavailable(format!(
            "dns lookup timed out after {}s",
            PUBLIC_DNS_TIMEOUT.as_secs()
        ))
    })??;

    outcome.map_err(|e| e.to_domain_error())
}

/// Resolves `(host, port)` with singleflight + short TTL IP caching, rejecting any blocked IPs.
pub async fn resolve_public_socket_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    let ips = resolve_public_ips(host).await?;
    Ok(ips.iter().map(|&ip| SocketAddr::new(ip, port)).collect())
}

struct SliceAddrIter {
    ips: Arc<[IpAddr]>,
    idx: usize,
}

impl Iterator for SliceAddrIter {
    type Item = SocketAddr;

    fn next(&mut self) -> Option<Self::Item> {
        let &ip = self.ips.get(self.idx)?;
        self.idx += 1;
        Some(SocketAddr::new(ip, 0))
    }
}

/// DNS resolver for untrusted public fetches that rejects any hostname resolving to a blocked IP.
#[derive(Debug, Default, Clone, Copy)]
pub struct SafePublicResolver;

impl Resolve for SafePublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let ips = resolve_public_ips(&host)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            Ok(Box::new(SliceAddrIter { ips, idx: 0 }) as Addrs)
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
            "192.88.99.1",
            "198.18.0.1",
            "240.0.0.1",
            "::1",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "64:ff9b::1",
            "64:ff9b:1::1",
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
    fn validate_urls_and_ports() {
        assert!(validate_public_url(&Url::parse("https://example.com/a").unwrap()).is_ok());
        assert!(validate_public_url(&Url::parse("http://example.com:8080/a").unwrap()).is_ok());
        assert!(validate_public_url(&Url::parse("https://example.com:8443/a").unwrap()).is_ok());
        assert!(validate_public_url(&Url::parse("http://example.com:22/").unwrap()).is_err());
        assert!(validate_public_url(&Url::parse("http://example.com:6379/").unwrap()).is_err());
        assert!(validate_public_url(&Url::parse("http://example.com:5432/").unwrap()).is_err());
        assert!(validate_public_url(&Url::parse("http://127.0.0.1/").unwrap()).is_err());
        assert!(
            validate_public_url(&Url::parse("http://[::ffff:169.254.169.254]/").unwrap()).is_err()
        );
        assert!(validate_public_url(&Url::parse("file:///etc/passwd").unwrap()).is_err());
        assert!(
            validate_public_url(&Url::parse("https://user:pass@example.com/").unwrap()).is_err()
        );
    }

    #[test]
    fn watch_sender_singleflight_tracks_receiver_count() {
        let (raw_tx, rx1) = watch::channel::<Option<DnsOutcome>>(None);
        let tx = Arc::new(raw_tx);
        let rx2 = tx.subscribe();
        assert_eq!(tx.receiver_count(), 2);
        drop(rx1);
        assert_eq!(tx.receiver_count(), 1);
        drop(rx2);
        assert_eq!(tx.receiver_count(), 0);
    }
}
