//! The socket ABI end to end: request bytes in, the real stack behind them, reply bytes out.

use super::*;
use lichen_abi::err;
use lichen_abi::manifest::cap;
use lichen_abi::msg::{self, MSG_MAX};
use lichen_abi::svc::net::{self as wire, Phase, Reply, Request};

const NET: u32 = cap::NET;
const NET_LISTEN: u32 = cap::NET | cap::NET_LISTEN;

pub(super) struct Client {
    /// Of its connection: the same number as the pid unless a test gives it a second connection.
    pub badge: u32,
    pub pid: u32,
    caps: u32,
    txn: u32,
}

impl Client {
    pub fn new(pid: u32, caps: u32) -> Client {
        Client { badge: pid, pid, caps, txn: 0 }
    }

    /// One call through the byte boundary; the reply borrows `buf`.
    pub fn call<'b>(
        &mut self,
        l: &mut Lab,
        srv: &mut Server,
        req: &Request<'_>,
        buf: &'b mut [u8; MSG_MAX],
    ) -> Result<Reply<'b>, isize> {
        self.txn += 1;
        let mut rq = [0u8; MSG_MAX];
        let n = msg::encode(req, self.txn, &mut rq).unwrap();
        let got = srv.serve(&mut l.net, self.badge, self.pid, self.caps, &rq[..n], buf).expect("a reply");
        let (h, rep) = msg::decode::<Reply>(&buf[..got]).unwrap();
        assert_eq!((h.txn, h.op), (self.txn, req_op(req)), "a reply carries its request's txn and op");
        rep.map_err(|c| c as isize)
    }
}

fn req_op(r: &Request<'_>) -> u16 {
    msg::Payload::op(r)
}

pub(super) fn dual() -> (Lab, Server) {
    let (mut l, srv) = offline();
    l.online();
    (l, srv)
}

/// The same before the network is there.
pub(super) fn offline() -> (Lab, Server) {
    let pc = PeerCfg { rdnss: Some(REMOTE6), dns: names(), ntp: std::vec![192, 0, 2, 123], ..PeerCfg::default() };
    let mut l = lab(pc, V4Mode::Dhcp, true);
    // the lab registers two owners of its own; the server manages its own slots from empty
    l.net.release_owner(APP);
    l.net.release_owner(OTHER);
    (l, Server::new(Quota { sockets: 4, bytes: 4 * TCP_COST as u32, dns: 2 }))
}

macro_rules! rpc {
    ($c:expr, $l:expr, $s:expr, $req:expr) => {{
        let mut b = [0u8; MSG_MAX];
        $c.call(&mut $l, &mut $s, &$req, &mut b).map(|r| std::format!("{r:?}"))
    }};
}

pub(super) fn sock(c: &mut Client, l: &mut Lab, s: &mut Server, kind: wire::SockKind, family: wire::Family) -> u32 {
    let mut b = [0u8; MSG_MAX];
    match c.call(l, s, &Request::Open { kind, family }, &mut b) {
        Ok(Reply::Sock(h)) => h,
        o => panic!("{o:?}"),
    }
}

fn status(c: &mut Client, l: &mut Lab, s: &mut Server, h: u32) -> wire::SockStatus {
    let mut b = [0u8; MSG_MAX];
    match c.call(l, s, &Request::Status { sock: h }, &mut b) {
        Ok(Reply::Status(st)) => st,
        o => panic!("{o:?}"),
    }
}

#[test]
fn a_dual_stack_session_over_the_abi() {
    let (mut l, mut srv) = dual();
    let mut c = Client::new(7, NET);
    let mut b = [0u8; MSG_MAX];
    // addresses: both families, DNS from DHCP and RDNSS
    let Ok(Reply::Addrs(a)) = c.call(&mut l, &mut srv, &Request::Addrs, &mut b) else { panic!() };
    assert_eq!((a.ipv4, a.gateway4), (Some((LEASE4, 24)), Some(ROUTER4)));
    assert_eq!(a.global6, Some((v6_eui(PREFIX6), 64)));
    assert_eq!((a.dad, a.dns[0], a.dns[1]), (wire::Dad::Done, Some(IpAddr::V4(ROUTER4)), Some(IpAddr::V6(REMOTE6))));
    // a dual-stack lookup, polled until it ends
    let Ok(Reply::DnsStarted(id)) =
        c.call(&mut l, &mut srv, &Request::DnsStart { family: wire::Family::Any, host: "dual.test" }, &mut b)
    else {
        panic!()
    };
    let mut got = None;
    l.until(5000, |l| {
        let mut b = [0u8; MSG_MAX];
        if let Ok(Reply::DnsDone(list)) = c.call(l, &mut srv, &Request::DnsPoll { id }, &mut b) {
            got = Some(list);
        }
        got.is_some()
    });
    let list = got.expect("lookup");
    assert_eq!((list[0], list[1]), (Some(IpAddr::V6(REMOTE6)), Some(IpAddr::V4(REMOTE4))));
    // connect by name (IPv6 first), echo, close
    let h = sock(&mut c, &mut l, &mut srv, wire::SockKind::Tcp, wire::Family::Any);
    assert_eq!(rpc!(c, l, srv, Request::ConnectHost { sock: h, port: 7, host: "dual.test" }), Ok("Connecting".into()));
    assert!(l.until(15_000, |l| status(&mut c, l, &mut srv, h).phase == Phase::Established));
    assert_eq!(status(&mut c, &mut l, &mut srv, h).peer, Some((IpAddr::V6(REMOTE6), 7)));
    assert_eq!(rpc!(c, l, srv, Request::Send { sock: h, data: b"over the abi" }), Ok("Sent(12)".into()));
    let mut echoed = std::vec::Vec::new();
    l.until(3000, |l| {
        let mut b = [0u8; MSG_MAX];
        match c.call(l, &mut srv, &Request::Recv { sock: h, max: 64 }, &mut b) {
            Ok(Reply::Data(d)) => echoed.extend_from_slice(d),
            Err(e) => assert_eq!(e, err::EAGAIN, "nothing yet is EAGAIN, never a hang"),
            o => panic!("{o:?}"),
        }
        echoed.len() >= 12
    });
    assert_eq!(echoed, b"over the abi");
    assert_eq!(rpc!(c, l, srv, Request::Close { sock: h }), Ok("Closed".into()));
    // the peer closes too: end of stream is Data(empty)
    let mut eof = false;
    l.until(5000, |l| {
        let mut b = [0u8; MSG_MAX];
        eof = matches!(c.call(l, &mut srv, &Request::Recv { sock: h, max: 8 }, &mut b), Ok(Reply::Data(d)) if d.is_empty());
        eof
    });
    assert!(eof);
    assert_eq!(rpc!(c, l, srv, Request::Release { sock: h }), Ok("Released".into()));
    assert_eq!(l.net.owner_usage(OwnerId(0)), Some((0, 0, 0)));
}

#[test]
fn udp_over_the_abi_with_nonblocking_receive() {
    let (mut l, mut srv) = dual();
    let mut c = Client::new(7, NET);
    let h = sock(&mut c, &mut l, &mut srv, wire::SockKind::Udp, wire::Family::Any);
    let mut b = [0u8; MSG_MAX];
    assert_eq!(c.call(&mut l, &mut srv, &Request::RecvFrom { sock: h, max: 16 }, &mut b).err(), Some(err::EAGAIN));
    let to = IpAddr::V6(REMOTE6);
    assert_eq!(rpc!(c, l, srv, Request::SendTo { sock: h, addr: to, port: 7, data: b"ping" }), Ok("SentTo".into()));
    let mut from = None;
    l.until(3000, |l| {
        let mut b = [0u8; MSG_MAX];
        if let Ok(Reply::From { addr, port, data }) =
            c.call(l, &mut srv, &Request::RecvFrom { sock: h, max: 16 }, &mut b)
        {
            from = Some((addr, port, data.to_vec()));
        }
        from.is_some()
    });
    assert_eq!(from, Some((to, 7, b"ping".to_vec())));
    assert!(status(&mut c, &mut l, &mut srv, h).phase == Phase::Established);
}

#[test]
fn the_ntp_servers_the_network_offered_come_over_the_abi() {
    let (mut l, mut srv) = dual();
    let mut c = Client::new(7, 0);
    let mut b = [0u8; MSG_MAX];
    let Ok(Reply::NtpServers(n)) = c.call(&mut l, &mut srv, &Request::NtpServers, &mut b) else { panic!() };
    assert_eq!(n, [Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 123))), None, None, None]);
}

#[test]
fn every_op_is_refused_without_the_capability_and_listening_needs_its_own() {
    let (mut l, mut srv) = dual();
    let mut none = Client::new(8, 0);
    assert!(rpc!(none, l, srv, Request::Info).is_ok(), "status needs nothing");
    assert!(rpc!(none, l, srv, Request::Addrs).is_ok());
    assert!(rpc!(none, l, srv, Request::NtpServers).is_ok());
    for r in [
        Request::Open { kind: wire::SockKind::Tcp, family: wire::Family::Any },
        Request::Connect { sock: 1, addr: IpAddr::V4(REMOTE4), port: 7 },
        Request::Send { sock: 1, data: b"x" },
        Request::DnsStart { family: wire::Family::Any, host: "dual.test" },
        Request::Listen { sock: 1, port: 80 },
        Request::Bind { sock: 1, port: 0 },
    ] {
        assert_eq!(rpc!(none, l, srv, r), Err(err::EPERM), "{r:?}");
    }
    assert_eq!(srv.clients(), 0, "a refused caller takes no slot");
    let mut net = Client::new(9, NET);
    let t = sock(&mut net, &mut l, &mut srv, wire::SockKind::Tcp, wire::Family::V4);
    assert_eq!(
        rpc!(net, l, srv, Request::Listen { sock: t, port: 8080 }),
        Err(err::EPERM),
        "incoming needs NET_LISTEN"
    );
    let mut srvc = Client::new(9, NET_LISTEN);
    assert_eq!(rpc!(srvc, l, srv, Request::Listen { sock: t, port: 8080 }), Ok("Listening".into()));
}

#[test]
fn quota_stale_handles_and_isolation_between_clients() {
    let (mut l, mut srv) = dual();
    let (mut a, mut b2) = (Client::new(1, NET), Client::new(2, NET));
    let hs: std::vec::Vec<u32> =
        (0..4).map(|_| sock(&mut a, &mut l, &mut srv, wire::SockKind::Tcp, wire::Family::Any)).collect();
    assert_eq!(
        rpc!(a, l, srv, Request::Open { kind: wire::SockKind::Tcp, family: wire::Family::Any }),
        Err(err::ENOMEM)
    );
    // another client cannot use or release A's handle, and A's quota did not shrink B's
    assert_eq!(rpc!(b2, l, srv, Request::Release { sock: hs[0] }), Err(err::EBADF));
    assert_eq!(rpc!(b2, l, srv, Request::Status { sock: hs[0] }), Err(err::EBADF));
    let _own = sock(&mut b2, &mut l, &mut srv, wire::SockKind::Tcp, wire::Family::Any);
    assert_eq!(rpc!(a, l, srv, Request::Release { sock: hs[0] }), Ok("Released".into()));
    assert_eq!(rpc!(a, l, srv, Request::Status { sock: hs[0] }), Err(err::EBADF), "a released handle is dead");
    assert!(rpc!(a, l, srv, Request::Connect { sock: hs[1], addr: IpAddr::V6(REMOTE6), port: 7 }).is_ok());
}

#[test]
fn a_client_that_goes_away_leaves_nothing_behind() {
    let (mut l, mut srv) = dual();
    let mut c = Client::new(5, NET);
    let h = sock(&mut c, &mut l, &mut srv, wire::SockKind::Tcp, wire::Family::V4);
    assert_eq!(
        rpc!(c, l, srv, Request::Connect { sock: h, addr: IpAddr::V4(REMOTE4), port: 7 }),
        Ok("Connected".into())
    );
    assert!(l.until(5000, |l| status(&mut c, l, &mut srv, h).phase == Phase::Established));
    assert!(l.until(2000, |l| l.peer.established() == 1));
    srv.closed(&mut l.net, 5, 5);
    assert_eq!(srv.clients(), 0);
    assert!(l.until(3000, |l| l.peer.established() == 0), "the peer saw the reset");
    assert_eq!(l.net.owner_usage(OwnerId(0)), None);
}

#[test]
fn link_loss_is_reported_as_network_down_until_released() {
    let (mut l, mut srv) = dual();
    let mut c = Client::new(5, NET);
    let h = sock(&mut c, &mut l, &mut srv, wire::SockKind::Tcp, wire::Family::V4);
    rpc!(c, l, srv, Request::Connect { sock: h, addr: IpAddr::V4(REMOTE4), port: 7 }).unwrap();
    assert!(l.until(5000, |l| status(&mut c, l, &mut srv, h).phase == Phase::Established));
    l.wire.borrow_mut().up = false;
    l.run(100);
    let st = status(&mut c, &mut l, &mut srv, h);
    assert_eq!((st.phase, st.error), (Phase::Failed, err::ENETDOWN.unsigned_abs() as u16));
    assert_eq!(rpc!(c, l, srv, Request::Send { sock: h, data: b"x" }), Err(err::ENETDOWN));
    let Ok(Reply::Info { link_up, has_v4, .. }) = c.call(&mut l, &mut srv, &Request::Info, &mut [0u8; MSG_MAX]) else {
        panic!()
    };
    assert_eq!((link_up, has_v4), (false, false));
    assert_eq!(rpc!(c, l, srv, Request::Release { sock: h }), Ok("Released".into()));
}

#[test]
fn malformed_and_foreign_messages_get_protocol_errors_not_panics() {
    let (mut l, mut srv) = dual();
    let mut out = [0u8; MSG_MAX];
    // a header that does not parse, another service's request, and a reply sent as a request: no answer
    assert_eq!(srv.serve(&mut l.net, 1, 1, NET, &[1, 2, 3], &mut out), None);
    let mut rq = [0u8; MSG_MAX];
    let n = msg::encode(&Request::Info, 1, &mut rq).unwrap();
    rq[0] = 0xEE;
    assert_eq!(srv.serve(&mut l.net, 1, 1, NET, &rq[..n], &mut out), None);
    // a request with a body that does not decode: EPROTO; another protocol version: ENOTSUP
    let n = msg::encode(&Request::Recv { sock: 1, max: 4 }, 1, &mut rq).unwrap();
    rq[n - 1] = 0;
    let got = srv.serve(&mut l.net, 1, 1, NET, &rq[..n], &mut out).unwrap();
    assert_eq!(msg::decode::<Reply>(&out[..got]).unwrap().1.err(), Some(err::EPROTO as i32));
    let n = msg::encode(&Request::Info, 1, &mut rq).unwrap();
    rq[2] = 9;
    let got = srv.serve(&mut l.net, 1, 1, NET, &rq[..n], &mut out).unwrap();
    assert_eq!(
        msg::Header::peek(&out[..got]).unwrap().status,
        err::ENOTSUP as i32,
        "answered in the header: a decoder at our version cannot read it"
    );
    assert_eq!(srv.clients(), 0);
}

#[test]
fn errnos_and_caps_are_total() {
    for e in [
        Error::NoOwner,
        Error::Denied,
        Error::Quota,
        Error::NoSlot,
        Error::Stale,
        Error::Family,
        Error::NoRoute,
        Error::State,
        Error::WouldBlock,
        Error::Eof,
        Error::LinkLost,
        Error::Refused,
        Error::Reset,
        Error::TimedOut,
        Error::Invalid,
        Error::NoDns,
        Error::NotFound,
    ] {
        assert!(err::is_code(errno(e)), "{e:?}");
    }
    assert_eq!(caps_of(0), Caps::NONE);
    assert_eq!(caps_of(NET), Caps::CONNECT.with(Caps::UDP));
    assert_eq!(caps_of(NET_LISTEN), Caps::ALL);
    assert_eq!(caps_of(cap::NET_LISTEN), Caps::LISTEN, "listen alone does not give outgoing sockets");
}

fn open_udp(c: &mut Client, l: &mut Lab, s: &mut Server) -> Result<(), isize> {
    let mut b = [0u8; MSG_MAX];
    c.call(l, s, &Request::Open { kind: wire::SockKind::Udp, family: wire::Family::Any }, &mut b).map(|_| ())
}

#[test]
fn apps_never_get_the_last_udp_socket_and_one_app_gets_two() {
    let (mut l, mut srv) = dual();
    TimeSync::register(&mut l.net).unwrap();
    let (mut a, mut b) = (Client::new(7, NET), Client::new(8, NET));
    assert_eq!(open_udp(&mut a, &mut l, &mut srv), Ok(()));
    assert_eq!(open_udp(&mut a, &mut l, &mut srv), Ok(()));
    assert_eq!(open_udp(&mut a, &mut l, &mut srv), Err(err::ENOMEM), "a third for one app");
    assert_eq!(open_udp(&mut b, &mut l, &mut srv), Ok(()), "another app still gets one");
    assert_eq!(open_udp(&mut b, &mut l, &mut srv), Err(err::ENOMEM), "the last one is the clock's");
    assert!(l.net.udp_open(SERVICE_OWNER, Family::Any).is_ok());
}

#[test]
fn apps_together_cannot_use_up_the_lookups_the_clock_needs() {
    let (mut l, mut srv) = dual();
    TimeSync::register(&mut l.net).unwrap();
    let start = |c: &mut Client, l: &mut Lab, s: &mut Server| {
        let mut buf = [0u8; MSG_MAX];
        let req = Request::DnsStart { family: wire::Family::Any, host: "dual.test" };
        c.call(l, s, &req, &mut buf).map(|_| ())
    };
    let (mut a, mut b) = (Client::new(7, NET), Client::new(8, NET));
    // two lookups of both families at once, as before
    assert_eq!(start(&mut a, &mut l, &mut srv), Ok(()));
    assert_eq!(start(&mut a, &mut l, &mut srv), Ok(()));
    assert_eq!(start(&mut b, &mut l, &mut srv), Err(err::ENOMEM));
    assert!(l.net.dns_query(SERVICE_OWNER, "dual.test", Family::Any).is_ok());
}

#[test]
fn one_app_has_half_of_the_queries_while_another_app_is_there() {
    let (mut l, mut srv) = dual();
    let start = |c: &mut Client, l: &mut Lab, s: &mut Server, family| {
        let mut buf = [0u8; MSG_MAX];
        let req = Request::DnsStart { family, host: "dual.test" };
        c.call(l, s, &req, &mut buf).map(|_| ())
    };
    let (mut a, mut b) = (Client::new(7, NET), Client::new(8, NET));
    assert_eq!(start(&mut b, &mut l, &mut srv, wire::Family::V4), Ok(()));
    assert_eq!(start(&mut a, &mut l, &mut srv, wire::Family::Any), Ok(()));
    assert_eq!(start(&mut a, &mut l, &mut srv, wire::Family::V4), Err(err::ENOMEM));
    assert_eq!(start(&mut b, &mut l, &mut srv, wire::Family::V6), Ok(()));
}
