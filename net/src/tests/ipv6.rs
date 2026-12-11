use super::*;

fn v6_lab() -> Lab {
    let pc = PeerCfg { v4: false, dhcp: false, rdnss: Some(REMOTE6), dns: names(), ..PeerCfg::default() };
    lab(pc, V4Mode::Off, true)
}

#[test]
fn link_local_dad_slaac_and_rdnss() {
    let mut l = v6_lab();
    l.online();
    let s = l.net.status();
    assert_eq!(s.dad, Dad::Done);
    assert_eq!(s.link_local, Some(crate::ra::link_local(HOST_MAC)));
    assert_eq!(s.global6, Some((v6_eui(PREFIX6), 64)));
    assert_eq!(s.ipv4, None);
    assert_eq!(s.dns.get(0), Some(IpAddr::V6(REMOTE6)));
    assert_eq!(l.peer.dad_probes_seen, 1);
    assert!(l.peer.rs_seen >= 1);
}

#[test]
fn aaaa_tcp_echo_and_udp_over_v6_without_ipv4() {
    let mut l = v6_lab();
    l.online();
    match l.lookup("v6.test", Family::V6) {
        DnsState::Done(a) => assert_eq!(a.get(0), Some(IpAddr::V6(REMOTE6))),
        o => panic!("{o:?}"),
    }
    // REMOTE6 is off-link: the SLAAC default route via the router's link-local address carries it.
    let s = l.net.tcp_open(APP, Family::V6).unwrap();
    l.net.tcp_connect(APP, s, IpAddr::V6(REMOTE6), 7).unwrap();
    l.established(s);
    l.echo_tcp(s);
    l.echo_udp(IpAddr::V6(REMOTE6));
    // IPv4 is not available: refused, not hung.
    let t = l.net.tcp_open(APP, Family::V4).unwrap();
    assert_eq!(l.net.tcp_connect(APP, t, IpAddr::V4(REMOTE4), 7), Err(Error::NoRoute));
}

#[test]
fn link_local_destination_works_with_scope() {
    let mut l = v6_lab();
    l.online();
    assert_eq!(l.net.status().scope_id, LINK_SCOPE);
    l.echo_udp(IpAddr::V6(peer_ll()));
}

#[test]
fn duplicate_link_local_address_switches_ipv6_off() {
    let pc = PeerCfg { dad_conflict: true, dns: names(), ..PeerCfg::default() };
    let mut l = lab(pc, V4Mode::Dhcp, true);
    l.online();
    let s = l.net.status();
    assert_eq!(s.dad, Dad::Failed);
    assert_eq!((s.link_local, s.global6), (None, None));
    assert_eq!(s.ipv4, Some((LEASE4, 24)));
    let t = l.net.tcp_open(APP, Family::V6).unwrap();
    assert_eq!(l.net.tcp_connect(APP, t, IpAddr::V6(REMOTE6), 7), Err(Error::NoRoute));
}

#[test]
fn rdnss_withdrawn_by_lifetime_zero_and_expiry() {
    let pc =
        PeerCfg { v4: false, dhcp: false, rdnss: Some(REMOTE6), rdnss_life: 2, dns: names(), ..PeerCfg::default() };
    let mut l = lab(pc, V4Mode::Off, true);
    l.online();
    assert_eq!(l.net.status().dns.len(), 1);
    // No unsolicited RA is sent: after 2 s the server expires.
    l.run(3000);
    assert!(l.net.status().dns.is_empty());
}
