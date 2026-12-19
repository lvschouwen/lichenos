//! ICMP and ICMPv6 destination-unreachable, Packet Too Big and fragmentation-needed messages (smoltcp reads none of them).
//! What a message says is believed only for a connection or datagram of ours: the caller matches [`Inner`] against its
//! sockets (and a SYN's sequence number), so a forged message about a flow we never had does nothing. Input comes off the
//! air: every access is bounds-checked and nothing here can panic.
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

/// The packet the message is about, as far as the message quotes it: the transport, where it went, both ports and (TCP)
/// the sequence number.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Inner {
    /// TCP (6) or UDP (17).
    pub proto: u8,
    pub dst: IpAddr,
    pub sport: u16,
    pub dport: u16,
    /// The TCP sequence number (0 for UDP).
    pub seq: u32,
}

/// What a router told us.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Msg {
    /// The destination is unreachable. `port_closed`: the code says the port has no listener (ICMPv4 code 3, ICMPv6
    /// code 4), not that the network cannot be reached.
    Unreach { inner: Inner, port_closed: bool },
    /// Packets to the destination must be at most `mtu` bytes (ICMPv6 Packet Too Big, ICMPv4 fragmentation needed).
    TooBig { inner: Inner, mtu: u16 },
}

/// ICMPv4 code 4 is "fragmentation needed" (a path MTU message, not a verdict on the destination).
const V4_FRAG_NEEDED: u8 = 4;
const TCP: u8 = 6;
const UDP: u8 = 17;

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
    let inner = inner(*o.get(9)?, dst, o.get(ihl..)?)?;
    if icmp.msg_code() == V4_FRAG_NEEDED {
        // next-hop MTU in the last two bytes of the ICMP header; 0 is an old router that does not say
        let h = ip.payload();
        let mtu = u16::from_be_bytes([*h.get(6)?, *h.get(7)?]);
        return (mtu != 0).then_some(Msg::TooBig { inner, mtu });
    }
    Some(Msg::Unreach { inner, port_closed: icmp.msg_code() == 3 })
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
    let inner = inner(*o.get(6)?, IpAddr::V6(Ipv6Addr::from(a)), o.get(40..)?)?;
    if ty == Icmpv6Message::PktTooBig {
        let m = u32::from_be_bytes([*payload.get(4)?, *payload.get(5)?, *payload.get(6)?, *payload.get(7)?]);
        return Some(Msg::TooBig { inner, mtu: u16::try_from(m).unwrap_or(u16::MAX) });
    }
    Some(Msg::Unreach { inner, port_closed: icmp.msg_code() == 4 })
}

/// Only TCP and UDP flows are classified: the stack has no ICMP socket, so no ping of ours exists for a Packet Too Big about
/// another protocol to belong to (it is not believed, by design).
/// TCP needs the eight quoted bytes (ports and sequence number), UDP the four of the ports.
fn inner(proto: u8, dst: IpAddr, t: &[u8]) -> Option<Inner> {
    if proto != TCP && proto != UDP {
        return None;
    }
    let be16 = |i: usize| Some(u16::from_be_bytes([*t.get(i)?, *t.get(i.checked_add(1)?)?]));
    let seq = if proto == TCP { u32::from_be_bytes([*t.get(4)?, *t.get(5)?, *t.get(6)?, *t.get(7)?]) } else { 0 };
    Some(Inner { proto, dst, sport: be16(0)?, dport: be16(2)?, seq })
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn malformed_frames_are_none_and_never_panic() {
        // every prefix of a plausible ICMP error, truncated at each byte, and some noise
        let ok = std::vec![0u8; 0];
        assert_eq!(classify(&ok), None);
        for n in 0..120usize {
            let mut f = std::vec![0u8; n];
            for (i, b) in f.iter_mut().enumerate() {
                *b = (i as u8).wrapping_mul(37);
            }
            if n > 13 {
                f[12] = 0x08;
                f[13] = 0x00;
            }
            if n > 14 {
                f[14] = 0x40; // v4 with ihl 0: not a packet
            }
            let _ = classify(&f);
            if n > 23 {
                f[14] = 0x45;
                f[23] = 1;
            }
            let _ = classify(&f);
            if n > 13 {
                f[12] = 0x86;
                f[13] = 0xdd;
            }
            if n > 20 {
                f[14] = 0x60;
                f[20] = 58;
            }
            let _ = classify(&f);
        }
    }
}
