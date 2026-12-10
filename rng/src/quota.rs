//! The service's DoS bound (#773): token buckets, one overall and one per connection. A request costs its length in bytes;
//! a bucket refills with time up to its capacity. A flood by one connection drains its own bucket first (`EAGAIN` for it
//! alone); many connections together are held by the overall bucket, which also bounds what the generator's reseeding can
//! cost the CPU. The per-connection table is small and evicts the least recently used entry: a connection that comes back
//! after eviction starts full, which the overall bucket makes harmless.

/// Bytes a connection may take at once, and per second.
pub const CLIENT_CAPACITY: u32 = 2_048;
pub const CLIENT_REFILL_PER_S: u32 = 1_024;
/// The same, over all connections.
pub const TOTAL_CAPACITY: u32 = 8_192;
pub const TOTAL_REFILL_PER_S: u32 = 4_096;
/// Connections tracked at once.
pub const CLIENTS: usize = 8;

#[derive(Clone, Copy, Debug)]
struct Bucket {
    tokens: u32,
    at_ms: u64,
}

impl Bucket {
    fn full(cap: u32, now: u64) -> Self {
        Bucket { tokens: cap, at_ms: now }
    }

    fn refill(&mut self, cap: u32, per_s: u32, now: u64) {
        let dt = now.saturating_sub(self.at_ms);
        let add = (dt.saturating_mul(per_s as u64) / 1000).min(cap as u64) as u32;
        if add > 0 {
            self.tokens = self.tokens.saturating_add(add).min(cap);
            // keep the remainder of a millisecond count that bought no whole token
            self.at_ms = now;
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Client {
    badge: u32,
    bucket: Bucket,
    used_at: u64,
}

#[derive(Debug)]
pub struct Quota {
    total: Bucket,
    clients: [Option<Client>; CLIENTS],
}

impl Quota {
    pub const fn new() -> Self {
        Quota { total: Bucket { tokens: TOTAL_CAPACITY, at_ms: 0 }, clients: [None; CLIENTS] }
    }

    /// Take `len` bytes for connection `badge` at `now` (ms): true when both buckets hold them (both are charged), false
    /// when either does not (neither is charged).
    pub fn take(&mut self, badge: u32, len: u32, now: u64) -> bool {
        self.total.refill(TOTAL_CAPACITY, TOTAL_REFILL_PER_S, now);
        let i = self.slot(badge, now);
        let c = self.clients[i].as_mut().expect("slot() fills it");
        c.bucket.refill(CLIENT_CAPACITY, CLIENT_REFILL_PER_S, now);
        c.used_at = now;
        if c.bucket.tokens < len || self.total.tokens < len {
            return false;
        }
        c.bucket.tokens -= len;
        self.total.tokens -= len;
        true
    }

    /// The connection ended: its entry goes.
    pub fn forget(&mut self, badge: u32) {
        for c in self.clients.iter_mut() {
            if c.is_some_and(|c| c.badge == badge) {
                *c = None;
            }
        }
    }

    /// Every connection is gone (the kernel's lost notice).
    pub fn forget_all(&mut self) {
        self.clients = [None; CLIENTS];
    }

    /// The table index of `badge`: its entry, a free one, or the least recently used one made over.
    fn slot(&mut self, badge: u32, now: u64) -> usize {
        if let Some(i) = self.clients.iter().position(|c| c.is_some_and(|c| c.badge == badge)) {
            return i;
        }
        let i = self
            .clients
            .iter()
            .position(Option::is_none)
            .or_else(|| (0..CLIENTS).min_by_key(|&i| self.clients[i].map_or(0, |c| c.used_at)))
            .unwrap_or(0);
        self.clients[i] = Some(Client { badge, bucket: Bucket::full(CLIENT_CAPACITY, now), used_at: now });
        i
    }
}

impl Default for Quota {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_drains_its_own_bucket_then_waits_for_the_refill() {
        let mut q = Quota::new();
        assert!(q.take(1, CLIENT_CAPACITY, 0));
        assert!(!q.take(1, 1, 0), "empty");
        assert!(!q.take(1, 513, 500), "half a second buys 512 bytes");
        assert!(q.take(1, 512, 500));
        assert!(q.take(1, CLIENT_CAPACITY, 60_000), "a long wait refills to the capacity, not beyond");
        assert!(!q.take(1, 1, 60_000));
    }

    #[test]
    fn one_flooding_connection_does_not_starve_another() {
        let mut q = Quota::new();
        while q.take(1, 128, 0) {}
        assert!(q.take(2, 128, 0));
    }

    #[test]
    fn many_connections_together_are_held_by_the_overall_bucket() {
        let mut q = Quota::new();
        let mut got = 0;
        for badge in 0..CLIENTS as u32 {
            while q.take(badge, 128, 0) {
                got += 128;
            }
        }
        assert_eq!(got, TOTAL_CAPACITY);
        assert!(!q.take(99, 1, 0));
        assert!(q.take(99, 1, 1_000), "a second buys back 4096 bytes");
    }

    #[test]
    fn a_refused_request_charges_neither_bucket() {
        let mut q = Quota::new();
        assert!(!q.take(1, CLIENT_CAPACITY + 1, 0));
        assert!(q.take(1, CLIENT_CAPACITY, 0), "the failed ask took nothing");
    }

    #[test]
    fn the_least_recently_used_connection_is_evicted_and_a_closed_one_forgotten() {
        let mut q = Quota::new();
        for b in 0..CLIENTS as u32 {
            assert!(q.take(b, 1, 10 + b as u64));
        }
        let has = |q: &Quota, b: u32| q.clients.iter().flatten().any(|c| c.badge == b);
        // badge 3 asks again: it is now the most recently used, so the oldest (badge 0) is the one a ninth makes over
        assert!(q.take(3, 1, 30));
        assert!(q.take(100, 1, 31));
        assert!(!has(&q, 0) && has(&q, 3) && has(&q, 100) && has(&q, 1));
        q.forget(3);
        assert!(!has(&q, 3));
        q.forget_all();
        assert!(q.clients.iter().all(Option::is_none));
    }

    #[test]
    fn time_going_backwards_or_wrapping_never_panics_or_overfills() {
        let mut q = Quota::new();
        assert!(q.take(1, 10, 1_000));
        assert!(q.take(1, 10, 5));
        assert!(q.take(1, 10, u64::MAX));
        assert!(q.take(1, 10, 0));
    }
}
