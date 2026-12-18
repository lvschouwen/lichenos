//! Path MTU: Packet Too Big and "fragmentation needed" bound later connections and UDP sends to that destination.

use super::unreach::{eat_syns, too_big_v6};
use super::*;

fn v6_only() -> Lab {
    let pc = PeerCfg { v4: false, rdnss: Some(REMOTE6), dns: names(), ..PeerCfg::default() };
    lab(pc, V4Mode::Off, true)
}

/// A frame the host sent to REMOTE6, for a router to complain about.
/// The connection stays: a router's message is believed only about a flow we have.
fn some_frame_to_remote6(l: &mut Lab) -> std::vec::Vec<u8> {
    let seen = eat_syns(&l.wire, true);
    let s = l.net.tcp_open(APP, Family::V6).unwrap();
    l.net.tcp_connect(APP, s, IpAddr::V6(REMOTE6), 7).unwrap();
    assert!(l.until(3000, |_| !seen.borrow().is_empty()));
    let f = seen.borrow()[0].clone();
    l.wire.borrow_mut().drop_to_peer = None;
    f
}

fn biggest_v6_frame(w: &W) -> Rc<RefCell<usize>> {
    let big = Rc::new(RefCell::new(0usize));
    let keep = big.clone();
    w.borrow_mut().drop_to_peer = Some(Box::new(move |f: &[u8]| {
        if f.get(12..14) == Some(&[0x86, 0xdd]) && f.get(20) == Some(&6) {
            let n = f.len();
            let mut b = keep.borrow_mut();
            *b = (*b).max(n);
        }
        false
    }));
    big
}

use std::cell::RefCell;
use std::rc::Rc;

/// Pushes `n` bytes through an echo connection and returns the largest v6 frame the host sent meanwhile.
fn largest_frame_of_a_transfer(l: &mut Lab) -> usize {
    let big = biggest_v6_frame(&l.wire);
    let s = l.net.tcp_open(APP, Family::V6).unwrap();
    l.net.tcp_connect(APP, s, IpAddr::V6(REMOTE6), 7).unwrap();
    l.established(s);
    let (mut sent, mut got) = (0usize, 0usize);
    let data = [0x5au8; 1900];
    let mut buf = [0u8; 2048];
    l.until(6000, |l| {
        if sent < data.len() {
            sent += l.net.tcp_send(APP, s, &data[sent..]).unwrap_or(0);
        }
        got += l.net.tcp_recv(APP, s, &mut buf).unwrap_or(0);
        got >= data.len()
    });
    assert_eq!(got, data.len(), "the echo came back whole");
    l.net.tcp_release(APP, s).unwrap();
    let n = *big.borrow();
    n
}

#[test]
fn packet_too_big_bounds_the_segments_of_a_later_connection_and_the_udp_sends() {
    let mut control = v6_only();
    control.online();
    let normal = largest_frame_of_a_transfer(&mut control);
    assert!(normal > 14 + 1400, "the control sends full segments, saw {normal}");

    let mut l = v6_only();
    l.online();
    let orig = some_frame_to_remote6(&mut l);
    l.wire.borrow_mut().to_host.push_back(too_big_v6(&orig, 1280));
    l.run(50);
    let biggest = largest_frame_of_a_transfer(&mut l);
    assert!(biggest <= 14 + 1280, "a frame of {biggest} bytes does not fit a path MTU of 1280");
    // UDP: 40 + 8 + payload must fit
    let u = l.net.udp_open(APP, Family::V6).unwrap();
    let dst = IpAddr::V6(REMOTE6);
    assert_eq!(l.net.udp_send_to(APP, u, dst, 7, &[0u8; 1233]), Err(Error::Invalid));
    assert_eq!(l.net.udp_send_to(APP, u, dst, 7, &[0u8; 1200]), Ok(()));
    // another destination is not limited
    let v = l.net.udp_open(APP, Family::V6).unwrap();
    assert_eq!(l.net.udp_send_to(APP, v, IpAddr::V6(ROUTER6), 7, &[0u8; 1300]), Ok(()));
}

#[test]
fn a_router_cannot_raise_the_value_below_the_floor_or_after_a_link_loss() {
    let mut l = v6_only();
    l.online();
    let orig = some_frame_to_remote6(&mut l);
    l.wire.borrow_mut().to_host.push_back(too_big_v6(&orig, 600));
    l.run(50);
    assert_eq!(l.net.dev.pmtu.get(&IpAddr::V6(REMOTE6), l.now), Some(1280), "raised to the v6 floor");
    l.wire.borrow_mut().to_host.push_back(too_big_v6(&orig, 1400));
    l.run(50);
    assert_eq!(l.net.dev.pmtu.get(&IpAddr::V6(REMOTE6), l.now), Some(1280), "never raised");
    l.wire.borrow_mut().up = false;
    l.run(200);
    assert_eq!(l.net.dev.pmtu.get(&IpAddr::V6(REMOTE6), l.now), None, "another network, other paths");
}

#[test]
fn fragmentation_needed_sets_the_v4_path_mtu_and_zero_is_not_believed() {
    use smoltcp::wire::Icmpv4Packet;
    let mut l = lab(PeerCfg { dns: names(), ..PeerCfg::default() }, V4Mode::Dhcp, false);
    l.online();
    let seen = eat_syns(&l.wire, false);
    let s = l.net.tcp_open(APP, Family::V4).unwrap();
    l.net.tcp_connect(APP, s, IpAddr::V4(REMOTE4), 7).unwrap();
    assert!(l.until(3000, |_| !seen.borrow().is_empty()));
    let orig = seen.borrow()[0].clone();
    for mtu in [0u16, 1400] {
        let mut f = super::unreach::unreach_v4(&orig, 4);
        f[14 + 20 + 6..14 + 20 + 8].copy_from_slice(&mtu.to_be_bytes());
        let icmp = &mut f[14 + 20..];
        icmp[2] = 0;
        icmp[3] = 0;
        Icmpv4Packet::new_unchecked(&mut icmp[..]).fill_checksum();
        l.wire.borrow_mut().to_host.push_back(f);
        l.run(50);
        let want = (mtu != 0).then_some(mtu);
        assert_eq!(l.net.dev.pmtu.get(&IpAddr::V4(REMOTE4), l.now), want, "mtu {mtu}");
    }
}

#[test]
fn a_packet_too_big_for_a_flow_we_never_had_changes_nothing() {
    let mut l = v6_only();
    l.online();
    let orig = some_frame_to_remote6(&mut l);
    // the same message about another destination and about another port of ours
    let mut other_dst = orig.clone();
    let n = other_dst.len();
    assert!(n > 14 + 40);
    other_dst[14 + 39] ^= 0x55; // the destination's last byte (inside the quoted header the builder copies)
    l.wire.borrow_mut().to_host.push_back(too_big_v6(&other_dst, 1280));
    let mut other_port = orig.clone();
    other_port[14 + 40] ^= 0x01; // our source port
    l.wire.borrow_mut().to_host.push_back(too_big_v6(&other_port, 1280));
    l.run(100);
    for last in [0x09u8 ^ 0x55, 0x09] {
        let mut a = REMOTE6.octets();
        a[15] = last;
        assert_eq!(l.net.dev.pmtu.get(&IpAddr::V6(core::net::Ipv6Addr::from(a)), l.now), None);
    }
    // while the real one is believed
    l.wire.borrow_mut().to_host.push_back(too_big_v6(&orig, 1280));
    l.run(100);
    assert_eq!(l.net.dev.pmtu.get(&IpAddr::V6(REMOTE6), l.now), Some(1280));
}
