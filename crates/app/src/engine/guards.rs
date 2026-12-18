//! In-memory bounded request guards: O(1) GCRA rate limiter and ABA-safe TTL deduplicator.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

const DEFAULT_MAX_ENTRIES: usize = 1024;
const SHRINK_MIN_CAPACITY: usize = 64;
const DEFAULT_DEDUP_TTL: Duration = Duration::from_secs(600);

fn hash_key(key: &str) -> [u8; 32] {
    let digest = Sha256::digest(key.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

#[derive(Debug)]
struct GcraNode {
    key: [u8; 32],
    tat: Instant,
    prev: Option<usize>,
    next: Option<usize>,
}

#[derive(Debug)]
struct GcraInner {
    interval: Duration,
    delay_variation: Duration,
    max_entries: usize,
    index: HashMap<[u8; 32], usize>,
    nodes: Vec<Option<GcraNode>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
}

impl GcraInner {
    fn new(rate_per_min: u32, max_entries: usize) -> Self {
        let interval = if rate_per_min == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs(60) / rate_per_min
        };
        let burst = (rate_per_min / 4).max(3);
        let delay_variation = interval.saturating_mul(burst.saturating_sub(1));
        Self {
            interval,
            delay_variation,
            max_entries: max_entries.max(1),
            index: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
        }
    }

    fn detach(&mut self, idx: usize) {
        let Some(node) = self.nodes.get(idx).and_then(Option::as_ref) else {
            return;
        };
        let prev = node.prev;
        let next = node.next;

        if let Some(p) = prev {
            if let Some(Some(pn)) = self.nodes.get_mut(p) {
                pn.next = next;
            }
        } else {
            self.head = next;
        }
        if let Some(n) = next {
            if let Some(Some(nn)) = self.nodes.get_mut(n) {
                nn.prev = prev;
            }
        } else {
            self.tail = prev;
        }
        if let Some(Some(cur)) = self.nodes.get_mut(idx) {
            cur.prev = None;
            cur.next = None;
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(Some(cur)) = self.nodes.get_mut(idx) {
            cur.prev = None;
            cur.next = old_head;
        }
        if let Some(h) = old_head
            && let Some(Some(hn)) = self.nodes.get_mut(h)
        {
            hn.prev = Some(idx);
        }
        self.head = Some(idx);
        if self.tail.is_none() {
            self.tail = Some(idx);
        }
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.detach(idx);
        self.push_front(idx);
    }

    fn evict_slot(&mut self, idx: usize) {
        self.detach(idx);
        if let Some(slot) = self.nodes.get_mut(idx)
            && let Some(node) = slot.take()
        {
            self.index.remove(&node.key);
            self.free.push(idx);
        }
    }

    fn allow_at(&mut self, key: &str, now: Instant) -> bool {
        if self.interval.is_zero() {
            return true;
        }
        let norm_key = if key.is_empty() { "_anonymous" } else { key };
        let hashed = hash_key(norm_key);
        if let Some(&idx) = self.index.get(&hashed) {
            self.move_to_front(idx);
            let Some(Some(node)) = self.nodes.get_mut(idx) else {
                return true;
            };
            if now
                .checked_add(self.delay_variation)
                .is_some_and(|limit| node.tat > limit)
            {
                return false;
            }
            node.tat = if node.tat > now {
                node.tat + self.interval
            } else {
                now + self.interval
            };
            return true;
        }

        if self.index.len() >= self.max_entries {
            self.prune(now);
        }
        while self.index.len() >= self.max_entries {
            let Some(tail_idx) = self.tail else {
                break;
            };
            self.evict_slot(tail_idx);
        }

        let node = GcraNode {
            key: hashed,
            tat: now + self.interval,
            prev: None,
            next: None,
        };
        let idx = if let Some(reused) = self.free.pop() {
            self.nodes[reused] = Some(node);
            reused
        } else {
            let next_idx = self.nodes.len();
            self.nodes.push(Some(node));
            next_idx
        };
        self.index.insert(hashed, idx);
        self.push_front(idx);
        true
    }

    fn prune(&mut self, now: Instant) {
        let mut cur = self.tail;
        while let Some(idx) = cur {
            let (prev, expired) = match self.nodes.get(idx).and_then(Option::as_ref) {
                Some(n) => (n.prev, n.tat <= now),
                None => break,
            };
            if expired {
                self.evict_slot(idx);
            }
            cur = prev;
        }
        if self.index.is_empty() {
            self.nodes.clear();
            self.free.clear();
            self.head = None;
            self.tail = None;
            if self.index.capacity() > SHRINK_MIN_CAPACITY {
                self.index.shrink_to(0);
            }
            if self.nodes.capacity() > SHRINK_MIN_CAPACITY {
                self.nodes.shrink_to(0);
            }
            if self.free.capacity() > SHRINK_MIN_CAPACITY {
                self.free.shrink_to(0);
            }
        } else {
            let target = self.index.len().saturating_mul(2).max(SHRINK_MIN_CAPACITY);
            if self.index.capacity() > target.saturating_mul(2) {
                self.index.shrink_to(target);
            }
        }
    }
}

/// Safe, zero-`unsafe`, bounded O(1) GCRA per-sender rate limiter.
#[derive(Debug, Clone)]
pub struct RateLimiter {
    enabled: bool,
    inner: Arc<Mutex<GcraInner>>,
}

impl RateLimiter {
    /// Creates a rate limiter permitting `rate_per_min` sustained requests per key (`0` disables).
    pub fn new(rate_per_min: u32) -> Self {
        Self {
            enabled: rate_per_min > 0,
            inner: Arc::new(Mutex::new(GcraInner::new(
                rate_per_min,
                DEFAULT_MAX_ENTRIES,
            ))),
        }
    }

    /// Reports whether `key` is permitted to issue a request at the current instant.
    pub fn allow(&self, key: &str) -> bool {
        if !self.enabled {
            return true;
        }
        self.inner.lock().allow_at(key, Instant::now())
    }

    /// Prunes idle entries whose theoretical arrival time is already in the past.
    pub fn prune(&self) {
        if !self.enabled {
            return;
        }
        self.inner.lock().prune(Instant::now());
    }
}

#[derive(Debug, Clone, Copy)]
struct DedupSlot {
    expires: Instant,
    generation: u64,
    in_flight: bool,
}

#[derive(Debug)]
struct DedupNode {
    key: [u8; 32],
    expires: Instant,
    generation: u64,
}

#[derive(Debug)]
struct DedupInner {
    ttl: Duration,
    max_entries: usize,
    next_gen: u64,
    entries: HashMap<[u8; 32], DedupSlot>,
    queue: VecDeque<DedupNode>,
}

impl DedupInner {
    fn purge_expired(&mut self, now: Instant) {
        while let Some(front) = self.queue.front() {
            let Some(slot) = self.entries.get(&front.key) else {
                self.queue.pop_front();
                continue;
            };
            if slot.generation != front.generation {
                self.queue.pop_front();
                continue;
            }
            if front.expires > now {
                break;
            }
            if slot.in_flight {
                // Active in-flight leases stay protected past TTL until committed or dropped.
                self.queue.pop_front();
                continue;
            }
            self.entries.remove(&front.key);
            self.queue.pop_front();
        }
        if self.entries.is_empty() && self.queue.is_empty() {
            if self.entries.capacity() > SHRINK_MIN_CAPACITY {
                self.entries.shrink_to(0);
            }
            if self.queue.capacity() > SHRINK_MIN_CAPACITY {
                self.queue.shrink_to(0);
            }
        } else {
            let entry_target = self
                .entries
                .len()
                .saturating_mul(2)
                .max(SHRINK_MIN_CAPACITY);
            if self.entries.capacity() > entry_target.saturating_mul(2) {
                self.entries.shrink_to(entry_target);
            }
            let queue_target = self.queue.len().saturating_mul(2).max(SHRINK_MIN_CAPACITY);
            if self.queue.capacity() > queue_target.saturating_mul(2) {
                self.queue.shrink_to(queue_target);
            }
        }
    }

    fn claim(&mut self, key: &str, now: Instant) -> Option<([u8; 32], u64)> {
        self.purge_expired(now);
        if self.queue.len() > self.max_entries.saturating_mul(2) {
            self.queue.retain(|node| {
                self.entries
                    .get(&node.key)
                    .is_some_and(|s| s.generation == node.generation)
            });
        }
        let hashed = hash_key(key);
        if self
            .entries
            .get(&hashed)
            .is_some_and(|slot| slot.in_flight || slot.expires > now)
        {
            return None;
        }
        let mut skipped_in_flight = 0usize;
        let scan_limit = self.queue.len();
        while self.entries.len() >= self.max_entries && skipped_in_flight < scan_limit {
            let Some(oldest) = self.queue.pop_front() else {
                break;
            };
            if let Some(slot) = self.entries.get(&oldest.key)
                && slot.generation == oldest.generation
            {
                if slot.in_flight {
                    self.queue.push_back(oldest);
                    skipped_in_flight += 1;
                } else {
                    self.entries.remove(&oldest.key);
                }
            }
        }
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        let generation = self.next_gen;
        let expires = now + self.ttl;
        self.entries.insert(
            hashed,
            DedupSlot {
                expires,
                generation,
                in_flight: true,
            },
        );
        self.queue.push_back(DedupNode {
            key: hashed,
            expires,
            generation,
        });
        Some((hashed, generation))
    }

    fn commit(&mut self, key: [u8; 32], generation: u64, now: Instant) {
        if let Some(slot) = self.entries.get_mut(&key)
            && slot.generation == generation
        {
            self.next_gen = self.next_gen.wrapping_add(1).max(1);
            let next_gen = self.next_gen;
            let expires = now + self.ttl;
            slot.in_flight = false;
            slot.expires = expires;
            slot.generation = next_gen;
            self.queue.push_back(DedupNode {
                key,
                expires,
                generation: next_gen,
            });
        }
    }

    fn release(&mut self, key: [u8; 32], generation: u64) {
        if self
            .entries
            .get(&key)
            .is_some_and(|s| s.generation == generation)
        {
            self.entries.remove(&key);
        }
    }
}

/// RAII generational lease returned by [`RequestDedup::claim`].
///
/// Automatically releases on drop unless [`ClaimLease::commit`] is called, preventing
/// ABA races when delayed failures unwind.
#[derive(Debug)]
pub struct ClaimLease {
    inner: Option<Arc<Mutex<DedupInner>>>,
    key: Option<[u8; 32]>,
    generation: u64,
}

impl ClaimLease {
    /// Marks the deduplicated work as completed so the key remains claimed through its TTL.
    pub fn commit(mut self) {
        if let Some(inner) = self.inner.take()
            && let Some(key) = self.key.take()
            && self.generation != 0
        {
            inner.lock().commit(key, self.generation, Instant::now());
        }
    }
}

impl Drop for ClaimLease {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take()
            && let Some(key) = self.key.take()
            && self.generation != 0
        {
            inner.lock().release(key, self.generation);
        }
    }
}

/// Bounded-memory, ABA-safe TTL deduplicator.
#[derive(Debug, Clone)]
pub struct RequestDedup {
    inner: Arc<Mutex<DedupInner>>,
}

impl Default for RequestDedup {
    fn default() -> Self {
        Self::new(DEFAULT_DEDUP_TTL, DEFAULT_MAX_ENTRIES)
    }
}

impl RequestDedup {
    /// Constructs a deduplicator retaining claimed keys for `ttl` up to `max_entries`.
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(DedupInner {
                ttl: if ttl.is_zero() {
                    DEFAULT_DEDUP_TTL
                } else {
                    ttl
                },
                max_entries: max_entries.max(1),
                next_gen: 0,
                entries: HashMap::new(),
                queue: VecDeque::new(),
            })),
        }
    }

    /// Attempts to claim `key`, returning `None` if an active duplicate exists.
    pub fn claim(&self, key: &str) -> Option<ClaimLease> {
        if key.is_empty() {
            return Some(ClaimLease {
                inner: None,
                key: None,
                generation: 0,
            });
        }
        let (hashed, generation) = self.inner.lock().claim(key, Instant::now())?;
        Some(ClaimLease {
            inner: Some(Arc::clone(&self.inner)),
            key: Some(hashed),
            generation,
        })
    }

    /// Purges expired claim entries.
    pub fn prune(&self) {
        self.inner.lock().purge_expired(Instant::now());
    }
}

/// Shared request guard bundle owned by [`crate::engine::Engine`].
#[derive(Debug, Clone)]
pub struct Guards {
    pub limiter: RateLimiter,
    pub dedup: RequestDedup,
}

impl Guards {
    /// Builds guards from the configured per-minute request limit.
    pub fn new(rate_limit_per_min: u32) -> Self {
        Self {
            limiter: RateLimiter::new(rate_limit_per_min),
            dedup: RequestDedup::default(),
        }
    }

    /// Periodically prunes stale rate-limiter and dedup entries.
    pub fn prune(&self) {
        self.limiter.prune();
        self.dedup.prune();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn gcra_limiter_enforces_burst_and_evicts_lru() {
        let mut inner = GcraInner::new(60, 2);
        let t0 = Instant::now();
        // burst = max(15, 3) = 15 -> allows initial calls, caps entries at 2
        assert!(inner.allow_at("u1", t0));
        assert!(inner.allow_at("u2", t0));
        // Touch u1 again so u2 is LRU tail
        assert!(inner.allow_at("u1", t0));
        assert!(inner.allow_at("u3", t0));
        assert_eq!(inner.index.len(), 2);
        assert!(inner.index.contains_key(&hash_key("u1")));
        assert!(!inner.index.contains_key(&hash_key("u2")));
        assert!(inner.index.contains_key(&hash_key("u3")));

        // Burst exhaustion test: 60 req/min => 1s interval, burst=15
        let mut tight = GcraInner::new(12, 16);
        assert!(tight.allow_at("flood", t0));
        assert!(tight.allow_at("flood", t0));
        assert!(tight.allow_at("flood", t0));
        assert!(!tight.allow_at("flood", t0));
    }

    #[test]
    fn gcra_prunes_expired_before_evicting_active_entries() {
        let mut inner = GcraInner::new(60, 2);
        let t0 = Instant::now();
        // Make `active` accumulate a long TAT (t0 + 10s), while `stale` only reaches t0 + 1s.
        for _ in 0..10 {
            assert!(inner.allow_at("active", t0));
        }
        assert!(inner.allow_at("stale", t0));
        // At t0 + 2s, `stale` is expired while `active` is still live. Inserting `fresh`
        // should prune `stale` instead of evicting `active`.
        assert!(inner.allow_at("fresh", t0 + Duration::from_secs(2)));
        assert!(inner.index.contains_key(&hash_key("active")));
        assert!(!inner.index.contains_key(&hash_key("stale")));
        assert!(inner.index.contains_key(&hash_key("fresh")));
    }

    #[test]
    fn dedup_lease_releases_on_drop_and_stays_claimed_on_commit() {
        let dedup = RequestDedup::new(Duration::from_secs(60), 16);
        {
            let _lease = dedup.claim("msg-1").unwrap();
            assert!(dedup.claim("msg-1").is_none());
        }
        // Dropped without commit -> released
        let lease2 = dedup.claim("msg-1").unwrap();
        lease2.commit();
        // Committed -> remains claimed until TTL expires
        assert!(dedup.claim("msg-1").is_none());
    }

    #[test]
    fn dedup_in_flight_survives_ttl_purge_and_expires_after_commit() {
        let mut inner = DedupInner {
            ttl: Duration::from_secs(60),
            max_entries: 16,
            next_gen: 0,
            entries: HashMap::new(),
            queue: VecDeque::new(),
        };
        let t0 = Instant::now();
        let (key, lease_gen) = inner.claim("long-opencode", t0).unwrap();

        // Even well past TTL, an active in-flight lease must NOT be purged or re-claimed.
        let t_past_ttl = t0 + Duration::from_secs(70);
        inner.purge_expired(t_past_ttl);
        assert!(inner.claim("long-opencode", t_past_ttl).is_none());

        // After commit at t_past_ttl, it remains deduped for another full TTL, then expires.
        inner.commit(key, lease_gen, t_past_ttl);
        inner.purge_expired(t_past_ttl + Duration::from_secs(30));
        assert!(
            inner
                .claim("long-opencode", t_past_ttl + Duration::from_secs(30))
                .is_none()
        );
        inner.purge_expired(t_past_ttl + Duration::from_secs(61));
        assert!(
            inner
                .claim("long-opencode", t_past_ttl + Duration::from_secs(61))
                .is_some()
        );
    }

    #[test]
    fn gcra_handles_large_delay_variation_near_now() {
        // rate_per_min = 1 => interval = 60s, burst = 3, delay_variation = 120s.
        let mut inner = GcraInner::new(1, 16);
        let t0 = Instant::now();
        assert!(inner.allow_at("u-slow", t0));
        assert!(inner.allow_at("u-slow", t0));
        assert!(inner.allow_at("u-slow", t0));
        assert!(!inner.allow_at("u-slow", t0));
    }

    #[test]
    fn dedup_compacts_tombstone_queue_on_repeated_claim_drop() {
        let dedup = RequestDedup::new(Duration::from_secs(600), 4);
        let anchor = dedup.claim("anchor").unwrap();
        for _ in 0..50 {
            let lease = dedup.claim("churn").unwrap();
            drop(lease);
        }
        anchor.commit();
        assert!(dedup.inner.lock().queue.len() <= 8);
    }

    #[test]
    fn guards_shrink_capacity_after_burst_expiry() {
        let mut gcra = GcraInner::new(60, 1024);
        let t0 = Instant::now();
        for i in 0..256 {
            let key = format!("user-{i}");
            assert!(gcra.allow_at(&key, t0));
        }
        assert!(gcra.index.capacity() >= 256);
        assert!(gcra.nodes.capacity() >= 256);

        gcra.prune(t0 + Duration::from_secs(120));
        assert!(gcra.index.is_empty());
        assert!(gcra.index.capacity() <= SHRINK_MIN_CAPACITY);
        assert!(gcra.nodes.capacity() <= SHRINK_MIN_CAPACITY);
        assert!(gcra.free.capacity() <= SHRINK_MIN_CAPACITY);

        let mut dedup = DedupInner {
            ttl: Duration::from_secs(60),
            max_entries: 1024,
            next_gen: 0,
            entries: HashMap::new(),
            queue: VecDeque::new(),
        };
        for i in 0..256 {
            let key = format!("msg-{i}");
            assert!(dedup.claim(&key, t0).is_some());
        }
        for i in 0..256 {
            let hashed = hash_key(&format!("msg-{i}"));
            let lease_gen = dedup.entries.get(&hashed).unwrap().generation;
            dedup.commit(hashed, lease_gen, t0);
        }
        assert!(dedup.entries.capacity() >= 256);
        assert!(dedup.queue.capacity() >= 256);

        dedup.purge_expired(t0 + Duration::from_secs(120));
        assert!(dedup.entries.is_empty());
        assert!(dedup.queue.is_empty());
        assert!(dedup.entries.capacity() <= SHRINK_MIN_CAPACITY);
        assert!(dedup.queue.capacity() <= SHRINK_MIN_CAPACITY);
    }

    #[test]
    fn gcra_prune_evicts_expired_nodes_behind_active_tail() {
        let mut gcra = GcraInner::new(60, 16);
        let t0 = Instant::now();
        // Give `heavy` a longer TAT via burst requests so it remains active longer than `light`.
        for _ in 0..10 {
            assert!(gcra.allow_at("heavy", t0));
        }
        assert!(gcra.allow_at("light", t0));
        // Touch `heavy` earlier? Actually after `allow_at("light", t0)`, `heavy` is at tail and
        // `light` is at head (`light.tat = t0 + 1s`, `heavy.tat = t0 + 10s`).
        gcra.prune(t0 + Duration::from_secs(2));
        assert!(gcra.index.contains_key(&hash_key("heavy")));
        assert!(!gcra.index.contains_key(&hash_key("light")));
    }
}
