//! Path MTU (RFC 8201 for IPv6, RFC 1191 for IPv4): a small per-destination cache of what routers said with
//! Packet Too Big and "fragmentation needed". smoltcp keeps one interface-wide MTU and no per-connection limit, so the
//! cache acts at two points: the MSS the peer announces in a SYN or SYN-ACK is clamped before smoltcp reads it
//! ([`crate::mss`]), which bounds every later connection to that destination, and a UDP datagram that would not fit is
//! refused. A TCP connection that is already running keeps sending full-size segments: smoltcp cannot lower its
//! segment size, so a path that shrinks under a live connection stalls it until the retry timeout and the app
//! reconnects (the new connection starts clamped).
//!
//! Bounded: [`SLOTS`] destinations, a floor per family, entries expire after [`LIFETIME_MS`], and the cache only ever
//! lowers an entry (an increase is probed by letting the entry expire, as RFC 8201 section 5.4 does).

use core::net::IpAddr;

/// Destinations remembered at once; when full the entry closest to expiry is replaced.
pub const SLOTS: usize = 8;
/// How long a learned value is used (RFC 8201: 10 minutes).
pub const LIFETIME_MS: u64 = 10 * 60 * 1000;
/// IPv6 never goes below its minimum link MTU (RFC 8200).
pub const MIN_V6: u16 = 1280;
/// IPv4: the 576 bytes every host must accept (RFC 791); a smaller claim is not believed.
pub const MIN_V4: u16 = 576;

#[derive(Clone, Copy)]
struct Entry {
    dst: IpAddr,
    mtu: u16,
    expires_ms: u64,
}

#[derive(Clone, Copy, Default)]
pub struct Pmtu {
    e: [Option<Entry>; SLOTS],
}

const fn floor(a: &IpAddr) -> u16 {
    match a {
        IpAddr::V4(_) => MIN_V4,
        IpAddr::V6(_) => MIN_V6,
    }
}

/// Bytes of IP header per family (no extension headers, no options).
pub const fn ip_header(a: &IpAddr) -> u16 {
    match a {
        IpAddr::V4(_) => 20,
        IpAddr::V6(_) => 40,
    }
}

impl Pmtu {
    pub const fn new() -> Pmtu {
        Pmtu { e: [None; SLOTS] }
    }

    /// A router said packets to `dst` must be at most `mtu` bytes (IP header included). `link_mtu` is our own limit:
    /// a value at or above it says nothing new. The value is raised to the family's floor.
    pub fn learn(&mut self, dst: IpAddr, mtu: u16, link_mtu: u16, now_ms: u64) {
        let mtu = mtu.max(floor(&dst));
        if mtu >= link_mtu {
            return;
        }
        let expires_ms = now_ms.saturating_add(LIFETIME_MS);
        if let Some(e) = self.e.iter_mut().flatten().find(|e| e.dst == dst && e.expires_ms > now_ms) {
            if mtu < e.mtu {
                e.mtu = mtu;
                e.expires_ms = expires_ms;
            }
            return;
        }
        let slot =
            self.e.iter().position(|e| e.is_none_or(|e| e.expires_ms <= now_ms)).or_else(|| {
                (0..SLOTS).min_by_key(|&i| self.e.get(i).and_then(|e| e.map(|e| e.expires_ms)).unwrap_or(0))
            });
        if let Some(s) = slot.and_then(|i| self.e.get_mut(i)) {
            *s = Some(Entry { dst, mtu, expires_ms });
        }
    }

    /// The path MTU learned for `dst`, if one is current.
    pub fn get(&self, dst: &IpAddr, now_ms: u64) -> Option<u16> {
        self.e.iter().flatten().find(|e| e.dst == *dst && e.expires_ms > now_ms).map(|e| e.mtu)
    }

    pub fn clear(&mut self) {
        self.e = [None; SLOTS];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::net::{Ipv4Addr, Ipv6Addr};

    const A6: IpAddr = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 9));
    const A4: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 9, 0, 9));

    #[test]
    fn a_value_is_kept_lowered_floored_and_expires() {
        let mut p = Pmtu::new();
        assert_eq!(p.get(&A6, 0), None);
        p.learn(A6, 1400, 1500, 0);
        assert_eq!(p.get(&A6, 1), Some(1400));
        p.learn(A6, 1450, 1500, 5);
        assert_eq!(p.get(&A6, 6), Some(1400), "a router cannot raise it");
        p.learn(A6, 1000, 1500, 7);
        assert_eq!(p.get(&A6, 8), Some(1280), "v6 floor");
        p.learn(A4, 100, 1500, 9);
        assert_eq!(p.get(&A4, 10), Some(576), "v4 floor");
        assert_eq!(p.get(&A6, LIFETIME_MS + 7), None, "expired");
        let mut q = Pmtu::new();
        q.learn(A6, 1500, 1500, 0);
        assert_eq!(q.get(&A6, 1), None, "the link's own MTU says nothing");
    }

    #[test]
    fn the_cache_is_bounded_and_replaces_the_oldest() {
        let mut p = Pmtu::new();
        for i in 0..SLOTS as u16 + 3 {
            p.learn(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, i + 1)), 1300, 1500, u64::from(i));
        }
        let live = (0..SLOTS as u16 + 3)
            .filter(|i| p.get(&IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, i + 1)), 20).is_some())
            .count();
        assert_eq!(live, SLOTS);
        assert!(p.get(&IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, SLOTS as u16 + 3)), 20).is_some());
    }
}
