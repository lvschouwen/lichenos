//! ICMP and ICMPv6 destination-unreachable messages for a TCP connection attempt or a UDP datagram (smoltcp reads none). A router that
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
    /// The transport of the datagram the message is about: TCP (6) or UDP (17).
    pub proto: u8,
    /// The code says the port has no listener (ICMPv4 code 3, ICMPv6 code 4), not that the network cannot be reached.
    pub port_closed: bool,
    pub dst: IpAddr,
    pub sport: u16,
    pub dport: u16,
}

/// ICMPv4 code 4 is "fragmentation needed" (a path MTU message, not a verdict on the destination).
const V4_FRAG_NEEDED: u8 = 4;
const TCP: u8 = 6;
const UDP: u8 = 17;

/// What a router told us.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Msg {
    /// A TCP attempt's destination is unreachable.
    Unreach(Unreach),
    /// Packets to `dst` must be at most `mtu` bytes (ICMPv6 Packet Too Big, ICMPv4 fragmentation needed).
    TooBig { dst: IpAddr, mtu: u16 },
}

/// The ICMP message a received frame carries, `None` for anything else or anything that fails a check.
pub fn classify(frame: &[u8]) -> Option<Msg> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    match eth.ethertype() {
        EthernetProtocol::Ipv4 => v4(eth.payload()),
        EthernetProtocol::Ipv6 => v6(eth.payload()),
        _ => None,
    }
}

fn v4(p: &[u8]) -> Option<Msg> {
    let ip = Ipv4Packet::new_checked(p).ok()?;
    if ip.next_header() != IpProtocol::Icmp || !ip.verify_checksum() {
        return None;
    }
    let icmp = Icmpv4Packet::new_checked(ip.payload()).ok()?;
    if icmp.msg_type() != Icmpv4Message::DstUnreachable || !icmp.verify_checksum() {
        return None;
    }
    // the original datagram: its IPv4 header and the first bytes of its payload
    let o = icmp.data();
    let ihl = usize::from(*o.first()? & 0x0f).checked_mul(4)?;
    if *o.first()? >> 4 != 4 {
        return None;
    }
    let dst = IpAddr::V4(Ipv4Addr::new(*o.get(16)?, *o.get(17)?, *o.get(18)?, *o.get(19)?));
    if icmp.msg_code() == V4_FRAG_NEEDED {
        // next-hop MTU in the last two bytes of the ICMP header; 0 is an old router that does not say
        let ip_bytes = ip.payload();
        let mtu = u16::from_be_bytes([*ip_bytes.get(6)?, *ip_bytes.get(7)?]);
        return (mtu != 0).then_some(Msg::TooBig { dst, mtu });
    }
    let proto = *o.get(9)?;
    if proto != TCP && proto != UDP {
        return None;
    }
    let (sport, dport) = ports(o.get(ihl..)?)?;
    Some(Msg::Unreach(Unreach { proto, port_closed: icmp.msg_code() == 3, dst, sport, dport }))
}

fn v6(p: &[u8]) -> Option<Msg> {
    let ip = Ipv6Packet::new_checked(p).ok()?;
    if ip.next_header() != IpProtocol::Icmpv6 {
        return None;
    }
    let icmp = Icmpv6Packet::new_checked(ip.payload()).ok()?;
    let (ty, payload) = (icmp.msg_type(), ip.payload());
    if !matches!(ty, Icmpv6Message::DstUnreachable | Icmpv6Message::PktTooBig)
        || !icmp.verify_checksum(&ip.src_addr(), &ip.dst_addr())
    {
        return None;
    }
    // the original packet: its IPv6 header (no extension headers) and the first bytes of its payload
    let o = icmp.payload();
    if *o.first()? >> 4 != 6 {
        return None;
    }
    let mut a = [0u8; 16];
    a.copy_from_slice(o.get(24..40)?);
    let dst = IpAddr::V6(Ipv6Addr::from(a));
    if ty == Icmpv6Message::PktTooBig {
        let m = u32::from_be_bytes([*payload.get(4)?, *payload.get(5)?, *payload.get(6)?, *payload.get(7)?]);
        return Some(Msg::TooBig { dst, mtu: u16::try_from(m).unwrap_or(u16::MAX) });
    }
    let proto = *o.get(6)?;
    if proto != TCP && proto != UDP {
        return None;
    }
    let (sport, dport) = ports(o.get(40..)?)?;
    Some(Msg::Unreach(Unreach { proto, port_closed: icmp.msg_code() == 4, dst, sport, dport }))
}

fn ports(tcp: &[u8]) -> Option<(u16, u16)> {
    let be = |i: usize| Some(u16::from_be_bytes([*tcp.get(i)?, *tcp.get(i.checked_add(1)?)?]));
    Some((be(0)?, be(2)?))
}
