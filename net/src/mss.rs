//! Clamping the MSS a peer announces in its SYN or SYN-ACK to what the path takes (`pmtu`). smoltcp takes the segment
//! size it sends from that option and from the interface MTU only, so lowering the announced value before smoltcp reads
//! the frame is the one per-destination lever there is. Input comes off the air: every access is bounds-checked.
#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use smoltcp::wire::{EthernetFrame, EthernetProtocol, IpAddress, TcpPacket};

use crate::pmtu::ip_header;

const SYN: u8 = 0x02;
const ACK: u8 = 0x10;
const TCP_HEADER: u16 = 20;
const OPT_END: u8 = 0;
const OPT_NOP: u8 = 1;
const OPT_MSS: u8 = 2;

/// The addresses, the TCP bytes' range inside the frame, for a received TCP segment over IPv4 or IPv6 (no options
/// beyond the base v4 header, no v6 extension headers).
fn tcp_part(frame: &[u8]) -> Option<(IpAddr, IpAddr, usize, usize)> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    let ip = eth.payload();
    let l2 = frame.len().checked_sub(ip.len())?;
    match eth.ethertype() {
        EthernetProtocol::Ipv4 => {
            let ihl = usize::from(*ip.first()? & 0x0f).checked_mul(4)?;
            if *ip.first()? >> 4 != 4 || *ip.get(9)? != 6 {
                return None;
            }
            // a fragment is not a whole segment: offset 0 and MF clear only
            if u16::from_be_bytes([*ip.get(6)?, *ip.get(7)?]) & 0x3fff != 0 {
                return None;
            }
            let total = usize::from(u16::from_be_bytes([*ip.get(2)?, *ip.get(3)?]));
            let a = |i: usize| {
                Some(Ipv4Addr::new(
                    *ip.get(i)?,
                    *ip.get(i.checked_add(1)?)?,
                    *ip.get(i.checked_add(2)?)?,
                    *ip.get(i.checked_add(3)?)?,
                ))
            };
            Some((IpAddr::V4(a(12)?), IpAddr::V4(a(16)?), l2.checked_add(ihl)?, l2.checked_add(total.min(ip.len()))?))
        }
        EthernetProtocol::Ipv6 => {
            if *ip.first()? >> 4 != 6 || *ip.get(6)? != 6 {
                return None;
            }
            let plen = usize::from(u16::from_be_bytes([*ip.get(4)?, *ip.get(5)?]));
            let a = |i: usize| -> Option<Ipv6Addr> {
                let mut b = [0u8; 16];
                b.copy_from_slice(ip.get(i..i.checked_add(16)?)?);
                Some(Ipv6Addr::from(b))
            };
            let start = l2.checked_add(40)?;
            Some((IpAddr::V6(a(8)?), IpAddr::V6(a(24)?), start, start.checked_add(plen)?.min(frame.len())))
        }
        _ => None,
    }
}

/// If `frame` is a SYN or SYN-ACK from a destination with a learned path MTU and announces a larger MSS, lowers the
/// MSS to fit and repairs the checksum. Returns whether the frame changed.
pub fn clamp_syn(frame: &mut [u8], limit: impl Fn(&IpAddr) -> Option<u16>) -> bool {
    let Some((src, dst, start, end)) = tcp_part(frame) else { return false };
    let Some(mtu) = limit(&src) else { return false };
    let max = mtu.saturating_sub(ip_header(&src)).saturating_sub(TCP_HEADER);
    let Some(tcp) = frame.get_mut(start..end) else { return false };
    if tcp.get(13).is_none_or(|f| f & SYN == 0) {
        return false;
    }
    // a segment with a wrong checksum is smoltcp's to drop: do not repair it into a valid one
    if !TcpPacket::new_checked(&*tcp).is_ok_and(|t| t.verify_checksum(&IpAddress::from(src), &IpAddress::from(dst))) {
        return false;
    }
    let hdr = tcp.get(12).map_or(0, |b| usize::from(b >> 4).saturating_mul(4));
    let mut i = TCP_HEADER as usize;
    let mut changed = false;
    while i < hdr {
        match tcp.get(i) {
            Some(&OPT_END) | None => break,
            Some(&OPT_NOP) => i = i.saturating_add(1),
            Some(&kind) => {
                let len = usize::from(tcp.get(i.saturating_add(1)).copied().unwrap_or(0));
                if len < 2 {
                    break;
                }
                if kind == OPT_MSS && len == 4 {
                    let at = i.saturating_add(2);
                    if let (Some(&h), Some(&l)) = (tcp.get(at), tcp.get(at.saturating_add(1))) {
                        if u16::from_be_bytes([h, l]) > max {
                            let b = max.to_be_bytes();
                            if let Some(d) = tcp.get_mut(at..at.saturating_add(2)) {
                                d.copy_from_slice(&b);
                                changed = true;
                            }
                        }
                    }
                }
                i = i.saturating_add(len);
            }
        }
    }
    if changed {
        TcpPacket::new_unchecked(tcp).fill_checksum(&IpAddress::from(src), &IpAddress::from(dst));
    }
    changed
}

/// The source address of an IPv4 or IPv6 frame.
pub fn source_of(frame: &[u8]) -> Option<IpAddr> {
    let eth = EthernetFrame::new_checked(frame).ok()?;
    let ip = eth.payload();
    match eth.ethertype() {
        EthernetProtocol::Ipv4 if *ip.first()? >> 4 == 4 => {
            Some(IpAddr::V4(Ipv4Addr::new(*ip.get(12)?, *ip.get(13)?, *ip.get(14)?, *ip.get(15)?)))
        }
        EthernetProtocol::Ipv6 if *ip.first()? >> 4 == 6 => {
            let mut b = [0u8; 16];
            b.copy_from_slice(ip.get(8..24)?);
            Some(IpAddr::V6(Ipv6Addr::from(b)))
        }
        _ => None,
    }
}

/// A SYN (no ACK) a frame we send carries: where it goes, both ports and the initial sequence number. The sequence
/// number is what an ICMP error about that connect must quote (RFC 5927).
pub fn syn_of(frame: &[u8]) -> Option<(IpAddr, u16, u16, u32)> {
    let (_, dst, start, end) = tcp_part(frame)?;
    let t = frame.get(start..end)?;
    if t.get(13)? & (SYN | ACK) != SYN {
        return None;
    }
    let be16 = |i: usize| Some(u16::from_be_bytes([*t.get(i)?, *t.get(i.checked_add(1)?)?]));
    let seq = u32::from_be_bytes([*t.get(4)?, *t.get(5)?, *t.get(6)?, *t.get(7)?]);
    Some((dst, be16(0)?, be16(2)?, seq))
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects, clippy::unwrap_used)]
mod tests {
    use super::*;

    /// An Ethernet + IPv4 + TCP SYN-ACK announcing `mss`, with valid checksums.
    fn synack_v4(mss: u16) -> std::vec::Vec<u8> {
        use smoltcp::wire::Ipv4Packet;
        let (src, dst) = (Ipv4Addr::new(10, 9, 0, 9), Ipv4Addr::new(10, 0, 0, 50));
        let mut f = std::vec![0u8; 14];
        f[12] = 0x08;
        let mut tcp = std::vec![0u8; 24];
        tcp[0..2].copy_from_slice(&7u16.to_be_bytes());
        tcp[2..4].copy_from_slice(&50000u16.to_be_bytes());
        tcp[12] = 6 << 4;
        tcp[13] = 0x12;
        tcp[20..24].copy_from_slice(&[2, 4, (mss >> 8) as u8, mss as u8]);
        TcpPacket::new_unchecked(&mut tcp[..]).fill_checksum(&IpAddress::from(src), &IpAddress::from(dst));
        let mut ip = std::vec![0x45u8, 0, 0, 44, 0, 0, 0, 0, 64, 6, 0, 0];
        ip.extend_from_slice(&src.octets());
        ip.extend_from_slice(&dst.octets());
        Ipv4Packet::new_unchecked(&mut ip[..]).fill_checksum();
        f.extend_from_slice(&ip);
        f.extend_from_slice(&tcp);
        f
    }

    #[test]
    fn a_valid_syn_ack_is_clamped_and_stays_valid_and_a_damaged_or_fragmented_one_is_not_touched() {
        let limit = |_: &IpAddr| Some(1280u16);
        let mut f = synack_v4(1460);
        assert!(clamp_syn(&mut f, limit));
        assert_eq!(u16::from_be_bytes([f[14 + 20 + 22], f[14 + 20 + 23]]), 1280 - 20 - 20);
        let (src, dst) = (IpAddress::from(Ipv4Addr::new(10, 9, 0, 9)), IpAddress::from(Ipv4Addr::new(10, 0, 0, 50)));
        assert!(TcpPacket::new_checked(&f[34..]).unwrap().verify_checksum(&src, &dst), "the checksum was repaired");
        // below the limit already: nothing to do
        let mut small = synack_v4(1000);
        assert!(!clamp_syn(&mut small, limit));
        // a damaged segment is not repaired into a valid one
        let mut bad = synack_v4(1460);
        bad[14 + 20 + 16] ^= 0xff;
        let before = bad.clone();
        assert!(!clamp_syn(&mut bad, limit));
        assert_eq!(bad, before);
        // a fragment is not a whole segment: more-fragments set, and a non-zero offset
        for frag in [0x2000u16, 0x0001] {
            let mut g = synack_v4(1460);
            g[14 + 6..14 + 8].copy_from_slice(&frag.to_be_bytes());
            let before = g.clone();
            assert!(!clamp_syn(&mut g, limit), "{frag:#x}");
            assert_eq!(g, before);
        }
    }

    #[test]
    fn malformed_frames_are_left_alone_and_never_panic() {
        let all = |_: &IpAddr| Some(1280u16);
        for n in 0..140usize {
            let mut f = std::vec![0u8; n];
            for (i, b) in f.iter_mut().enumerate() {
                *b = (i as u8).wrapping_mul(53);
            }
            for (ty, ver, proto_at) in [([0x08u8, 0x00], 0x45u8, 23usize), ([0x86, 0xdd], 0x60, 20)] {
                if n > 14 {
                    f[12] = ty[0];
                    f[13] = ty[1];
                    f[14] = ver;
                    f[proto_at.min(n - 1)] = 6;
                }
                let before = f.clone();
                assert!(!clamp_syn(&mut f, all), "garbage of {n} bytes");
                assert_eq!(f, before, "an unchanged frame stays byte for byte");
                let _ = syn_of(&f);
                // ihl 0, and an option of length 0 that would loop for ever
                if n > 14 {
                    f[14] = if ver == 0x45 { 0x40 } else { ver };
                }
                assert!(!clamp_syn(&mut f, all));
            }
        }
    }
}
