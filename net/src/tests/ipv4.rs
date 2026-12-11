use super::*;

fn v4_lab() -> Lab {
    let pc = PeerCfg { v6: false, dns: names(), ..PeerCfg::default() };
    lab(pc, V4Mode::Dhcp, false)
}

#[test]
fn dhcp_lease_route_and_dns() {
    let mut l = v4_lab();
    l.online();
    let s = l.net.status();
    assert_eq!(s.ipv4, Some((LEASE4, 24)));
    assert_eq!(s.gateway4, Some(ROUTER4));
    assert_eq!(s.dns.get(0), Some(IpAddr::V4(ROUTER4)));
    assert_eq!((s.link_local, s.global6, s.dad), (None, None, Dad::Off));
    assert_eq!(l.peer.dad_probes_seen, 0);
}

fn ntp_lab(ntp: &[u8]) -> Lab {
    let pc = PeerCfg { v6: false, dns: names(), ntp: ntp.to_vec(), ..PeerCfg::default() };
    lab(pc, V4Mode::Dhcp, false)
}

#[test]
fn dhcp_ntp_servers_are_reported_and_dropped_with_the_lease() {
    let mut l = ntp_lab(&[192, 0, 2, 123, 192, 0, 2, 124]);
    l.online();
    let s = l.net.status();
    assert_eq!(s.ntp.get(0), Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 123))));
    assert_eq!(s.ntp.get(1), Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 124))));
    assert_eq!(s.ntp.len(), 2);
    // a network that offers none says none
    let mut none = v4_lab();
    none.online();
    assert!(none.net.status().ntp.is_empty());
}

#[test]
fn unusable_ntp_options_are_ignored() {
    // not a multiple of four, and addresses nobody can serve time from
    let mut l = ntp_lab(&[192, 0, 2, 9, 1, 2, 3]);
    l.online();
    assert_eq!(l.net.status().ntp.len(), 1, "the whole quads before the stray bytes");
    for bad in [[0u8, 0, 0, 0], [127, 0, 0, 1], [224, 0, 0, 1], [255, 255, 255, 255]] {
        let mut l = ntp_lab(&bad);
        l.online();
        assert!(l.net.status().ntp.is_empty(), "{bad:?}");
    }
}

#[test]
fn dns_a_tcp_echo_and_udp_over_v4() {
    let mut l = v4_lab();
    l.online();
    match l.lookup("v4.test", Family::V4) {
        DnsState::Done(a) => assert_eq!(a.get(0), Some(IpAddr::V4(REMOTE4))),
        o => panic!("{o:?}"),
    }
    assert_eq!(l.lookup("nope.test", Family::V4), DnsState::Failed(Error::NotFound));
    // REMOTE4 is off-link: the default route through the DHCP router carries it.
    let s = l.net.tcp_open(APP, Family::V4).unwrap();
    l.net.tcp_connect(APP, s, IpAddr::V4(REMOTE4), 7).unwrap();
    l.established(s);
    l.echo_tcp(s);
    l.net.tcp_release(APP, s).unwrap();
    l.echo_udp(IpAddr::V4(ROUTER4));
}

#[test]
fn connect_by_name_and_family_rules() {
    let mut l = v4_lab();
    l.online();
    let s = l.net.tcp_open(APP, Family::V4).unwrap();
    assert_eq!(l.net.tcp_connect(APP, s, IpAddr::V6(REMOTE6), 7), Err(Error::Family));
    l.net.tcp_connect_host(APP, s, "dual.test", 7).unwrap();
    l.established(s);
    assert_eq!(l.net.tcp_status(APP, s).unwrap().peer, Some((IpAddr::V4(REMOTE4), 7)));
    l.echo_tcp(s);
    let v6 = l.net.tcp_open(APP, Family::V6).unwrap();
    l.net.tcp_connect_host(APP, v6, "v4.test", 7).unwrap();
    assert!(l.until(5000, |l| l.net.tcp_status(APP, v6).unwrap().phase == TcpPhase::Failed));
    assert_eq!(l.net.tcp_status(APP, v6).unwrap().error, Some(Error::NotFound));
}

#[test]
fn static_address_without_dhcp() {
    let pc = PeerCfg { v6: false, dhcp: false, dns: names(), ..PeerCfg::default() };
    let v4 = V4Mode::Static { addr: LEASE4, prefix: 24, gateway: Some(ROUTER4), dns: Some(ROUTER4) };
    let mut l = lab(pc, v4, false);
    l.online();
    assert_eq!(l.net.status().ipv4, Some((LEASE4, 24)));
    let s = l.net.tcp_open(APP, Family::Any).unwrap();
    l.net.tcp_connect_host(APP, s, "v4.test", 7).unwrap();
    l.established(s);
    l.echo_tcp(s);
}

#[test]
fn incoming_connection_needs_the_capability() {
    let mut l = v4_lab();
    l.online();
    let denied = OwnerId(2);
    l.net.register_owner(denied, Caps::CONNECT.with(Caps::UDP), QUOTA).unwrap();
    let t = l.net.tcp_open(denied, Family::V4).unwrap();
    assert_eq!(l.net.tcp_listen(denied, t, 8080), Err(Error::Denied));
    let u = l.net.udp_open(denied, Family::V4).unwrap();
    assert_eq!(l.net.udp_bind(denied, u, 9000), Err(Error::Denied));
    assert_eq!(l.net.udp_bind(denied, u, 0), Ok(()));

    let s = l.net.tcp_open(APP, Family::V4).unwrap();
    l.net.tcp_listen(APP, s, 8080).unwrap();
    let c = l.peer.connect_to_host(IpAddr::V4(LEASE4).into(), 8080, 5555);
    assert!(l.until(5000, |l| l.net.tcp_status(APP, s).unwrap().phase == TcpPhase::Established));
    l.peer.client(c).send_slice(b"incoming").unwrap();
    let mut buf = [0u8; 16];
    let mut n = 0;
    l.until(2000, |l| {
        n += l.net.tcp_recv(APP, s, &mut buf[n..]).unwrap_or(0);
        n >= 8
    });
    assert_eq!(&buf[..n], b"incoming");
}
