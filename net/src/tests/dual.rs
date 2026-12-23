use super::*;

fn dual() -> Lab {
    let pc = PeerCfg { rdnss: Some(REMOTE6), dns: names(), ..PeerCfg::default() };
    lab(pc, V4Mode::Dhcp, true)
}

#[test]
fn both_families_configured_and_dns_from_both_sources() {
    let mut l = dual();
    l.online();
    l.run(500);
    let s = l.net.status();
    assert_eq!(s.ipv4, Some((LEASE4, 24)));
    assert_eq!(s.global6, Some((v6_eui(PREFIX6), 64)));
    assert_eq!(s.dns.get(0), Some(IpAddr::V4(ROUTER4)));
    assert_eq!(s.dns.get(1), Some(IpAddr::V6(REMOTE6)));
}

#[test]
fn dual_lookup_returns_v6_first_and_connect_prefers_v6() {
    let mut l = dual();
    l.online();
    match l.lookup("dual.test", Family::Any) {
        DnsState::Done(a) => assert_eq!((a.get(0), a.get(1)), (Some(IpAddr::V6(REMOTE6)), Some(IpAddr::V4(REMOTE4)))),
        o => panic!("{o:?}"),
    }
    let s = l.net.tcp_open(APP, Family::Any).unwrap();
    l.net.tcp_connect_host(APP, s, "dual.test", 7).unwrap();
    l.established(s);
    assert_eq!(l.net.tcp_status(APP, s).unwrap().peer, Some((IpAddr::V6(REMOTE6), 7)));
    l.echo_tcp(s);
}

fn drop_v6_syn(w: &W) {
    w.borrow_mut().drop_to_peer = Some(Box::new(|f: &[u8]| {
        let v6_tcp = f.get(12..14) == Some(&[0x86, 0xdd]) && f.get(20) == Some(&6);
        v6_tcp && f.get(14 + 40 + 13).is_some_and(|fl| fl & 0x12 == 0x02)
    }));
}

#[test]
fn blackholed_v6_falls_back_to_v4_within_the_bound() {
    let mut l = dual();
    l.online();
    drop_v6_syn(&l.wire);
    let s = l.net.tcp_open(APP, Family::Any).unwrap();
    let t0 = l.now;
    l.net.tcp_connect_host(APP, s, "dual.test", 7).unwrap();
    l.established(s);
    assert_eq!(l.net.tcp_status(APP, s).unwrap().peer, Some((IpAddr::V4(REMOTE4), 7)));
    let took = l.now - t0;
    assert!((l.net.cfg.attempt_ms..l.net.cfg.attempt_ms + 1500).contains(&took), "took {took} ms");
    l.echo_tcp(s);
}

#[test]
fn nothing_answering_times_out_at_the_overall_bound() {
    let mut l = dual();
    l.online();
    l.wire.borrow_mut().drop_to_peer = Some(Box::new(|f: &[u8]| {
        f.get(12..14) != Some(&[0x86, 0xdd]) && f.get(12..14) != Some(&[0x08, 0x06]) && f.get(23) == Some(&6)
            || (f.get(12..14) == Some(&[0x86, 0xdd]) && f.get(20) == Some(&6))
    }));
    let s = l.net.tcp_open(APP, Family::Any).unwrap();
    let t0 = l.now;
    l.net.tcp_connect_host(APP, s, "dual.test", 7).unwrap();
    assert!(l.until(20_000, |l| l.net.tcp_status(APP, s).unwrap().phase == TcpPhase::Failed));
    assert_eq!(l.net.tcp_status(APP, s).unwrap().error, Some(Error::TimedOut));
    let took = l.now - t0;
    assert!(took >= l.net.cfg.connect_timeout_ms - 100 && took <= l.net.cfg.connect_timeout_ms + 300, "{took}");
}

#[test]
fn cancel_while_resolving_returns_the_lookup_and_the_socket() {
    let mut l = dual();
    l.online();
    let s = l.net.tcp_open(APP, Family::Any).unwrap();
    l.net.tcp_connect_host(APP, s, "dual.test", 7).unwrap();
    assert_eq!(l.net.owner_usage(APP), Some((1, 2 * TCP_BUF as u32, 1)));
    l.net.tcp_cancel(APP, s).unwrap();
    assert_eq!(l.net.owner_usage(APP).map(|u| u.2), Some(0));
    assert_eq!(l.net.tcp_status(APP, s).unwrap().phase, TcpPhase::Idle);
    l.net.tcp_connect_host(APP, s, "dual.test", 7).unwrap();
    l.established(s);
}

/// #965: the lookup's slot is free once the name is resolved, and the next lookup is anyone's.
#[test]
fn ending_a_connect_leaves_another_apps_lookup_alone() {
    let ends: [fn(&mut Lab, Sock); 2] =
        [|l, s| l.net.tcp_cancel(APP, s).unwrap(), |l, s| l.net.tcp_release(APP, s).unwrap()];
    for (n, end) in ends.into_iter().enumerate() {
        let mut l = lab(PeerCfg { dns: names(), ..PeerCfg::default() }, V4Mode::Dhcp, true);
        l.online();
        let s = l.net.tcp_open(APP, Family::Any).unwrap();
        l.net.tcp_connect_host(APP, s, "dual.test", 7).unwrap();
        assert!(l.until(5000, |l| l.net.owner_usage(APP).unwrap().2 == 0), "resolved");
        let id = l.net.dns_query(OTHER, "v4.test", Family::V4).unwrap();
        end(&mut l, s);
        let mut got = Ok(DnsState::Pending);
        l.until(5000, |l| {
            got = l.net.dns_poll(OTHER, id);
            got != Ok(DnsState::Pending)
        });
        assert!(matches!(got, Ok(DnsState::Done(a)) if a.get(0) == Some(IpAddr::V4(REMOTE4))), "{n}: {got:?}");
    }
}

/// #965: the newer lookup may be the same app's, and then only the slot's generation tells the two apart.
#[test]
fn ending_a_connect_leaves_the_same_apps_newer_lookup_alone() {
    let ends: [fn(&mut Lab, Sock); 2] =
        [|l, s| l.net.tcp_cancel(APP, s).unwrap(), |l, s| l.net.tcp_release(APP, s).unwrap()];
    for (n, end) in ends.into_iter().enumerate() {
        let mut l = lab(PeerCfg { dns: names(), ..PeerCfg::default() }, V4Mode::Dhcp, true);
        l.online();
        let s = l.net.tcp_open(APP, Family::Any).unwrap();
        l.net.tcp_connect_host(APP, s, "dual.test", 7).unwrap();
        assert!(l.until(5000, |l| l.net.owner_usage(APP).unwrap().2 == 0), "resolved");
        let id = l.net.dns_query(APP, "v4.test", Family::V4).unwrap();
        end(&mut l, s);
        let mut got = Ok(DnsState::Pending);
        l.until(5000, |l| {
            got = l.net.dns_poll(APP, id);
            got != Ok(DnsState::Pending)
        });
        assert!(matches!(got, Ok(DnsState::Done(a)) if a.get(0) == Some(IpAddr::V4(REMOTE4))), "{n}: {got:?}");
    }
}
