//! ICMP and ICMPv6 destination-unreachable messages for a TCP connection attempt (smoltcp reads none). A router that
//! says "no route" or "unreachable" ends the attempt at once instead of after the attempt's timeout, so a dual-stack
//! connect moves on to the next address without waiting out a blackhole. Input comes off the air: every access is
//! bounds-checked and nothing here can panic.
#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use smoltcp::wire::{
    EthernetFrame, EthernetProtocol, Icmpv4Message, Icmpv4Packet, Icmpv6Message, Icmpv6Packet, IpProtocol, Ipv4Packet,
    Ipv6Packet,
};

/// The connection attempt an unreachable message names: where it was going and the two ports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Unreach {
    pub dst: IpAddr,
    pub sport: u16,
    pub dport: u16,
}

/// ICMPv4 code 4 is "fragmentation needed" (a path MTU message, not a verdict on the destination).
const V4_FRAG_NEEDED: u8 = 4;

/// The TCP attempt a destination-unreachable frame is about, `None` for anything else.
pub fn tcp_unreachable(frame: &[u8]) -> Option<Unreach> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    match eth.ethertype() {
        EthernetProtocol::Ipv4 => v4(eth.payload()),
        EthernetProtocol::Ipv6 => v6(eth.payload()),
        _ => None,
    }
}

fn v4(p: &[u8]) -> Option<Unreach> {
    let ip = Ipv4Packet::new_checked(p).ok()?;
    if ip.next_header() != IpProtocol::Icmp || !ip.verify_checksum() {
        return None;
    }
    let icmp = Icmpv4Packet::new_checked(ip.payload()).ok()?;
    if icmp.msg_type() != Icmpv4Message::DstUnreachable || icmp.msg_code() == V4_FRAG_NEEDED || !icmp.verify_checksum()
    {
        return None;
    }
    // the original datagram: its IPv4 header and the first bytes of the TCP header
    let o = icmp.data();
    let ihl = usize::from(*o.first()? & 0x0f).checked_mul(4)?;
    if *o.first()? >> 4 != 4 || *o.get(9)? != 6 {
        return None;
    }
    let dst = Ipv4Addr::new(*o.get(16)?, *o.get(17)?, *o.get(18)?, *o.get(19)?);
    let (sport, dport) = ports(o.get(ihl..)?)?;
    Some(Unreach { dst: IpAddr::V4(dst), sport, dport })
}

fn v6(p: &[u8]) -> Option<Unreach> {
    let ip = Ipv6Packet::new_checked(p).ok()?;
    if ip.next_header() != IpProtocol::Icmpv6 {
        return None;
    }
    let icmp = Icmpv6Packet::new_checked(ip.payload()).ok()?;
    if icmp.msg_type() != Icmpv6Message::DstUnreachable || !icmp.verify_checksum(&ip.src_addr(), &ip.dst_addr()) {
        return None;
    }
    // the original packet: its IPv6 header (no extension headers) and the first bytes of the TCP header
    let o = icmp.payload();
    if *o.first()? >> 4 != 6 || *o.get(6)? != 6 {
        return None;
    }
    let mut a = [0u8; 16];
    a.copy_from_slice(o.get(24..40)?);
    let (sport, dport) = ports(o.get(40..)?)?;
    Some(Unreach { dst: IpAddr::V6(Ipv6Addr::from(a)), sport, dport })
}

fn ports(tcp: &[u8]) -> Option<(u16, u16)> {
    let be = |i: usize| Some(u16::from_be_bytes([*tcp.get(i)?, *tcp.get(i.checked_add(1)?)?]));
    Some((be(0)?, be(2)?))
}
