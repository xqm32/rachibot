//! In-memory bounded request guards: O(1) GCRA rate limiter and ABA-safe TTL deduplicator.

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

const DEFAULT_MAX_ENTRIES: usize = 1024;
const SHRINK_MIN_CAPACITY: usize = 64;
const DEFAULT_DEDUP_TTL: Duration = Duration::from_secs(600);

fn hash_parts(state: &RandomState, domain: &str, id: &str) -> u64 {
    let mut h = state.build_hasher();
    h.write(domain.as_bytes());
    h.write_u8(0);
    h.write(id.as_bytes());
    h.finish()
}

fn shrink_if_oversized(len: usize, cap: usize, shrink: impl FnOnce(usize)) {
    if len == 0 {
        if cap > SHRINK_MIN_CAPACITY {
            shrink(0);
        }
        return;
    }
    let target = len.saturating_mul(2).max(SHRINK_MIN_CAPACITY);
    if cap > target.saturating_mul(2) {
        shrink(target);
    }
}

#[derive(Debug)]
struct GcraNode {
    key: u64,
    tat: Instant,
    prev: Option<usize>,
    next: Option<usize>,
}

#[derive(Debug)]
struct GcraInner {
    interval: Duration,
    delay_variation: Duration,
    max_entries: usize,
    hash_state: RandomState,
    index: HashMap<u64, usize>,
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
        Self {
            interval,
            delay_variation: interval.saturating_mul(burst.saturating_sub(1)),
            max_entries: max_entries.max(1),
            hash_state: RandomState::new(),
            index: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
        }
    }

    fn key_hash(&self, key: &str) -> u64 {
        self.hash_state
            .hash_one(if key.is_empty() { "_anonymous" } else { key })
    }

    fn detach(&mut self, idx: usize) {
        let Some(node) = self.nodes.get(idx).and_then(Option::as_ref) else {
            return;
        };
        let (prev, next) = (node.prev, node.next);
        match prev.and_then(|p| self.nodes.get_mut(p)?.as_mut()) {
            Some(pn) => pn.next = next,
            None => self.head = next,
        }
        match next.and_then(|n| self.nodes.get_mut(n)?.as_mut()) {
            Some(nn) => nn.prev = prev,
            None => self.tail = prev,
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
        if let Some(Some(hn)) = old_head.and_then(|h| self.nodes.get_mut(h)) {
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
        if let Some(node) = self.nodes.get_mut(idx).and_then(Option::take) {
            self.index.remove(&node.key);
            self.free.push(idx);
        }
    }

    fn would_allow_at(&self, key: &str, now: Instant) -> bool {
        if self.interval.is_zero() {
            return true;
        }
        let hashed = self.key_hash(key);
        let Some(&idx) = self.index.get(&hashed) else {
            return true;
        };
        let Some(Some(node)) = self.nodes.get(idx) else {
            return true;
        };
        now.checked_add(self.delay_variation)
            .is_none_or(|limit| node.tat <= limit)
    }

    fn allow_at(&mut self, key: &str, now: Instant) -> bool {
        if self.interval.is_zero() {
            return true;
        }
        let hashed = self.key_hash(key);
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
            node.tat = node.tat.max(now) + self.interval;
            return true;
        }

        if self.index.len() >= self.max_entries {
            self.prune(now);
        }
        while self.index.len() >= self.max_entries {
            let Some(tail_idx) = self.tail else { break };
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
            self.nodes.push(Some(node));
            self.nodes.len() - 1
        };
        self.index.insert(hashed, idx);
        self.push_front(idx);
        true
    }

    fn prune(&mut self, now: Instant) {
        let mut cur = self.tail;
        while let Some(idx) = cur {
            let Some(node) = self.nodes.get(idx).and_then(Option::as_ref) else {
                break;
            };
            let (prev, expired) = (node.prev, node.tat <= now);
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
            shrink_if_oversized(0, self.nodes.capacity(), |n| self.nodes.shrink_to(n));
            shrink_if_oversized(0, self.free.capacity(), |n| self.free.shrink_to(n));
        }
        let len = self.index.len();
        shrink_if_oversized(len, self.index.capacity(), |n| self.index.shrink_to(n));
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

    /// Reports whether `key` would pass the rate limit without consuming quota.
    pub fn would_allow(&self, key: &str) -> bool {
        !self.enabled || self.inner.lock().would_allow_at(key, Instant::now())
    }

    /// Reports whether `key` is permitted to issue a request at the current instant.
    pub fn allow(&self, key: &str) -> bool {
        !self.enabled || self.inner.lock().allow_at(key, Instant::now())
    }

    /// Prunes idle entries whose theoretical arrival time is already in the past.
    pub fn prune(&self) {
        if self.enabled {
            self.inner.lock().prune(Instant::now());
        }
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
    key: u64,
    expires: Instant,
    generation: u64,
}

#[derive(Debug)]
struct DedupInner {
    ttl: Duration,
    max_entries: usize,
    next_gen: u64,
    hash_state: RandomState,
    entries: HashMap<u64, DedupSlot>,
    queue: VecDeque<DedupNode>,
}

impl DedupInner {
    fn new(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl: if ttl.is_zero() {
                DEFAULT_DEDUP_TTL
            } else {
                ttl
            },
            max_entries: max_entries.max(1),
            next_gen: 0,
            hash_state: RandomState::new(),
            entries: HashMap::new(),
            queue: VecDeque::new(),
        }
    }

    fn bump_gen(&mut self) -> u64 {
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        self.next_gen
    }

    fn purge_expired(&mut self, now: Instant) {
        while let Some(front) = self.queue.front() {
            match self.entries.get(&front.key) {
                Some(slot) if slot.generation == front.generation && front.expires > now => break,
                Some(slot) if slot.generation == front.generation && !slot.in_flight => {
                    self.entries.remove(&front.key);
                }
                _ => {} // Stale generation or active in-flight lease protected past TTL.
            }
            self.queue.pop_front();
        }
        let (elen, ecap) = (self.entries.len(), self.entries.capacity());
        shrink_if_oversized(elen, ecap, |n| self.entries.shrink_to(n));
        let (qlen, qcap) = (self.queue.len(), self.queue.capacity());
        shrink_if_oversized(qlen, qcap, |n| self.queue.shrink_to(n));
    }

    fn claim_hash(&mut self, hashed: u64, now: Instant) -> Option<(u64, u64)> {
        self.purge_expired(now);
        if self.queue.len() > self.max_entries.saturating_mul(2) {
            self.queue.retain(|node| {
                self.entries
                    .get(&node.key)
                    .is_some_and(|s| s.generation == node.generation)
            });
        }
        if self
            .entries
            .get(&hashed)
            .is_some_and(|slot| slot.in_flight || slot.expires > now)
        {
            return None;
        }
        let mut skipped = 0usize;
        let scan_limit = self.queue.len();
        while self.entries.len() >= self.max_entries && skipped < scan_limit {
            let Some(oldest) = self.queue.pop_front() else {
                break;
            };
            if let Some(slot) = self.entries.get(&oldest.key)
                && slot.generation == oldest.generation
            {
                if slot.in_flight {
                    self.queue.push_back(oldest);
                    skipped += 1;
                } else {
                    self.entries.remove(&oldest.key);
                }
            }
        }
        let generation = self.bump_gen();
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

    fn commit(&mut self, key: u64, generation: u64, now: Instant) {
        if let Some(slot) = self.entries.get(&key)
            && slot.generation == generation
        {
            let next_gen = self.bump_gen();
            let expires = now + self.ttl;
            if let Some(slot) = self.entries.get_mut(&key) {
                slot.in_flight = false;
                slot.expires = expires;
                slot.generation = next_gen;
            }
            self.queue.push_back(DedupNode {
                key,
                expires,
                generation: next_gen,
            });
        }
    }

    fn release(&mut self, key: u64, generation: u64) {
        if self
            .entries
            .get(&key)
            .is_some_and(|s| s.generation == generation)
        {
            self.entries.remove(&key);
        }
    }
}

/// RAII generational lease returned by [`RequestDedup::claim`] and [`RequestDedup::claim_parts`].
///
/// Automatically releases on drop unless [`ClaimLease::commit`] is called, preventing ABA races.
#[derive(Debug)]
pub struct ClaimLease {
    inner: Option<Arc<Mutex<DedupInner>>>,
    key: u64,
    generation: u64,
}

impl ClaimLease {
    /// Marks the deduplicated work as completed so the key remains claimed through its TTL.
    pub fn commit(mut self) {
        if let Some(inner) = self.inner.take()
            && self.generation != 0
        {
            inner
                .lock()
                .commit(self.key, self.generation, Instant::now());
        }
    }
}

impl Drop for ClaimLease {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take()
            && self.generation != 0
        {
            inner.lock().release(self.key, self.generation);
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
            inner: Arc::new(Mutex::new(DedupInner::new(ttl, max_entries))),
        }
    }

    /// Attempts to claim `key`, returning `None` if an active duplicate exists.
    pub fn claim(&self, key: &str) -> Option<ClaimLease> {
        if key.is_empty() {
            return Some(ClaimLease {
                inner: None,
                key: 0,
                generation: 0,
            });
        }
        let mut inner = self.inner.lock();
        let h = inner.hash_state.hash_one(key);
        let (key, generation) = inner.claim_hash(h, Instant::now())?;
        Some(ClaimLease {
            inner: Some(Arc::clone(&self.inner)),
            key,
            generation,
        })
    }

    /// Allocation-free claim hashing `domain`, `\0`, and `id` directly under the startup seed.
    pub fn claim_parts(&self, domain: &str, id: &str) -> Option<ClaimLease> {
        if id.is_empty() {
            return Some(ClaimLease {
                inner: None,
                key: 0,
                generation: 0,
            });
        }
        let mut inner = self.inner.lock();
        let h = hash_parts(&inner.hash_state, domain, id);
        let (key, generation) = inner.claim_hash(h, Instant::now())?;
        Some(ClaimLease {
            inner: Some(Arc::clone(&self.inner)),
            key,
            generation,
        })
    }

    /// Purges expired claim entries.
    pub fn prune(&self) {
        self.inner.lock().purge_expired(Instant::now());
    }
}

/// Shared request guard bundle owned by [`crate::Engine`].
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
    fn gcra_limiter_burst_lru_and_expiry_priority() {
        let mut inner = GcraInner::new(60, 2);
        let t0 = Instant::now();
        assert!(inner.allow_at("u1", t0));
        assert!(inner.allow_at("u2", t0));
        assert!(inner.allow_at("u1", t0));
        assert!(inner.allow_at("u3", t0));
        assert_eq!(inner.index.len(), 2);
        assert!(inner.index.contains_key(&inner.key_hash("u1")));
        assert!(!inner.index.contains_key(&inner.key_hash("u2")));
        assert!(inner.index.contains_key(&inner.key_hash("u3")));

        let mut tight = GcraInner::new(12, 16);
        assert!(tight.would_allow_at("flood", t0));
        assert!(tight.would_allow_at("flood", t0));
        for _ in 0..3 {
            assert!(tight.would_allow_at("flood", t0));
            assert!(tight.allow_at("flood", t0));
        }
        assert!(!tight.would_allow_at("flood", t0));
        assert!(!tight.allow_at("flood", t0));

        // Rate=1/min => interval=60s, burst=3, delay_variation=120s.
        let mut slow = GcraInner::new(1, 16);
        for _ in 0..3 {
            assert!(slow.allow_at("u-slow", t0));
        }
        assert!(!slow.allow_at("u-slow", t0));

        // Prunes expired nodes before evicting active ones (including behind an active tail).
        let mut exp = GcraInner::new(60, 2);
        for _ in 0..10 {
            assert!(exp.allow_at("active", t0));
        }
        assert!(exp.allow_at("stale", t0));
        assert!(exp.allow_at("fresh", t0 + Duration::from_secs(2)));
        assert!(exp.index.contains_key(&exp.key_hash("active")));
        assert!(!exp.index.contains_key(&exp.key_hash("stale")));
        assert!(exp.index.contains_key(&exp.key_hash("fresh")));
    }

    #[test]
    fn dedup_lease_in_flight_compaction_and_parts() {
        let dedup = RequestDedup::new(Duration::from_secs(60), 16);
        {
            let _lease = dedup.claim("msg-1").unwrap();
            assert!(dedup.claim("msg-1").is_none());
        }
        dedup.claim("msg-1").unwrap().commit();
        assert!(dedup.claim("msg-1").is_none());

        // Distinct domains with same id do not collide; same domain+id does.
        let l1 = dedup.claim_parts("tg", "42").unwrap();
        let l2 = dedup.claim_parts("dc", "42").unwrap();
        assert!(dedup.claim_parts("tg", "42").is_none());
        l1.commit();
        drop(l2);
        assert!(dedup.claim_parts("dc", "42").is_some());

        // Active in-flight lease survives TTL purge and expires only after commit + TTL.
        let mut inner = DedupInner::new(Duration::from_secs(60), 16);
        let t0 = Instant::now();
        let h = inner.hash_state.hash_one("long-opencode");
        let (key, lease_gen) = inner.claim_hash(h, t0).unwrap();
        let t_past_ttl = t0 + Duration::from_secs(70);
        inner.purge_expired(t_past_ttl);
        assert!(inner.claim_hash(h, t_past_ttl).is_none());
        inner.commit(key, lease_gen, t_past_ttl);
        assert!(
            inner
                .claim_hash(h, t_past_ttl + Duration::from_secs(30))
                .is_none()
        );
        assert!(
            inner
                .claim_hash(h, t_past_ttl + Duration::from_secs(61))
                .is_some()
        );

        // Compacts tombstone queue on repeated claim/drop.
        let compact = RequestDedup::new(Duration::from_secs(600), 4);
        let anchor = compact.claim("anchor").unwrap();
        for _ in 0..50 {
            drop(compact.claim("churn").unwrap());
        }
        anchor.commit();
        assert!(compact.inner.lock().queue.len() <= 8);
    }

    #[test]
    fn guards_shrink_capacity_after_burst_expiry() {
        let mut gcra = GcraInner::new(60, 1024);
        let t0 = Instant::now();
        for i in 0..256 {
            assert!(gcra.allow_at(&format!("user-{i}"), t0));
        }
        gcra.prune(t0 + Duration::from_secs(120));
        assert!(gcra.index.is_empty());
        assert!(gcra.index.capacity() <= SHRINK_MIN_CAPACITY);
        assert!(gcra.nodes.capacity() <= SHRINK_MIN_CAPACITY);
        assert!(gcra.free.capacity() <= SHRINK_MIN_CAPACITY);

        let mut dedup = DedupInner::new(Duration::from_secs(60), 1024);
        let mut claimed = Vec::with_capacity(256);
        for i in 0..256 {
            let h = dedup.hash_state.hash_one(format!("msg-{i}"));
            claimed.push(dedup.claim_hash(h, t0).unwrap());
        }
        for (k, g) in claimed {
            dedup.commit(k, g, t0);
        }
        dedup.purge_expired(t0 + Duration::from_secs(120));
        assert!(dedup.entries.is_empty());
        assert!(dedup.queue.is_empty());
        assert!(dedup.entries.capacity() <= SHRINK_MIN_CAPACITY);
        assert!(dedup.queue.capacity() <= SHRINK_MIN_CAPACITY);
    }
}
