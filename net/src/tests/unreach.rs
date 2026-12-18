//! ICMP and ICMPv6 destination-unreachable messages end a TCP attempt at once (`icmperr`).

use std::cell::RefCell;
use std::rc::Rc;
use std::vec::Vec;

use smoltcp::wire::{Icmpv4Packet, Icmpv6Packet, Ipv4Packet};

use super::*;

pub(super) type Seen = Rc<RefCell<Vec<Vec<u8>>>>;

fn dual() -> Lab {
    let pc = PeerCfg { rdnss: Some(REMOTE6), dns: names(), ..PeerCfg::default() };
    lab(pc, V4Mode::Dhcp, true)
}

/// Drops the SYNs of one family on their way to the peer and keeps a copy of each.
pub(super) fn eat_syns(w: &W, v6: bool) -> Seen {
    let seen: Seen = Rc::default();
    let keep = seen.clone();
    w.borrow_mut().drop_to_peer = Some(Box::new(move |f: &[u8]| {
        let (ty, proto, flags) = if v6 { ([0x86, 0xdd], 20, 14 + 40 + 13) } else { ([0x08, 0x00], 23, 14 + 20 + 13) };
        let syn =
            f.get(12..14) == Some(&ty[..]) && f.get(proto) == Some(&6) && f.get(flags).is_some_and(|x| x & 0x12 == 2);
        if syn {
            keep.borrow_mut().push(f.to_vec());
        }
        syn
    }));
    seen
}

/// The router's "unreachable" about `syn` (a frame the host sent), with the destination port changed to `dport` when
/// given, so a message about another connection can be made.
pub(super) fn unreach_v6(syn: &[u8], dport: Option<u16>) -> Vec<u8> {
    unreach_v6_seq(syn, dport, 0)
}

/// As `unreach_v6`, quoting a sequence number that differs from the SYN's by `flip` (xor).
pub(super) fn unreach_v6_seq(syn: &[u8], dport: Option<u16>, flip: u32) -> Vec<u8> {
    let mut orig = syn.get(14..14 + 48).unwrap().to_vec();
    for (b, f) in orig[44..48].iter_mut().zip(flip.to_be_bytes()) {
        *b ^= f;
    }
    if let Some(p) = dport {
        orig[42..44].copy_from_slice(&p.to_be_bytes());
    }
    let (src, dst) = (peer_ll(), Ipv6Addr::from(<[u8; 16]>::try_from(&orig[8..24]).unwrap()));
    let mut icmp = std::vec![1u8, 0, 0, 0, 0, 0, 0, 0];
    icmp.extend_from_slice(&orig);
    Icmpv6Packet::new_unchecked(&mut icmp[..]).fill_checksum(&src, &dst);
    let mut f = std::vec![0u8; 14];
    f[..6].copy_from_slice(&HOST_MAC);
    f[6..12].copy_from_slice(&PEER_MAC);
    f[12..14].copy_from_slice(&[0x86, 0xdd]);
    f.extend_from_slice(&[0x60, 0, 0, 0]);
    f.extend_from_slice(&(icmp.len() as u16).to_be_bytes());
    f.extend_from_slice(&[58, 64]);
    f.extend_from_slice(&src.octets());
    f.extend_from_slice(&dst.octets());
    f.extend_from_slice(&icmp);
    f
}

pub(super) fn unreach_v4(syn: &[u8], code: u8) -> Vec<u8> {
    let orig = syn.get(14..14 + 28).unwrap();
    let mut icmp = std::vec![3u8, code, 0, 0, 0, 0, 0, 0];
    icmp.extend_from_slice(orig);
    Icmpv4Packet::new_unchecked(&mut icmp[..]).fill_checksum();
    let mut f = std::vec![0u8; 14];
    f[..6].copy_from_slice(&HOST_MAC);
    f[6..12].copy_from_slice(&PEER_MAC);
    f[12..14].copy_from_slice(&[0x08, 0x00]);
    let mut ip = std::vec![0x45u8, 0, 0, 0, 0, 0, 0, 0, 64, 1, 0, 0];
    ip[2..4].copy_from_slice(&((20 + icmp.len()) as u16).to_be_bytes());
    ip.extend_from_slice(&ROUTER4.octets());
    ip.extend_from_slice(&orig[12..16]);
    Ipv4Packet::new_unchecked(&mut ip[..]).fill_checksum();
    f.extend_from_slice(&ip);
    f.extend_from_slice(&icmp);
    f
}

/// Runs until the first SYN was seen, then answers it with `reply(syn)`.
fn answer_first_syn(l: &mut Lab, seen: &Seen, reply: impl Fn(&[u8]) -> Vec<u8>) -> u64 {
    assert!(l.until(3000, |_| !seen.borrow().is_empty()), "no SYN went out");
    let f = reply(&seen.borrow()[0]);
    l.wire.borrow_mut().to_host.push_back(f);
    l.now
}

#[test]
fn an_icmpv6_unreachable_moves_a_dual_stack_connect_to_v4_at_once() {
    let mut l = dual();
    l.online();
    let seen = eat_syns(&l.wire, true);
    let s = l.net.tcp_open(APP, Family::Any).unwrap();
    l.net.tcp_connect_host(APP, s, "dual.test", 7).unwrap();
    let t0 = answer_first_syn(&mut l, &seen, |f| unreach_v6(f, None));
    l.established(s);
    assert_eq!(l.net.tcp_status(APP, s).unwrap().peer, Some((IpAddr::V4(REMOTE4), 7)));
    let took = l.now - t0;
    assert!(took < 300, "took {took} ms, the blackhole bound is {}", l.net.cfg.attempt_ms);
    l.echo_tcp(s);
}

/// Milliseconds from the SYN to the v4 connection when `reply` (if any) answers the v6 SYN.
type Reply = fn(&[u8]) -> Vec<u8>;

fn fallback_after(reply: Option<Reply>) -> u64 {
    let mut l = dual();
    l.online();
    let seen = eat_syns(&l.wire, true);
    let s = l.net.tcp_open(APP, Family::Any).unwrap();
    l.net.tcp_connect_host(APP, s, "dual.test", 7).unwrap();
    let t0 = match reply {
        Some(r) => answer_first_syn(&mut l, &seen, r),
        None => {
            assert!(l.until(3000, |_| !seen.borrow().is_empty()));
            l.now
        }
    };
    l.established(s);
    l.now - t0
}

#[test]
fn an_unreachable_about_another_connection_changes_nothing() {
    let control = fallback_after(None);
    let other = fallback_after(Some(|f| unreach_v6(f, Some(8))));
    assert!(control > 300, "the control fell back after {control} ms");
    assert!(other.abs_diff(control) <= 10, "control {control} ms, with the other connection's message {other} ms");
}

#[test]
fn an_icmpv4_unreachable_fails_a_v4_only_connect_with_no_route() {
    let mut l = dual();
    l.online();
    let seen = eat_syns(&l.wire, false);
    let s = l.net.tcp_open(APP, Family::V4).unwrap();
    l.net.tcp_connect_host(APP, s, "v4.test", 7).unwrap();
    let _ = answer_first_syn(&mut l, &seen, |f| unreach_v4(f, 1));
    assert!(l.until(500, |l| l.net.tcp_status(APP, s).unwrap().phase == TcpPhase::Failed));
    assert_eq!(l.net.tcp_status(APP, s).unwrap().error, Some(Error::NoRoute));
}

#[test]
fn fragmentation_needed_and_a_damaged_checksum_are_not_a_verdict() {
    let mut l = dual();
    l.online();
    let seen = eat_syns(&l.wire, false);
    let s = l.net.tcp_open(APP, Family::V4).unwrap();
    l.net.tcp_connect_host(APP, s, "v4.test", 7).unwrap();
    let _ = answer_first_syn(&mut l, &seen, |f| unreach_v4(f, 4));
    l.run(200);
    let mut bad = unreach_v4(&seen.borrow()[0], 1);
    let n = bad.len();
    bad[n - 1] ^= 0xff;
    l.wire.borrow_mut().to_host.push_back(bad);
    l.run(200);
    assert_eq!(l.net.tcp_status(APP, s).unwrap().phase, TcpPhase::Connecting);
}

/// ICMPv6 Packet Too Big about `orig_frame` (a frame the host sent to the destination), announcing `mtu`.
pub(super) fn too_big_v6(orig_frame: &[u8], mtu: u32) -> Vec<u8> {
    let mut f = unreach_v6(orig_frame, None);
    // IPv6 header 40 + Ethernet 14: the ICMPv6 type, then the checksum, then the MTU word
    f[54] = 2;
    f[58..62].copy_from_slice(&mtu.to_be_bytes());
    let src = peer_ll();
    let dst = Ipv6Addr::from(<[u8; 16]>::try_from(&f[14 + 24..14 + 40]).unwrap());
    let icmp = &mut f[54..];
    icmp[2] = 0;
    icmp[3] = 0;
    Icmpv6Packet::new_unchecked(&mut icmp[..]).fill_checksum(&src, &dst);
    f
}

/// Drops (and keeps) the UDP datagrams the host sends to `REMOTE4` or `REMOTE6`.
fn eat_udp(w: &W) -> Seen {
    let seen: Seen = Rc::default();
    let keep = seen.clone();
    w.borrow_mut().drop_to_peer = Some(Box::new(move |f: &[u8]| {
        let v4 = f.get(12..14) == Some(&[0x08, 0x00])
            && f.get(23) == Some(&17)
            && f.get(30..34) == Some(&REMOTE4.octets()[..]);
        let v6 = f.get(12..14) == Some(&[0x86, 0xdd])
            && f.get(20) == Some(&17)
            && f.get(38..54) == Some(&REMOTE6.octets()[..]);
        if v4 || v6 {
            keep.borrow_mut().push(f.to_vec());
        }
        v4 || v6
    }));
    seen
}

#[test]
fn an_icmp_error_about_the_last_udp_datagram_is_reported_once_and_others_are_not() {
    let mut l = dual();
    l.online();
    let seen = eat_udp(&l.wire);
    let u = l.net.udp_open(APP, Family::Any).unwrap();
    let mut buf = [0u8; 16];

    // v4: port unreachable (code 3) -> Refused on the next receive, once
    l.net.udp_send_to(APP, u, IpAddr::V4(REMOTE4), 9, b"x").unwrap();
    assert!(l.until(1000, |_| !seen.borrow().is_empty()));
    let sent = seen.borrow()[0].clone();
    let f = unreach_v4(&sent, 3);
    l.wire.borrow_mut().to_host.push_back(f);
    l.run(50);
    assert_eq!(l.net.udp_recv_from(APP, u, &mut buf).map(|_| ()), Err(Error::Refused));
    assert_eq!(l.net.udp_recv_from(APP, u, &mut buf).map(|_| ()), Err(Error::WouldBlock), "reported once");

    // a message about a datagram to another port is not about the last one
    let mut other = unreach_v4(&sent, 3);
    other[14 + 20 + 8 + 20 + 2..14 + 20 + 8 + 20 + 4].copy_from_slice(&1234u16.to_be_bytes());
    other = fix_v4(other);
    l.wire.borrow_mut().to_host.push_back(other);
    l.run(50);
    assert_eq!(l.net.udp_recv_from(APP, u, &mut buf).map(|_| ()), Err(Error::WouldBlock));

    // v6: no route (code 0) -> NoRoute on the next send
    seen.borrow_mut().clear();
    l.net.udp_send_to(APP, u, IpAddr::V6(REMOTE6), 9, b"x").unwrap();
    assert!(l.until(4000, |_| !seen.borrow().is_empty()));
    let sent6 = seen.borrow()[0].clone();
    l.wire.borrow_mut().to_host.push_back(unreach_v6(&sent6, None));
    l.run(50);
    assert_eq!(l.net.udp_send_to(APP, u, IpAddr::V6(REMOTE6), 9, b"x"), Err(Error::NoRoute));
    assert_eq!(l.net.udp_send_to(APP, u, IpAddr::V6(REMOTE6), 9, b"x"), Ok(()), "and the socket still works");
}

/// Recomputes both checksums of an ICMPv4 frame built by `unreach_v4` after a test edited it.
fn fix_v4(mut f: Vec<u8>) -> Vec<u8> {
    let icmp = &mut f[14 + 20..];
    icmp[2] = 0;
    icmp[3] = 0;
    Icmpv4Packet::new_unchecked(&mut icmp[..]).fill_checksum();
    f
}

#[test]
fn an_unreachable_that_quotes_the_wrong_sequence_number_is_not_believed() {
    let mut l = dual();
    l.online();
    let seen = eat_syns(&l.wire, true);
    let s = l.net.tcp_open(APP, Family::V6).unwrap();
    l.net.tcp_connect(APP, s, IpAddr::V6(REMOTE6), 7).unwrap();
    let _ = answer_first_syn(&mut l, &seen, |f| unreach_v6_seq(f, None, 0x100));
    l.run(300);
    assert_eq!(
        l.net.tcp_status(APP, s).unwrap().phase,
        TcpPhase::Connecting,
        "a forger does not know the sequence number"
    );
    l.wire.borrow_mut().to_host.push_back(unreach_v6_seq(&seen.borrow()[0], None, 0));
    assert!(l.until(300, |l| l.net.tcp_status(APP, s).unwrap().phase == TcpPhase::Failed));
}
