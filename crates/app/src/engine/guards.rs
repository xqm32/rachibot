//! In-memory bounded request guards: O(1) GCRA rate limiter and ABA-safe TTL deduplicator.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

const DEFAULT_MAX_ENTRIES: usize = 1024;
const SHRINK_MIN_CAPACITY: usize = 64;
const DEFAULT_DEDUP_TTL: Duration = Duration::from_secs(600);

#[derive(Debug)]
struct GcraNode {
    key: Arc<str>,
    tat: Instant,
    prev: Option<usize>,
    next: Option<usize>,
}

#[derive(Debug)]
struct GcraInner {
    interval: Duration,
    delay_variation: Duration,
    max_entries: usize,
    index: HashMap<Arc<str>, usize>,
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
        if let Some(&idx) = self.index.get(norm_key) {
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

        while self.index.len() >= self.max_entries {
            let Some(tail_idx) = self.tail else {
                break;
            };
            self.evict_slot(tail_idx);
        }

        let arc_key: Arc<str> = Arc::from(norm_key);
        let node = GcraNode {
            key: Arc::clone(&arc_key),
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
        self.index.insert(arc_key, idx);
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
}

#[derive(Debug)]
struct DedupNode {
    key: Arc<str>,
    expires: Instant,
    generation: u64,
}

#[derive(Debug)]
struct DedupInner {
    ttl: Duration,
    max_entries: usize,
    next_gen: u64,
    entries: HashMap<Arc<str>, DedupSlot>,
    queue: VecDeque<DedupNode>,
}

impl DedupInner {
    fn purge_expired(&mut self, now: Instant) {
        while let Some(front) = self.queue.front() {
            let live = self
                .entries
                .get(&front.key)
                .is_some_and(|s| s.generation == front.generation);
            if !live {
                self.queue.pop_front();
                continue;
            }
            if front.expires > now {
                break;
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

    fn claim(&mut self, key: &str, now: Instant) -> Option<(Arc<str>, u64)> {
        self.purge_expired(now);
        if self.queue.len() > self.max_entries.saturating_mul(2) {
            self.queue.retain(|node| {
                self.entries
                    .get(&node.key)
                    .is_some_and(|s| s.generation == node.generation)
            });
        }
        if self.entries.get(key).is_some_and(|slot| slot.expires > now) {
            return None;
        }
        while self.entries.len() >= self.max_entries {
            let Some(oldest) = self.queue.pop_front() else {
                break;
            };
            if self
                .entries
                .get(&oldest.key)
                .is_some_and(|s| s.generation == oldest.generation)
            {
                self.entries.remove(&oldest.key);
            }
        }
        self.next_gen = self.next_gen.wrapping_add(1).max(1);
        let generation = self.next_gen;
        let expires = now + self.ttl;
        let arc_key: Arc<str> = Arc::from(key);
        self.entries.insert(
            Arc::clone(&arc_key),
            DedupSlot {
                expires,
                generation,
            },
        );
        self.queue.push_back(DedupNode {
            key: Arc::clone(&arc_key),
            expires,
            generation,
        });
        Some((arc_key, generation))
    }

    fn release(&mut self, key: &str, generation: u64) {
        if self
            .entries
            .get(key)
            .is_some_and(|s| s.generation == generation)
        {
            self.entries.remove(key);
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
    key: Option<Arc<str>>,
    generation: u64,
}

impl ClaimLease {
    /// Marks the deduplicated work as completed so the key remains claimed through its TTL.
    pub fn commit(mut self) {
        self.inner = None;
        self.key = None;
    }
}

impl Drop for ClaimLease {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take()
            && let Some(key) = self.key.take()
            && self.generation != 0
        {
            inner.lock().release(&key, self.generation);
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
        let (arc_key, generation) = self.inner.lock().claim(key, Instant::now())?;
        Some(ClaimLease {
            inner: Some(Arc::clone(&self.inner)),
            key: Some(arc_key),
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
        assert!(inner.index.contains_key("u1"));
        assert!(!inner.index.contains_key("u2"));
        assert!(inner.index.contains_key("u3"));

        // Burst exhaustion test: 60 req/min => 1s interval, burst=15
        let mut tight = GcraInner::new(12, 16);
        assert!(tight.allow_at("flood", t0));
        assert!(tight.allow_at("flood", t0));
        assert!(tight.allow_at("flood", t0));
        assert!(!tight.allow_at("flood", t0));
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
        assert!(gcra.index.contains_key("heavy"));
        assert!(!gcra.index.contains_key("light"));
    }
}
