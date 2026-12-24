//! The [`Link`] a transport implements and the adapter that presents it to smoltcp as a `Device`.
//! The adapter also sniffs received frames for RDNSS and DAD conflicts (smoltcp has neither).

use core::net::{IpAddr, Ipv6Addr};

use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;

use crate::icmperr::{self, Msg};
use crate::pmtu::Pmtu;
use crate::ra;

/// Largest Ethernet frame (no FCS) the adapter handles; the link's `mtu` must not exceed it.
pub const FRAME_MAX: usize = 1536;
/// IPv6 RDNSS servers kept at once.
pub const RDNSS_MAX: usize = 2;
/// Unreachable messages remembered between two polls (a flood drops the rest).
pub const UNREACH_MAX: usize = 4;
/// Connection attempts whose SYN sequence number is remembered, and source addresses the egress refuses.
const SYNS_MAX: usize = 8;
const DENY_MAX: usize = 4;

/// An Ethernet-frame transport: the P4 side of the P4 <-> C6 link carries these as the Ethernet channel.
pub trait Link {
    /// Whether the radio is associated and frames flow. A drop is a link loss: the stack tears down and restarts.
    fn up(&self) -> bool;
    /// Largest frame `send` accepts, at most [`FRAME_MAX`].
    fn mtu(&self) -> usize;
    /// Copies the next received frame into `buf` and returns its length, `None` when none is queued.
    fn recv(&mut self, buf: &mut [u8]) -> Option<usize>;
    /// Queues one frame; false when the link is full or down (the frame is dropped, IP retransmits).
    fn send(&mut self, frame: &[u8]) -> bool;
    /// Whether `send` takes a frame now; asked when there is one. While it does not, the stack keeps what it has to send.
    fn ready(&mut self) -> bool {
        true
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Rdnss {
    pub addr: Ipv6Addr,
    pub expires_ms: u64,
}

pub(crate) struct Dev<L> {
    pub link: L,
    mac: [u8; 6],
    rx: [u8; FRAME_MAX],
    rx_len: usize,
    /// When the last frame came in.
    pub last_rx_ms: Option<u64>,
    pub rdnss: [Option<Rdnss>; RDNSS_MAX],
    pub rdnss_changed: bool,
    /// The address under DAD, while one is.
    pub dad_target: Option<Ipv6Addr>,
    pub dad_conflict: bool,
    pub tx_dropped: u32,
    /// ICMP errors received (unreachable, too big), until the stack has matched them against its sockets.
    pub icmp: [Option<Msg>; UNREACH_MAX],
    /// What the egress remembers and refuses.
    pub egress: Egress,
    /// What routers said about path MTUs (`pmtu`).
    pub pmtu: Pmtu,
}

impl<L: Link> Dev<L> {
    pub fn new(link: L, mac: [u8; 6]) -> Self {
        Dev {
            link,
            mac,
            rx: [0; FRAME_MAX],
            rx_len: 0,
            last_rx_ms: None,
            rdnss: [None; RDNSS_MAX],
            rdnss_changed: false,
            dad_target: None,
            dad_conflict: false,
            tx_dropped: 0,
            icmp: [None; UNREACH_MAX],
            egress: Egress::new(),
            pmtu: Pmtu::new(),
        }
    }

    /// Reads one frame and sniffs it; the frame stays in `rx` for the caller.
    fn fetch(&mut self, now_ms: u64) -> bool {
        let Some(n) = self.link.recv(&mut self.rx) else { return false };
        self.rx_len = n.min(FRAME_MAX);
        self.last_rx_ms = Some(now_ms);
        let frame = self.rx.get(..self.rx_len).unwrap_or(&[]);
        if ra::refused(frame) || from_nobody(frame) {
            // an empty frame: smoltcp drops it and goes on with the next one, where "no frame" would end its round
            self.rx_len = 0;
            return true;
        }
        if let Some(t) = self.dad_target
            && ra::dad_conflict(frame, &t, self.mac)
        {
            self.dad_conflict = true;
        }
        if let Some(m) = icmperr::classify(frame)
            && let Some(slot) = self.icmp.iter_mut().find(|s| s.is_none())
        {
            *slot = Some(m);
        }
        let mut seen: [Option<(Ipv6Addr, u32)>; 4] = [None; 4];
        let mut k = 0;
        ra::rdnss(frame, |a, life| {
            if let Some(s) = seen.get_mut(k) {
                *s = Some((a, life));
                k += 1;
            }
        });
        for (addr, life) in seen.into_iter().flatten() {
            self.learn_rdnss(addr, life, now_ms);
        }
        // a peer behind a smaller path announces an MSS that path cannot carry: lower it before smoltcp reads it
        let pmtu = &self.pmtu;
        if let Some(f) = self.rx.get_mut(..self.rx_len) {
            crate::mss::clamp_syn(f, |a| pmtu.get(a, now_ms));
        }
        true
    }

    fn learn_rdnss(&mut self, addr: Ipv6Addr, life_s: u32, now_ms: u64) {
        let exp = now_ms.saturating_add(u64::from(life_s).saturating_mul(1000));
        let slot = self
            .rdnss
            .iter()
            .position(|r| r.is_some_and(|r| r.addr == addr))
            .or_else(|| self.rdnss.iter().position(Option::is_none));
        let Some(slot) = slot.and_then(|i| self.rdnss.get_mut(i)) else { return };
        let new = (life_s > 0).then_some(Rdnss { addr, expires_ms: exp });
        if slot.map(|r| r.addr) != new.map(|r| r.addr) {
            self.rdnss_changed = true;
        }
        *slot = new;
    }

    pub fn expire_rdnss(&mut self, now_ms: u64) {
        for r in self.rdnss.iter_mut() {
            if r.is_some_and(|r| r.expires_ms <= now_ms) {
                *r = None;
                self.rdnss_changed = true;
            }
        }
    }

    /// While no interface exists (DAD): read and sniff, discard.
    pub fn drain(&mut self, now_ms: u64) {
        while self.fetch(now_ms) {}
    }

    pub fn send_raw(&mut self, frame: &[u8]) {
        if !self.link.send(frame) {
            self.tx_dropped = self.tx_dropped.wrapping_add(1);
        }
    }
}

/// The egress's memory: the sequence numbers of the SYNs we sent (an ICMP error about a connect must quote one) and the
/// source addresses we no longer hold, from which nothing goes out (a socket aborted after its address went away would
/// send its RST from it).
#[derive(Clone, Copy)]
pub(crate) struct Egress {
    syns: [Option<(IpAddr, u16, u16, u32)>; SYNS_MAX],
    next: usize,
    deny: [Option<IpAddr>; DENY_MAX],
    /// More addresses were denied than there are slots: nothing leaves until `allow_all` (fail closed).
    deny_overflow: bool,
}

impl Egress {
    pub const fn new() -> Egress {
        Egress { syns: [None; SYNS_MAX], next: 0, deny: [None; DENY_MAX], deny_overflow: false }
    }

    fn note(&mut self, frame: &[u8]) {
        if let Some(syn) = crate::mss::syn_of(frame) {
            let same = self.syns.iter().position(|s| s.is_some_and(|s| (s.0, s.1, s.2) == (syn.0, syn.1, syn.2)));
            let at = same.unwrap_or_else(|| {
                let at = self.next % SYNS_MAX;
                self.next = self.next.wrapping_add(1);
                at
            });
            if let Some(s) = self.syns.get_mut(at) {
                *s = Some(syn);
            }
        }
    }

    /// The initial sequence number of our SYN to `dst` from `sport` to `dport`.
    pub fn syn_seq(&self, dst: IpAddr, sport: u16, dport: u16) -> Option<u32> {
        self.syns.iter().flatten().find(|s| (s.0, s.1, s.2) == (dst, sport, dport)).map(|s| s.3)
    }

    /// From now on no frame leaves with this source address (until [`Egress::allow`]).
    pub fn deny(&mut self, a: IpAddr) {
        if !self.deny.contains(&Some(a)) {
            if let Some(s) = self.deny.iter_mut().find(|s| s.is_none()) {
                *s = Some(a);
            } else {
                // forgetting the address would let it be used again: block every source instead
                self.deny_overflow = true;
            }
        }
    }

    /// A newly configured address: the forgotten ones of an overflow were the old network's, so the block ends with it.
    pub fn allow(&mut self, a: IpAddr) {
        self.deny_overflow = false;
        for s in self.deny.iter_mut().filter(|s| **s == Some(a)) {
            *s = None;
        }
    }

    pub fn allow_all(&mut self) {
        self.deny = [None; DENY_MAX];
        self.deny_overflow = false;
    }

    fn denied(&self, frame: &[u8]) -> bool {
        let Some(src) = crate::mss::source_of(frame) else { return false }; // ARP and the like carry no IP source
        let setup = match src {
            // DHCP and DAD speak from the unspecified address, neighbour and router discovery from a link-local one
            IpAddr::V4(a) => a.is_unspecified(),
            IpAddr::V6(a) => a.is_unspecified() || a.segments().first().is_some_and(|s| s & 0xffc0 == 0xfe80),
        };
        (self.deny_overflow && !setup) || self.deny.contains(&Some(src))
    }
}

/// An IPv4 packet from 0.0.0.0. Only a host still asking for an address sends one, and nothing here answers those; but
/// smoltcp takes a DHCP offer from there, sends the renewal back to it and panics on that destination.
fn from_nobody(frame: &[u8]) -> bool {
    crate::mss::source_of(frame).is_some_and(|a| a.is_ipv4() && a.is_unspecified())
}

pub(crate) struct Rx<'a>(&'a [u8]);
pub(crate) struct Tx<'a, L>(&'a mut L, &'a mut u32, &'a mut Egress);

impl RxToken for Rx<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(self.0)
    }
}

impl<L: Link> TxToken for Tx<'_, L> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = [0u8; FRAME_MAX];
        // smoltcp never asks for more than the MTU we advertised (<= FRAME_MAX).
        let slot = buf.get_mut(..len).map_or(&mut [][..], |s| s);
        let r = f(slot);
        self.2.note(slot);
        if self.2.denied(slot) {
            return r;
        }
        if !self.0.send(slot) {
            *self.1 = self.1.wrapping_add(1);
        }
        r
    }
}

impl<L: Link> Device for Dev<L> {
    type RxToken<'a>
        = Rx<'a>
    where
        Self: 'a;
    type TxToken<'a>
        = Tx<'a, L>
    where
        Self: 'a;

    fn receive(&mut self, ts: Instant) -> Option<(Rx<'_>, Tx<'_, L>)> {
        let now = u64::try_from(ts.total_millis()).unwrap_or(0);
        if !self.fetch(now) {
            return None;
        }
        let frame = self.rx.get(..self.rx_len)?;
        Some((Rx(frame), Tx(&mut self.link, &mut self.tx_dropped, &mut self.egress)))
    }

    fn transmit(&mut self, _ts: Instant) -> Option<Tx<'_, L>> {
        self.link.ready().then_some(Tx(&mut self.link, &mut self.tx_dropped, &mut self.egress))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = self.link.mtu().min(FRAME_MAX);
        c
    }
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]
mod egress_tests {
    use super::*;
    use core::net::Ipv4Addr;

    fn frame_from(a: [u8; 4]) -> std::vec::Vec<u8> {
        let mut f = std::vec![0u8; 34];
        f[12] = 0x08;
        f[14] = 0x45;
        f[26..30].copy_from_slice(&a);
        f
    }

    #[test]
    fn a_full_deny_list_blocks_everything_instead_of_forgetting_an_address() {
        let mut e = Egress::new();
        for i in 0..DENY_MAX as u8 {
            e.deny(IpAddr::V4(Ipv4Addr::new(10, 0, 0, i)));
        }
        assert!(!e.denied(&frame_from([10, 0, 1, 1])));
        e.deny(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 99)));
        assert!(e.denied(&frame_from([10, 0, 0, 99])), "the fifth address is not let out");
        assert!(e.denied(&frame_from([10, 0, 1, 1])), "fail closed until the list is cleared");
        e.allow_all();
        assert!(!e.denied(&frame_from([10, 0, 0, 99])));
    }

    #[test]
    fn the_overflow_block_lets_setup_traffic_out_and_ends_with_a_new_address() {
        let mut e = Egress::new();
        for i in 0..=DENY_MAX as u8 {
            e.deny(IpAddr::V4(Ipv4Addr::new(10, 0, 0, i)));
        }
        assert!(!e.denied(&frame_from([0, 0, 0, 0])), "DHCP discover goes out");
        assert!(!e.denied(&[0u8; 14]), "a frame with no IP source (ARP) goes out");
        assert!(e.denied(&frame_from([10, 0, 1, 1])));
        e.allow(IpAddr::V4(Ipv4Addr::new(10, 0, 2, 2)));
        assert!(!e.denied(&frame_from([10, 0, 1, 1])), "a new lease ends the block");
    }
}
