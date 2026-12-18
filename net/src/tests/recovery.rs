//! An address that goes away (a DHCP lease that runs out, a prefix nobody renews) takes the connections over it down
//! with `NoRoute`, leaves the other family alone, and the service comes back when the network does.

use super::*;

fn short_lived() -> Lab {
    let pc = PeerCfg { rdnss: Some(REMOTE6), dns: names(), lease_secs: 20, ra_valid_secs: 30, ..PeerCfg::default() };
    lab(pc, V4Mode::Dhcp, true)
}

#[test]
fn a_lease_that_runs_out_fails_the_v4_connections_only_and_the_next_lease_restores_service() {
    let mut l = short_lived();
    l.online();
    let s4 = l.net.tcp_open(APP, Family::V4).unwrap();
    l.net.tcp_connect(APP, s4, IpAddr::V4(REMOTE4), 7).unwrap();
    l.established(s4);
    let s6 = l.net.tcp_open(APP, Family::V6).unwrap();
    l.net.tcp_connect(APP, s6, IpAddr::V6(REMOTE6), 7).unwrap();
    l.established(s6);

    l.peer.set_dhcp(false);
    let lost = std::rc::Rc::new(std::cell::Cell::new(false));
    let late = std::rc::Rc::new(std::cell::Cell::new(0u32));
    {
        let (lost, late) = (lost.clone(), late.clone());
        l.wire.borrow_mut().drop_to_peer = Some(Box::new(move |f: &[u8]| {
            // a frame from the lost lease's address after the loss: the RST of an aborted connection
            if lost.get() && f.get(12..14) == Some(&[0x08, 0x00]) && f.get(26..30) == Some(&LEASE4.octets()[..]) {
                late.set(late.get() + 1);
            }
            false
        }));
    }
    assert!(l.until(60_000, |l| l.net.status().ipv4.is_none()), "the lease never ran out: {:?}", l.net.status());
    lost.set(true);
    l.run(200);
    assert_eq!(late.get(), 0, "nothing leaves from an address we no longer hold");
    let t = l.net.tcp_status(APP, s4).unwrap();
    assert_eq!((t.phase, t.error), (TcpPhase::Failed, Some(Error::NoRoute)));
    assert_eq!(l.net.tcp_status(APP, s6).unwrap().phase, TcpPhase::Established, "the v6 connection is not touched");
    let u = l.net.udp_open(APP, Family::V4).unwrap();
    assert_eq!(l.net.udp_send_to(APP, u, IpAddr::V4(REMOTE4), 7, b"x"), Err(Error::NoRoute));
    l.net.tcp_release(APP, s4).unwrap();
    l.net.udp_release(APP, u).unwrap();

    // the server is back: the client's own discovery (bounded retries inside smoltcp's DHCP client) finds it
    l.peer.set_dhcp(true);
    assert!(l.until(60_000, |l| l.net.status().ipv4.is_some()), "no new lease: {:?}", l.net.status());
    let again = l.net.tcp_open(APP, Family::V4).unwrap();
    l.net.tcp_connect(APP, again, IpAddr::V4(REMOTE4), 7).unwrap();
    l.established(again);
    l.echo_tcp(again);
    assert_eq!(l.net.owner_usage(APP).map(|u| u.0), Some(2));
}

#[test]
fn a_prefix_nobody_renews_fails_the_global_v6_connections_and_an_advertisement_restores_service() {
    let mut l = short_lived();
    l.online();
    let s6 = l.net.tcp_open(APP, Family::V6).unwrap();
    l.net.tcp_connect(APP, s6, IpAddr::V6(REMOTE6), 7).unwrap();
    l.established(s6);
    let listener = l.net.tcp_open(APP, Family::V6).unwrap();
    l.net.tcp_listen(APP, listener, 8080).unwrap();

    assert!(l.until(90_000, |l| l.net.status().global6.is_none()), "the prefix never expired: {:?}", l.net.status());
    let t = l.net.tcp_status(APP, s6).unwrap();
    assert_eq!((t.phase, t.error), (TcpPhase::Failed, Some(Error::NoRoute)));
    assert_eq!(l.net.tcp_status(APP, listener).unwrap().phase, TcpPhase::Listening, "a listener waits for the address");
    assert!(l.net.status().link_local.is_some(), "the link-local address stays");
    l.net.tcp_release(APP, s6).unwrap();

    l.peer.send_ra_soon();
    assert!(l.until(5_000, |l| l.net.status().global6.is_some()), "{:?}", l.net.status());
    let again = l.net.tcp_open(APP, Family::V6).unwrap();
    l.net.tcp_connect(APP, again, IpAddr::V6(REMOTE6), 7).unwrap();
    l.established(again);
    l.echo_tcp(again);
}

#[test]
fn a_killed_app_leaves_nothing_behind_even_after_its_address_went_away() {
    let mut l = short_lived();
    l.online();
    let s4 = l.net.tcp_open(APP, Family::V4).unwrap();
    l.net.tcp_connect(APP, s4, IpAddr::V4(REMOTE4), 7).unwrap();
    l.established(s4);
    let _u = l.net.udp_open(APP, Family::Any).unwrap();
    l.peer.set_dhcp(false);
    assert!(l.until(60_000, |l| l.net.status().ipv4.is_none()));
    l.net.release_owner(APP);
    assert_eq!(l.net.owner_usage(APP), None);
    l.net.register_owner(APP, Caps::ALL, QUOTA).unwrap();
    assert_eq!(l.net.owner_usage(APP), Some((0, 0, 0)));
}
