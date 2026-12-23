//! Inspection of received Ethernet frames for what smoltcp does not do: RDNSS (RFC 8106) in router advertisements,
//! duplicate address detection (RFC 4862 section 5.4), and refusing advertisements it would panic on. Input comes off
//! the air, so every access is bounds-checked and nothing here can panic.
#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use core::net::Ipv6Addr;

use smoltcp::phy::ChecksumCapabilities;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, Icmpv6Packet, Icmpv6Repr, IpProtocol, Ipv6Packet, Ipv6Repr,
    NdiscRepr,
};

const ICMP_RA: u8 = 134;
const ICMP_NS: u8 = 135;
const ICMP_NA: u8 = 136;
const OPT_PREFIX: u8 = 3;
const OPT_RDNSS: u8 = 25;
/// Ethernet (14) + IPv6 (40).
const L3: usize = 54;
/// ICMPv6 header (4) + RA fixed part (12).
const RA_FIXED: usize = 16;

/// The ICMPv6 message of a frame that passed the checks every ND message needs: IPv6, hop limit 255 (so it did
/// not cross a router), a valid checksum. Returns the source address and the ICMPv6 bytes.
fn nd_message(frame: &[u8]) -> Option<(Ipv6Addr, Ipv6Addr, &[u8])> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    if eth.ethertype() != EthernetProtocol::Ipv6 {
        return None;
    }
    let ip = Ipv6Packet::new_checked(eth.payload()).ok()?;
    if ip.next_header() != IpProtocol::Icmpv6 || ip.hop_limit() != 255 {
        return None;
    }
    let (src, dst) = (ip.src_addr(), ip.dst_addr());
    let icmp = Icmpv6Packet::new_checked(ip.payload()).ok()?;
    if !icmp.verify_checksum(&src, &dst) {
        return None;
    }
    Some((src, dst, ip.payload()))
}

fn is_link_local(a: &Ipv6Addr) -> bool {
    a.segments().first().is_some_and(|s| s & 0xffc0 == 0xfe80)
}

/// Whether smoltcp must not see this frame: a router advertisement with a prefix no address can be made of. smoltcp
/// 0.14 takes such a prefix as it comes and panics: on the multicast address it builds from one, and on a prefix length
/// over 128. The whole advertisement goes, also when its other prefixes are good.
pub fn refused(frame: &[u8]) -> bool {
    if icmp_behind_hop_by_hop(frame) {
        return true;
    }
    let Some((_, _, icmp)) = nd_message(frame) else { return false };
    if icmp.first() != Some(&ICMP_RA) {
        return false;
    }
    let mut opts = icmp.get(RA_FIXED..).unwrap_or(&[]);
    while let (Some(&kind), Some(&units)) = (opts.first(), opts.get(1)) {
        let len = usize::from(units).saturating_mul(8);
        let Some(opt) = opts.get(..len).filter(|_| len > 0) else { return true };
        if kind == OPT_PREFIX && !prefix_ok(opt) {
            return true;
        }
        opts = opts.get(len..).unwrap_or(&[]);
    }
    false
}

/// smoltcp looks for an ICMPv6 message behind a hop-by-hop header too, where [`nd_message`] does not. Only multicast
/// listener queries come that way, and the stack does not read those.
fn icmp_behind_hop_by_hop(frame: &[u8]) -> bool {
    let Ok(eth) = EthernetFrame::new_checked(frame) else { return false };
    if eth.ethertype() != EthernetProtocol::Ipv6 {
        return false;
    }
    let Ok(ip) = Ipv6Packet::new_checked(eth.payload()) else { return false };
    ip.next_header() == IpProtocol::HopByHop
        && ip.payload().first().copied().map(IpProtocol::from) == Some(IpProtocol::Icmpv6)
}

/// A prefix information option smoltcp can take. `fe80::/64` is one it ignores by itself, as RFC 4862 asks; the rest of
/// the link-local range it would make an address of.
fn prefix_ok(opt: &[u8]) -> bool {
    let (Some(&len), Some(p)) = (opt.get(2), opt.get(16..32).and_then(|b| <[u8; 16]>::try_from(b).ok())) else {
        return false;
    };
    let p = Ipv6Addr::from(p);
    let [a, b, c, d, ..] = p.segments();
    let net = [a, b, c, d];
    len <= 128 && !p.is_multicast() && net != [0; 4] && (!is_link_local(&p) || net == [0xfe80, 0, 0, 0])
}

/// An address one host can have, so one that can be asked something.
fn is_host(a: &Ipv6Addr) -> bool {
    !(a.is_unspecified() || a.is_multicast() || a.is_loopback())
}

/// Calls `f(server, lifetime_s)` for every RDNSS address of a valid router advertisement (link-local source).
/// A lifetime of 0 withdraws the server.
pub fn rdnss(frame: &[u8], mut f: impl FnMut(Ipv6Addr, u32)) {
    let Some((src, _, icmp)) = nd_message(frame) else { return };
    if !is_link_local(&src) || icmp.first() != Some(&ICMP_RA) {
        return;
    }
    let mut opts = icmp.get(RA_FIXED..).unwrap_or(&[]);
    while let (Some(&kind), Some(&units)) = (opts.first(), opts.get(1)) {
        let len = usize::from(units).saturating_mul(8);
        // A zero length would loop forever; RFC 4861 says drop the whole message.
        let Some(opt) = opts.get(..len).filter(|_| len > 0) else { return };
        if kind == OPT_RDNSS && units >= 3 && units % 2 == 1 {
            let life = opt.get(4..8).and_then(|b| <[u8; 4]>::try_from(b).ok()).map(u32::from_be_bytes);
            let (servers, _) = opt.get(8..).unwrap_or(&[]).as_chunks::<16>();
            for server in servers.iter().map(|o| Ipv6Addr::from(*o)).filter(is_host) {
                if let Some(life) = life {
                    f(server, life);
                }
            }
        }
        opts = opts.get(len..).unwrap_or(&[]);
    }
}

/// True when `frame` shows another node owns, or is probing for, `target`: a neighbor advertisement for it, or a
/// neighbor solicitation for it from the unspecified address that is not our own probe (`own_mac`).
pub fn dad_conflict(frame: &[u8], target: &Ipv6Addr, own_mac: [u8; 6]) -> bool {
    let Some((src, _, icmp)) = nd_message(frame) else { return false };
    let t = icmp.get(8..24).and_then(|b| <[u8; 16]>::try_from(b).ok()).map(Ipv6Addr::from);
    if t.as_ref() != Some(target) {
        return false;
    }
    match icmp.first() {
        Some(&ICMP_NA) => true,
        Some(&ICMP_NS) => {
            let from_us = frame.get(6..12) == Some(&own_mac[..]);
            src.is_unspecified() && !from_us
        }
        _ => false,
    }
}

/// The EUI-64 link-local address of a MAC (the interface identifier smoltcp's SLAAC addresses share).
pub fn link_local(mac: [u8; 6]) -> Ipv6Addr {
    let [a, b, c, d, e, f] = mac;
    Ipv6Addr::from([0xfe, 0x80, 0, 0, 0, 0, 0, 0, a ^ 2, b, c, 0xff, 0xfe, d, e, f])
}

/// Builds the DAD probe for `target` (neighbor solicitation from `::` to the solicited-node group) into `out`.
pub fn dad_probe(mac: [u8; 6], target: &Ipv6Addr, out: &mut [u8]) -> Option<usize> {
    let o = target.octets();
    let [.., x, y, z] = o;
    let dst = Ipv6Addr::from([0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, x, y, z]);
    let icmp = Icmpv6Repr::Ndisc(NdiscRepr::NeighborSolicit { target_addr: *target, lladdr: None });
    let ip = Ipv6Repr {
        src_addr: Ipv6Addr::UNSPECIFIED,
        dst_addr: dst,
        next_header: IpProtocol::Icmpv6,
        payload_len: icmp.buffer_len(),
        hop_limit: 255,
    };
    let total = L3.checked_add(icmp.buffer_len())?;
    let buf = out.get_mut(..total)?;
    let mut eth = EthernetFrame::new_checked(&mut *buf).ok()?;
    eth.set_src_addr(EthernetAddress(mac));
    eth.set_dst_addr(EthernetAddress([0x33, 0x33, 0xff, x, y, z]));
    eth.set_ethertype(EthernetProtocol::Ipv6);
    let mut ip_pkt = Ipv6Packet::new_unchecked(eth.payload_mut());
    ip.emit(&mut ip_pkt);
    let mut icmp_pkt = Icmpv6Packet::new_unchecked(ip_pkt.payload_mut());
    icmp.emit(&ip.src_addr, &ip.dst_addr, &mut icmp_pkt, &ChecksumCapabilities::default());
    Some(total)
}
