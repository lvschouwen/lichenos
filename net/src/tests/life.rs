use super::*;

fn dual() -> Lab {
    let pc = PeerCfg { rdnss: Some(REMOTE6), dns: names(), ..PeerCfg::default() };
    lab(pc, V4Mode::Dhcp, true)
}

#[test]
fn quotas_and_capabilities_are_enforced() {
    let mut l = dual();
    l.online();
    let tight = OwnerId(2);
    l.net
        .register_owner(tight, Caps::CONNECT.with(Caps::UDP), Quota { sockets: 2, bytes: 2 * TCP_COST as u32, dns: 1 })
        .unwrap();
    let a = l.net.tcp_open(tight, Family::Any).unwrap();
    assert!(l.net.tcp_open(tight, Family::Any).is_ok());
    assert_eq!(l.net.tcp_open(tight, Family::Any), Err(Error::Quota));
    assert_eq!(l.net.udp_open(tight, Family::Any), Err(Error::Quota));
    l.net.tcp_release(tight, a).unwrap();
    assert!(l.net.udp_open(tight, Family::Any).is_ok());
    assert_eq!(l.net.owner_usage(tight), Some((2, (TCP_COST + 2 * UDP_BUF) as u32, 0)));
    // lookups: one at a time
    let d = l.net.dns_query(tight, "dual.test", Family::Any).unwrap();
    assert_eq!(l.net.dns_query(tight, "v4.test", Family::Any), Err(Error::Quota));
    l.net.dns_cancel(tight, d).unwrap();
    // capabilities
    let none = OwnerId(3);
    l.net.register_owner(none, Caps::NONE, QUOTA).unwrap();
    assert_eq!(l.net.tcp_open(none, Family::Any), Err(Error::Denied));
    assert_eq!(l.net.udp_open(none, Family::Any), Err(Error::Denied));
    assert_eq!(l.net.dns_query(none, "dual.test", Family::Any), Err(Error::Denied));
    assert_eq!(l.net.tcp_open(OwnerId(5), Family::Any), Err(Error::NoOwner));
}

#[test]
fn byte_quota_refuses_before_the_socket_count() {
    let mut l = dual();
    l.online();
    let o = OwnerId(2);
    l.net.register_owner(o, Caps::ALL, Quota { sockets: 8, bytes: (TCP_COST + TCP_COST / 2) as u32, dns: 1 }).unwrap();
    assert!(l.net.tcp_open(o, Family::Any).is_ok());
    assert_eq!(l.net.tcp_open(o, Family::Any), Err(Error::Quota));
}

#[test]
fn owner_kill_resets_connections_and_frees_everything() {
    let mut l = dual();
    l.online();
    let s = l.net.tcp_open(APP, Family::V4).unwrap();
    l.net.tcp_connect(APP, s, IpAddr::V4(REMOTE4), 7).unwrap();
    l.established(s);
    let u = l.net.udp_open(APP, Family::Any).unwrap();
    let d = l.net.dns_query(APP, "dual.test", Family::Any).unwrap();
    assert!(l.until(2000, |l| l.peer.established() == 1));
    l.net.release_owner(APP);
    assert_eq!(l.net.owner_usage(APP), None);
    assert!(l.until(3000, |l| l.peer.established() == 0), "the peer never saw the reset");
    // A new owner with the same id gets fresh handles; the dead ones stay dead.
    l.net.register_owner(APP, Caps::ALL, QUOTA).unwrap();
    assert_eq!(l.net.owner_usage(APP), Some((0, 0, 0)));
    assert_eq!(l.net.tcp_status(APP, s), Err(Error::Stale));
    assert_eq!(l.net.udp_release(APP, u), Err(Error::Stale));
    assert_eq!(l.net.dns_poll(APP, d), Err(Error::Stale));
    let again = l.net.tcp_open(APP, Family::V4).unwrap();
    assert_eq!(again.to_raw() & 0xff00, s.to_raw() & 0xff00, "same slot reused");
    assert_ne!(again, s);
    assert_eq!(l.net.tcp_send(APP, s, b"x"), Err(Error::Stale));
    // Another owner cannot use a handle that is not its own.
    assert_eq!(l.net.tcp_status(OTHER, again), Err(Error::Stale));
}

#[test]
fn link_loss_aborts_sockets_and_reconnect_restores_service() {
    let mut l = dual();
    l.online();
    let s = l.net.tcp_open(APP, Family::V4).unwrap();
    l.net.tcp_connect(APP, s, IpAddr::V4(REMOTE4), 7).unwrap();
    l.established(s);
    let u = l.net.udp_open(APP, Family::Any).unwrap();
    l.net.udp_bind(APP, u, 9000).unwrap();
    let idle = l.net.tcp_open(APP, Family::Any).unwrap();

    {
        let mut w = l.wire.borrow_mut();
        w.up = false;
        w.to_host.clear();
        w.to_peer.clear();
    }
    l.run(200);
    let st = l.net.status();
    assert_eq!((st.link_up, st.ipv4, st.global6, st.link_local), (false, None, None, None));
    assert!(st.dns.is_empty());
    let t = l.net.tcp_status(APP, s).unwrap();
    assert_eq!((t.phase, t.error), (TcpPhase::Failed, Some(Error::LinkLost)));
    assert_eq!(l.net.tcp_send(APP, s, b"x"), Err(Error::LinkLost));
    assert_eq!(l.net.udp_send_to(APP, u, IpAddr::V4(ROUTER4), 7, b"x"), Err(Error::LinkLost));
    assert_eq!(l.net.dns_query(APP, "dual.test", Family::Any), Err(Error::NoRoute));
    assert_eq!(l.net.tcp_status(APP, idle).unwrap().phase, TcpPhase::Idle);
    assert_eq!(l.net.link_losses, 1);
    l.net.tcp_release(APP, s).unwrap();

    l.wire.borrow_mut().up = true;
    l.online();
    l.run(500);
    assert_eq!(l.net.status().ipv4, Some((LEASE4, 24)));
    assert_eq!(l.net.status().global6, Some((v6_eui(PREFIX6), 64)));
    // The idle socket and the UDP socket (after a rebind) work again; the aborted one was released.
    l.net.udp_bind(APP, u, 9000).unwrap();
    l.echo_udp(IpAddr::V4(ROUTER4));
    l.net.tcp_connect(APP, idle, IpAddr::V4(REMOTE4), 7).unwrap();
    l.established(idle);
    l.echo_tcp(idle);
    assert_eq!(l.net.owner_usage(APP).map(|u| u.0), Some(2));
}
