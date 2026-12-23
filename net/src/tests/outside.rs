//! What a stranger on the same network can send (#965): no frame ends the service. Each case runs through the whole
//! stack, because the panics these tests were written for were in smoltcp, behind our own parsers.

use smoltcp::wire::{EthernetFrame, EthernetProtocol, Icmpv4Packet, Icmpv6Packet, IpProtocol};
use smoltcp::wire::{Ipv4Packet, Ipv6Packet, TcpPacket, UdpPacket};
use std::vec::Vec;

use super::ra_unit::ra_frame;
use super::*;
use crate::socks::HALF_OPEN_MS;

/// A prefix information option (RFC 4861 section 4.6.2) with the on-link and autonomous flags set.
fn prefix_opt(prefix: &str, len: u8, valid: u32) -> Vec<u8> {
    let mut o = std::vec![3u8, 4, len, 0xc0];
    o.extend_from_slice(&valid.to_be_bytes());
    o.extend_from_slice(&valid.min(300).to_be_bytes());
    o.extend_from_slice(&[0; 4]);
    o.extend_from_slice(&prefix.parse::<Ipv6Addr>().unwrap().octets());
    o
}

fn stranger() -> Ipv6Addr {
    "fe80::bad".parse().unwrap()
}

/// The shipped configuration (DHCP and IPv6) on a network whose own router says nothing about IPv6.
fn quiet_lab() -> Lab {
    let mut l = lab(PeerCfg { v6: false, dns: names(), ..PeerCfg::default() }, V4Mode::Dhcp, true);
    l.run(3000);
    assert_eq!((l.net.status().ipv4, l.net.status().global6), (Some((LEASE4, 24)), None));
    l
}

fn hear(l: &mut Lab, frame: Vec<u8>) {
    l.wire.borrow_mut().to_host.push_back(frame);
    l.run(50);
}

fn global_after(opts: &[u8]) -> Option<Ipv6Addr> {
    let mut l = quiet_lab();
    hear(&mut l, ra_frame(opts, 255, stranger(), true));
    l.echo_udp(IpAddr::V4(REMOTE4));
    l.net.status().global6.map(|g| g.0)
}

#[test]
fn control_a_global_prefix_gives_an_address() {
    assert_eq!(global_after(&prefix_opt("2001:db8:1::", 64, 600)), Some(v6_eui(PREFIX6)));
    assert!(global_after(&prefix_opt("fd00:1::", 64, 600)).is_some(), "a unique local prefix is one too");
}

#[test]
fn a_prefix_no_host_can_have_gives_none_and_the_service_lives() {
    for p in ["ff02::", "ff0e:1::", "ff00::", "fe80::", "fe80:0:0:1::", "febf::", "::"] {
        assert_eq!(global_after(&prefix_opt(p, 64, 600)), None, "{p}");
    }
}

#[test]
fn a_prefix_longer_than_an_address_is_dropped() {
    for len in [129, 200, 255] {
        assert_eq!(global_after(&prefix_opt("2001:db8:1::", len, 600)), None, "/{len}");
        // a lifetime of zero takes another way through smoltcp
        assert_eq!(global_after(&prefix_opt("2001:db8:1::", len, 0)), None, "/{len} withdrawn");
    }
}

#[test]
fn a_bad_prefix_among_several_is_found_in_every_place() {
    let (good, bad) = (prefix_opt("2001:db8:1::", 64, 600), prefix_opt("ff02::", 64, 600));
    for opts in [[&good[..], &bad].concat(), [&bad[..], &good].concat(), [&good[..], &bad, &good].concat()] {
        assert_eq!(global_after(&opts), None);
    }
}

#[test]
fn more_prefixes_and_routers_than_the_tables_hold() {
    let mut l = quiet_lab();
    for i in 0..12u16 {
        let p = std::format!("2001:db8:{i:x}::");
        let from = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0xbad, i);
        hear(&mut l, ra_frame(&prefix_opt(&p, 64, 600), 255, from, true));
    }
    assert!(l.net.status().global6.is_some());
    l.echo_udp(IpAddr::V4(REMOTE4));
}

/// The route table has four places for both families; a stranger's routers must not take the one of IPv4.
#[test]
fn routers_heard_before_the_lease_leave_room_for_the_ipv4_gateway() {
    let mut l = lab(PeerCfg { v6: false, dhcp: false, dns: names(), ..PeerCfg::default() }, V4Mode::Dhcp, true);
    l.run(2000);
    for i in 0..8u16 {
        let from = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0xbad, i);
        hear(&mut l, ra_frame(&[], 255, from, true));
    }
    l.peer.set_dhcp(true);
    assert!(l.until(30_000, |l| l.net.status().ipv4.is_some()));
    // off-link: only the gateway leads there
    l.echo_udp(IpAddr::V4(REMOTE4));
}

/// A stranger's advertisement as a router for `life_s` seconds; 0 withdraws it.
fn router_ra(i: u16, life_s: u16) -> Vec<u8> {
    let mut f = ra_frame(&[], 255, Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0xbad, i), true);
    f[60..62].copy_from_slice(&life_s.to_be_bytes());
    fix_sums(&mut f);
    f
}

/// A network with IPv6 where the DHCP server is late and the router speaks only when told to.
fn late_lease_lab() -> Lab {
    let mut l = lab(PeerCfg { dhcp: false, dns: names(), ..PeerCfg::default() }, V4Mode::Dhcp, true);
    let solicit = |f: &[u8]| f.get(12..14) == Some(&[0x86, 0xdd]) && f.get(20) == Some(&58) && f.get(54) == Some(&133);
    l.wire.borrow_mut().drop_to_peer = Some(Box::new(solicit));
    l.run(2000);
    assert_eq!(l.net.status().global6, None, "control: not a word from the router yet");
    l
}

fn lease(l: &mut Lab) {
    l.peer.set_dhcp(true);
    assert!(l.until(60_000, |l| l.net.status().ipv4.is_some()));
}

/// Of several default routes smoltcp uses the last one.
#[test]
fn the_ipv4_gateway_does_not_take_the_place_of_the_router_in_use() {
    let mut l = late_lease_lab();
    for i in 0..3 {
        hear(&mut l, router_ra(i, 1800));
    }
    l.peer.send_ra_soon();
    l.run(100);
    l.echo_udp(IpAddr::V6(REMOTE6));
    lease(&mut l);
    l.echo_udp(IpAddr::V4(REMOTE4));
    l.echo_udp(IpAddr::V6(REMOTE6));
}

#[test]
fn a_router_that_made_room_for_the_ipv4_gateway_comes_back() {
    let mut l = late_lease_lab();
    l.peer.send_ra_soon();
    l.run(100);
    for i in 0..3 {
        hear(&mut l, router_ra(i, 1800));
    }
    lease(&mut l);
    for i in 0..3 {
        hear(&mut l, router_ra(i, 0));
    }
    l.echo_udp(IpAddr::V6(REMOTE6));
    l.echo_udp(IpAddr::V4(REMOTE4));
}

/// An ordinary network, with the lease before the router's first advertisement.
#[test]
fn a_router_that_speaks_after_the_lease_is_used() {
    let mut l = late_lease_lab();
    lease(&mut l);
    l.peer.send_ra_soon();
    l.run(100);
    l.echo_udp(IpAddr::V6(REMOTE6));
    l.echo_udp(IpAddr::V4(REMOTE4));
}

/// smoltcp takes one prefix from an advertisement, the last.
#[test]
fn two_good_prefixes_in_one_advertisement_give_one_address() {
    let (a, b) = (prefix_opt("2001:db8:1::", 64, 600), prefix_opt("2001:db8:2::", 64, 600));
    let second = v6_eui("2001:db8:2::".parse().unwrap());
    assert_eq!(global_after(&[&a[..], &b].concat()), Some(second));
    assert_eq!(global_after(&[&b[..], &a].concat()), Some(v6_eui(PREFIX6)));
}

#[test]
fn a_renewed_prefix_lives_on_and_a_withdrawn_one_is_gone() {
    let mut l = quiet_lab();
    let say = |l: &mut Lab, valid| hear(l, ra_frame(&prefix_opt("2001:db8:1::", 64, valid), 255, stranger(), true));
    let has = |l: &Lab| l.net.status().global6.map(|g| g.0) == Some(v6_eui(PREFIX6));
    say(&mut l, 20);
    l.run(15_000);
    say(&mut l, 20);
    l.run(15_000);
    assert!(has(&l), "30 s on, renewed after 15");
    l.run(10_000);
    assert!(!has(&l), "control: not renewed again");
    say(&mut l, 600);
    assert!(has(&l));
    say(&mut l, 0);
    assert!(!has(&l), "withdrawn");
    say(&mut l, 0);
    say(&mut l, 600);
    assert!(has(&l), "and announced again");
    l.echo_udp(IpAddr::V4(REMOTE4));
}

#[test]
fn cut_off_options_are_harmless() {
    let whole = [prefix_opt("ff02::", 64, 600), prefix_opt("2001:db8:1::", 64, 600)].concat();
    let mut l = quiet_lab();
    for n in 0..whole.len() {
        hear(&mut l, ra_frame(&whole[..n], 255, stranger(), true));
    }
    for units in [0, 1, 2, 3, 5, 255] {
        let mut o = prefix_opt("ff02::", 64, 600);
        o[1] = units;
        hear(&mut l, ra_frame(&o, 255, stranger(), true));
    }
    assert_eq!(l.net.status().global6, None);
    l.echo_udp(IpAddr::V4(REMOTE4));
}

/// smoltcp reads the ICMPv6 message behind a hop-by-hop header as well.
#[test]
fn an_advertisement_behind_a_hop_by_hop_header_is_dropped() {
    let mut l = quiet_lab();
    for opts in [prefix_opt("ff02::", 64, 600), prefix_opt("2001:db8:1::", 200, 600)] {
        let mut f = ra_frame(&opts, 255, stranger(), true);
        let len = u16::from_be_bytes([f[18], f[19]]) + 8;
        f[18..20].copy_from_slice(&len.to_be_bytes());
        f[20] = 0;
        // next header ICMPv6, no more than these 8 bytes, PadN over the rest
        f.splice(54..54, [58, 0, 1, 4, 0, 0, 0, 0]);
        hear(&mut l, f);
    }
    assert_eq!(l.net.status().global6, None);
    l.echo_udp(IpAddr::V4(REMOTE4));
}

#[test]
fn a_dns_server_from_an_advertisement_must_be_a_host() {
    let mut l = quiet_lab();
    let mut o = std::vec![25u8, 9, 0, 0, 0, 0, 2, 88];
    for a in ["::", "ff02::1", "::1", "2001:db8:9::9"] {
        o.extend_from_slice(&a.parse::<Ipv6Addr>().unwrap().octets());
    }
    hear(&mut l, ra_frame(&o, 255, stranger(), true));
    let dns: Vec<IpAddr> = l.net.status().dns.iter().collect();
    assert_eq!(dns, std::vec![IpAddr::V4(ROUTER4), IpAddr::V6(REMOTE6)]);
    assert!(matches!(l.lookup("v4.test", Family::V4), DnsState::Done(_)));
}

#[test]
fn a_gateway_that_is_no_host_is_no_gateway() {
    for r in [[0, 0, 0, 0], [224, 0, 0, 1], [255, 255, 255, 255], [127, 0, 0, 1]] {
        let pc = PeerCfg { router: Some(r.into()), dns: names(), ..PeerCfg::default() };
        let mut l = lab(pc, V4Mode::Dhcp, false);
        assert!(l.until(8000, |l| l.net.status().ipv4.is_some()));
        assert_eq!(l.net.status().gateway4, None, "{r:?}");
        // off-link, so this goes to the gateway: nothing answers, and nothing breaks
        let u = l.net.udp_open(APP, Family::Any).unwrap();
        let _ = l.net.udp_send_to(APP, u, IpAddr::V4(REMOTE4), 7, b"ping");
        l.run(3000);
        l.echo_udp(IpAddr::V4(ROUTER4));
    }
}

/// The address a lease came from is the one the renewal goes to.
#[test]
fn a_dhcp_answer_from_no_address_is_not_heard() {
    let pc = PeerCfg { lease_secs: 20, dns: names(), ..PeerCfg::default() };
    let mut l = lab(pc, V4Mode::Dhcp, false);
    l.wire.borrow_mut().mangle_to_host = Some(Box::new(|f| {
        if f[12..14] == [8, 0] && f[23] == 17 {
            f[26..30].fill(0);
            fix_sums(f);
        }
    }));
    l.run(60_000);
    assert_eq!(l.net.status().ipv4, None);
    l.wire.borrow_mut().mangle_to_host = None;
    assert!(l.until(30_000, |l| l.net.status().ipv4.is_some()), "the real server is heard");
}

/// The first segment of a connection to `port`, from an address where nobody answers.
fn syn_from_nowhere(port: u16) -> Vec<u8> {
    let (src, dst) = (Ipv4Addr::new(10, 0, 0, 66), LEASE4);
    let mut f = std::vec![0u8; 54];
    f[..6].copy_from_slice(&HOST_MAC);
    f[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 0x66]);
    f[12..14].copy_from_slice(&[8, 0]);
    f[14..24].copy_from_slice(&[0x45, 0, 0, 40, 0, 0, 0, 0, 64, 6]);
    f[26..30].copy_from_slice(&src.octets());
    f[30..34].copy_from_slice(&dst.octets());
    f[34..36].copy_from_slice(&4000u16.to_be_bytes());
    f[36..38].copy_from_slice(&port.to_be_bytes());
    f[41] = 1;
    f[46..50].copy_from_slice(&[0x50, 2, 4, 0]);
    fix_sums(&mut f);
    f
}

#[test]
fn a_half_open_connection_does_not_keep_the_listener() {
    let mut l = quiet_lab();
    let s = l.net.tcp_open(APP, Family::Any).unwrap();
    l.net.tcp_listen(APP, s, 8080).unwrap();
    for local in [5555, 5556] {
        hear(&mut l, syn_from_nowhere(8080));
        assert!(l.net.tcp_status(APP, s).unwrap().peer.is_some(), "control: the handshake was started");
        l.run(HALF_OPEN_MS + 100);
        assert_eq!(l.net.tcp_status(APP, s).unwrap().phase, TcpPhase::Listening);
        assert!(l.net.tcp_status(APP, s).unwrap().peer.is_none(), "round {local}: given up");
    }
    let c = l.peer.connect_to_host(IpAddr::V4(LEASE4).into(), 8080, 5557);
    assert!(l.until(5000, |l| l.net.tcp_status(APP, s).unwrap().phase == TcpPhase::Established));
    // the time is for the handshake only
    l.run(3 * HALF_OPEN_MS);
    assert_eq!(l.net.tcp_status(APP, s).unwrap().phase, TcpPhase::Established);
    l.peer.client(c).send_slice(b"incoming").unwrap();
    let mut buf = [0u8; 16];
    assert!(l.until(2000, |l| l.net.tcp_recv(APP, s, &mut buf) == Ok(8)));
}

/// Makes every checksum of a frame right again, so that a changed frame gets past them.
fn fix_sums(f: &mut [u8]) {
    let Ok(mut e) = EthernetFrame::new_checked(&mut f[..]) else { return };
    let (src, dst, proto, l4) = match e.ethertype() {
        EthernetProtocol::Ipv4 => {
            let Ok(mut p) = Ipv4Packet::new_checked(e.payload_mut()) else { return };
            p.fill_checksum();
            let (s, d, n, at) = (p.src_addr(), p.dst_addr(), p.next_header(), 14 + usize::from(p.header_len()));
            (IpAddr::V4(s), IpAddr::V4(d), n, at..14 + usize::from(p.total_len()))
        }
        EthernetProtocol::Ipv6 => {
            let Ok(p) = Ipv6Packet::new_checked(e.payload_mut()) else { return };
            (IpAddr::V6(p.src_addr()), IpAddr::V6(p.dst_addr()), p.next_header(), 54..p.total_len() + 14)
        }
        _ => return,
    };
    let Some(b) = f.get_mut(l4) else { return };
    match (proto, src, dst) {
        (IpProtocol::Icmp, ..) if b.len() >= 4 => Icmpv4Packet::new_unchecked(b).fill_checksum(),
        (IpProtocol::Icmpv6, IpAddr::V6(s), IpAddr::V6(d)) if b.len() >= 4 => {
            Icmpv6Packet::new_unchecked(b).fill_checksum(&s, &d)
        }
        (IpProtocol::Udp, ..) => {
            if let Ok(mut u) = UdpPacket::new_checked(b) {
                u.fill_checksum(&src.into(), &dst.into());
            }
        }
        (IpProtocol::Tcp, ..) if b.len() >= 20 => TcpPacket::new_unchecked(b).fill_checksum(&src.into(), &dst.into()),
        _ => {}
    }
}

/// Small repeatable random numbers (xorshift64*).
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
    }
}

/// Values that sit on an edge somewhere: lengths, types, the first byte of a multicast address.
const EDGES: [u8; 12] = [0, 1, 2, 3, 4, 58, 64, 127, 128, 129, 224, 255];

fn spoil(r: &mut Rng, f: &mut Vec<u8>) {
    // the addresses in front stay whole most of the time, or nearly every frame is dropped at the door
    let from = if r.below(4) == 0 { 0 } else { 34.min(f.len()) };
    for _ in 0..=r.below(4) {
        if from >= f.len() {
            return;
        }
        let at = from + r.below(f.len() - from);
        match r.below(8) {
            0..3 => f[at] = EDGES[r.below(EDGES.len())],
            3..5 => f[at] = r.below(256) as u8,
            5 => {
                let end = (at + 1 + r.below(16)).min(f.len());
                f[at..end].fill(if r.below(2) == 0 { 0 } else { 255 });
            }
            6 => f.truncate(at),
            _ => f[at] ^= 1 << r.below(8),
        }
    }
    if r.below(8) > 0 {
        fix_sums(f);
    }
}

/// One network life under `seed`: names, connections both ways and datagrams, while about one frame in three towards the
/// host is spoiled.
fn spoiled_life(seed: u64) {
    let pc = PeerCfg {
        rdnss: Some(REMOTE6),
        dns: names(),
        lease_secs: 6,
        ra_valid_secs: 5,
        ntp: std::vec![10, 0, 0, 1],
        ..PeerCfg::default()
    };
    let mut l = lab(pc, V4Mode::Dhcp, true);
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut m = Rng(r.below(1 << 30) as u64 | 1);
    l.wire.borrow_mut().mangle_to_host = Some(Box::new(move |f| {
        if m.below(3) == 0 {
            spoil(&mut m, f);
        }
    }));
    l.run(1500);
    let mut buf = [0u8; 2000];
    for _ in 0..12 {
        let name = names()[r.below(3)].0;
        let _ = l.net.dns_query(OTHER, name, Family::Any);
        let c = l.net.tcp_open(APP, Family::Any).ok();
        let srv = l.net.tcp_open(APP, Family::Any).ok();
        let u = l.net.udp_open(APP, Family::Any).ok();
        if let Some(c) = c {
            let _ = match r.below(3) {
                0 => l.net.tcp_connect(APP, c, IpAddr::V4(REMOTE4), 7),
                1 => l.net.tcp_connect(APP, c, IpAddr::V6(REMOTE6), 7),
                _ => l.net.tcp_connect_host(APP, c, name, 7),
            };
        }
        if let (Some(s), Some((a, _))) = (srv, l.net.status().ipv4) {
            let _ = l.net.tcp_listen(APP, s, 80);
            l.peer.connect_to_host(a.into(), 80, 40_000 + r.below(20_000) as u16);
        }
        for _ in 0..20 {
            for s in [c, srv].into_iter().flatten() {
                let _ = l.net.tcp_send(APP, s, &[7; 700]);
                let _ = l.net.tcp_recv(APP, s, &mut buf);
            }
            if let Some(u) = u {
                let _ = l.net.udp_send_to(APP, u, IpAddr::V4(ROUTER4), 7, b"ping");
                let _ = l.net.udp_recv_from(APP, u, &mut buf);
            }
            l.run(20);
            l.net.next_wakeup();
        }
        l.net.release_owner(APP);
        l.net.release_owner(OTHER);
        for o in [APP, OTHER] {
            l.net.register_owner(o, Caps::ALL, QUOTA).unwrap();
        }
    }
}

/// `LICHEN_NET_SPOIL` sets another number of lives for a longer search; a failure names its seed.
#[test]
fn spoiled_traffic_never_ends_the_service() {
    let lives = std::env::var("LICHEN_NET_SPOIL").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
    for seed in 1..=lives {
        let end = std::panic::catch_unwind(|| spoiled_life(seed));
        assert!(end.is_ok(), "seed {seed}");
    }
}
