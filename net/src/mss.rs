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
