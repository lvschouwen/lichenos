//! What raises a client's bit (#766): each cause once, the right client only, and nothing it was told already.

use std::vec::Vec;

use super::server::{dual, offline, sock, Client};
use super::*;
use crate::server::CONNS;
use lichen_abi::err;
use lichen_abi::manifest::cap;
use lichen_abi::msg::MSG_MAX;
use lichen_abi::svc::net::{self as wire, Phase, Reply, Request};
use proptest::prelude::*;

const TCP: wire::SockKind = wire::SockKind::Tcp;
const UDP: wire::SockKind = wire::SockKind::Udp;
const V4: IpAddr = IpAddr::V4(REMOTE4);

/// The kernel's half (`kcore::ipc`): one signal until the client's next call, and what comes in between goes out after it.
#[derive(Default)]
struct Router {
    /// Signalled, and no call since.
    out: Vec<u32>,
    kept: Vec<u32>,
    /// The badges in the order their bit was raised.
    raised: Vec<u32>,
}

impl Router {
    fn signal(&mut self, b: u32) {
        let to = if self.out.contains(&b) { &mut self.kept } else { &mut self.raised };
        to.push(b);
        self.out.push(b);
    }
    fn call(&mut self, b: u32) {
        self.out.retain(|o| *o != b);
        if self.kept.contains(&b) {
            self.kept.retain(|o| *o != b);
            self.signal(b);
        }
    }
}

/// The service's loop: poll, then the signals.
struct Loop {
    l: Lab,
    srv: Server,
    router: Router,
    /// What the kernel answers to EP_SIGNAL; other than 0 `asked` counts the tries and nothing is raised.
    kernel: isize,
    asked: usize,
}

impl Loop {
    fn new() -> Loop {
        Loop::with(dual())
    }
    fn with((l, srv): (Lab, Server)) -> Loop {
        Loop { l, srv, router: Router::default(), kernel: 0, asked: 0 }
    }
    fn round(&mut self) {
        self.l.run(5);
        let (router, kernel, asked) = (&mut self.router, self.kernel, &mut self.asked);
        self.srv.signal(&mut self.l.net, |b| {
            if kernel == 0 {
                router.signal(b);
            } else {
                *asked += 1;
            }
            kernel
        });
    }
    /// The badges signalled in `ms`.
    fn run(&mut self, ms: u64) -> Vec<u32> {
        (0..ms / 5).for_each(|_| self.round());
        std::mem::take(&mut self.router.raised)
    }
    fn call<'b>(&mut self, c: &mut Client, r: &Request<'_>, b: &'b mut [u8; MSG_MAX]) -> Result<Reply<'b>, isize> {
        self.router.call(c.badge);
        c.call(&mut self.l, &mut self.srv, r, b)
    }
    fn ask(&mut self, c: &mut Client, r: Request<'_>) -> Result<std::string::String, isize> {
        let mut b = [0u8; MSG_MAX];
        self.call(c, &r, &mut b).map(|r| std::format!("{r:?}"))
    }
    fn open(&mut self, c: &mut Client, kind: wire::SockKind) -> u32 {
        sock(c, &mut self.l, &mut self.srv, kind, wire::Family::V4)
    }
    fn phase(&mut self, c: &mut Client, sock: u32) -> Phase {
        match self.call(c, &Request::Status { sock }, &mut [0u8; MSG_MAX]) {
            Ok(Reply::Status(s)) => s.phase,
            o => panic!("{o:?}"),
        }
    }
    /// A connected socket whose owner knows that it is.
    fn connected(&mut self, c: &mut Client) -> u32 {
        let h = self.open(c, TCP);
        self.ask(c, Request::Connect { sock: h, addr: V4, port: 7 }).unwrap();
        assert_eq!(self.run(1000), [c.badge], "the connect ended");
        assert_eq!(self.phase(c, h), Phase::Established);
        h
    }
    /// A connection that came in on `port`, which its owner knows of: the socket and the peer's end.
    fn accepted(&mut self, c: &mut Client, port: u16) -> (u32, smoltcp::iface::SocketHandle) {
        let h = self.open(c, TCP);
        self.ask(c, Request::Listen { sock: h, port }).unwrap();
        let p = self.l.peer.connect_to_host(IpAddr::V4(LEASE4).into(), port, port);
        assert_eq!(self.run(1000), [c.badge]);
        assert_eq!(self.phase(c, h), Phase::Established);
        (h, p)
    }
    fn read(&mut self, c: &mut Client, sock: u32) -> Result<std::string::String, isize> {
        self.ask(c, Request::Recv { sock, max: wire::DATA_MAX as u8 })
    }
    fn frames(&self) -> usize {
        self.l.wire.borrow().sent_by_host
    }
}

fn client(n: u32) -> Client {
    Client::new(n, cap::NET | cap::NET_LISTEN)
}

#[test]
fn a_connect_that_ends_and_data_that_comes_are_one_signal_each() {
    let (mut s, mut c) = (Loop::new(), client(7));
    s.ask(&mut c, Request::Info).unwrap();
    assert_eq!(s.run(1000), [], "nothing happened");
    let h = s.connected(&mut c);
    assert_eq!(s.run(1000), [], "an idle connection is quiet");
    s.ask(&mut c, Request::Send { sock: h, data: b"hello" }).unwrap();
    assert_eq!(s.run(1000), [7], "the echo came; that the send went out is no news to who was not short of room");
    assert_eq!(s.ask(&mut c, Request::Recv { sock: h, max: 64 }), Ok(std::format!("Data({:?})", b"hello")));
    // no EAGAIN was read: the next data is news all the same
    s.ask(&mut c, Request::Send { sock: h, data: b"again" }).unwrap();
    assert_eq!(s.run(1000), [7]);
    s.ask(&mut c, Request::Release { sock: h }).unwrap();
    assert_eq!(s.run(1000), [], "what a client does itself it knows");
}

#[test]
fn a_refused_connect_and_one_by_an_unknown_name_are_one_signal() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let h = s.open(&mut c, TCP);
    s.ask(&mut c, Request::Connect { sock: h, addr: V4, port: 9 }).unwrap();
    assert_eq!(s.run(2000), [7]);
    assert_eq!(s.phase(&mut c, h), Phase::Failed);
    let h = s.open(&mut c, TCP);
    s.ask(&mut c, Request::ConnectHost { sock: h, port: 7, host: "nobody.test" }).unwrap();
    assert_eq!(s.run(20_000), [7], "the lookup inside is not told apart");
    assert_eq!(s.phase(&mut c, h), Phase::Failed);
}

#[test]
fn a_finished_lookup_is_one_signal_found_or_not() {
    let (mut s, mut c) = (Loop::new(), client(7));
    for (host, found) in [("dual.test", true), ("nobody.test", false)] {
        let Ok(r) = s.ask(&mut c, Request::DnsStart { family: wire::Family::Any, host }) else { panic!() };
        let id: u16 = r.trim_start_matches("DnsStarted(").trim_end_matches(')').parse().unwrap();
        assert_eq!(s.run(20_000), [7], "{host}");
        let r = s.ask(&mut c, Request::DnsPoll { id });
        assert_eq!(r.is_ok_and(|r| r.starts_with("DnsDone")), found);
        assert_eq!(s.run(1000), []);
    }
}

#[test]
fn a_datagram_and_an_error_about_one_are_a_signal_each() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let u = s.open(&mut c, UDP);
    s.ask(&mut c, Request::SendTo { sock: u, addr: V4, port: 7, data: b"ping" }).unwrap();
    assert_eq!(s.run(1000), [7]);
    assert!(s.ask(&mut c, Request::RecvFrom { sock: u, max: 16 }).is_ok());
    assert_eq!(s.run(1000), []);
    // nobody has this port: the peer says so
    s.ask(&mut c, Request::SendTo { sock: u, addr: V4, port: 9, data: b"ping" }).unwrap();
    assert_eq!(s.run(1000), [7]);
    assert_eq!(s.ask(&mut c, Request::RecvFrom { sock: u, max: 16 }), Err(err::ECONNREFUSED));
    assert_eq!(s.run(1000), []);
}

#[test]
fn room_to_send_again_is_told_to_who_ran_out_of_it() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let h = s.connected(&mut c);
    // nothing reaches the peer, so nothing is acknowledged and the buffer fills up
    s.l.wire.borrow_mut().drop_to_peer = Some(Box::new(|_| true));
    while s.ask(&mut c, Request::Send { sock: h, data: &[1; wire::DATA_MAX] }).is_ok() {}
    assert_eq!(s.ask(&mut c, Request::Send { sock: h, data: b"x" }), Err(err::EAGAIN));
    assert_eq!(s.run(300), [], "still full");
    s.l.wire.borrow_mut().drop_to_peer = None;
    assert!(s.l.until(10_000, |l| l.net.tcp_sock(0).send_queue() == 0));
    // the echo of it all is there too: one signal for both
    assert_eq!(s.run(1000), [7]);
    assert!(s.ask(&mut c, Request::Send { sock: h, data: b"x" }).is_ok());
}

/// A send that fits does not take back that an earlier one found no room. The peer says nothing, so room is all the news.
#[test]
fn a_send_that_fits_leaves_the_news_of_room_to_come() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let (h, _) = s.accepted(&mut c, 8080);
    s.l.wire.borrow_mut().drop_to_peer = Some(Box::new(|_| true));
    while s.ask(&mut c, Request::Send { sock: h, data: &[1; wire::DATA_MAX] }).is_ok() {}
    assert!(s.ask(&mut c, Request::Send { sock: h, data: b"" }).is_ok());
    s.l.wire.borrow_mut().drop_to_peer = None;
    assert_eq!(s.run(10_000), [7]);
}

/// Four datagrams wait while the neighbour is not known; the fifth finds no room, and is told when they went. The peer hears
/// them on this port and says nothing.
#[test]
fn room_for_a_datagram_is_told_too() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let u = s.open(&mut c, UDP);
    let send = Request::SendTo { sock: u, addr: V4, port: 123, data: b"ping" };
    for _ in 0..UDP_PKTS {
        s.ask(&mut c, send).unwrap();
    }
    assert_eq!(s.ask(&mut c, send), Err(err::EAGAIN));
    assert_eq!(s.run(2000), [7]);
    assert!(s.ask(&mut c, send).is_ok());
    assert_eq!(s.run(2000), [], "that one had room");
}

#[test]
fn an_incoming_connection_and_its_end_are_a_signal_each() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let h = s.open(&mut c, TCP);
    s.ask(&mut c, Request::Listen { sock: h, port: 8080 }).unwrap();
    assert_eq!(s.run(500), []);
    let p = s.l.peer.connect_to_host(IpAddr::V4(LEASE4).into(), 8080, 5555);
    assert_eq!(s.run(1000), [7]);
    assert_eq!(s.phase(&mut c, h), Phase::Established);
    s.l.peer.client(p).send_slice(b"last words").unwrap();
    s.l.peer.client(p).close();
    assert_eq!(s.run(1000), [7]);
    assert!(s.ask(&mut c, Request::Recv { sock: h, max: 64 }).unwrap().starts_with("Data(["));
    assert_eq!(s.ask(&mut c, Request::Recv { sock: h, max: 64 }), Ok("Data([])".into()), "the end of the stream");
    assert_eq!(s.run(1000), []);
}

/// Data the client has not read hides no later end of the stream.
#[test]
fn a_peer_that_closes_after_its_data_was_told_is_told_as_well() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let h = s.open(&mut c, TCP);
    s.ask(&mut c, Request::Listen { sock: h, port: 8080 }).unwrap();
    let p = s.l.peer.connect_to_host(IpAddr::V4(LEASE4).into(), 8080, 5555);
    assert_eq!(s.run(1000), [7]);
    s.l.peer.client(p).send_slice(&[1; 100]).unwrap();
    assert_eq!(s.phase(&mut c, h), Phase::Established);
    assert_eq!(s.run(1000), [7]);
    assert!(s.ask(&mut c, Request::Recv { sock: h, max: 10 }).is_ok(), "90 are left");
    assert_eq!(s.run(1000), [], "which is no news");
    s.l.peer.client(p).close();
    assert_eq!(s.run(1000), [7]);
}

#[test]
fn the_network_going_and_coming_is_told_to_every_client_with_or_without_a_socket() {
    let mut s = Loop::new();
    let (mut a, mut b) = (client(7), Client::new(8, 0));
    let h = s.connected(&mut a);
    s.ask(&mut b, Request::Info).unwrap();
    assert_eq!(s.run(500), []);
    s.l.wire.borrow_mut().up = false;
    assert_eq!(s.run(500), [7, 8], "the lost connection and the lost network are one signal");
    assert_eq!(s.phase(&mut a, h), Phase::Failed);
    let info = s.ask(&mut b, Request::Info).unwrap();
    assert!(info.contains("link_up: false"));
    s.l.wire.borrow_mut().up = true;
    // the link, then the addresses one after another: a client that asks each time hears of each
    let mut told = 0;
    let up = "Info { link_up: true, has_v4: true, has_v6: true }";
    let mut info = info;
    for _ in 0..2000 {
        s.round();
        if std::mem::take(&mut s.router.raised).contains(&8) {
            told += 1;
            info = s.ask(&mut b, Request::Info).unwrap();
        }
    }
    assert_eq!(info, up);
    assert!((2..=4).contains(&told), "{told}");
}

/// Asked and refused before there is a stack (`net-svc` answers ENETDOWN itself): the app waits for its bit from then on.
#[test]
fn a_client_refused_before_the_network_was_there_is_told_when_it_is() {
    let mut s = Loop::with(offline());
    s.srv.heard(7, 7);
    s.srv.heard(8, 8);
    s.srv.forget(8);
    s.router.call(7);
    assert_eq!(s.run(20_000), [7], "once, and not who left meanwhile");
    assert!(s.ask(&mut client(7), Request::Info).unwrap().contains("has_v4: true"));
}

/// The sockets of a process go with any of its connections: who waits on another one hears that something happened.
#[test]
fn a_connection_that_ends_or_begins_tells_the_others_of_its_process() {
    let mut s = Loop::new();
    let (mut a, mut a2, mut b) = (client(7), client(7), client(8));
    a2.badge = 70;
    let h = s.connected(&mut a);
    s.ask(&mut b, Request::Info).unwrap();
    s.ask(&mut a2, Request::Info).unwrap();
    assert_eq!(s.run(500), [70], "it may have missed what was told before it came");
    s.ask(&mut a2, Request::Info).unwrap();
    s.srv.closed(&mut s.l.net, a2.badge, a2.pid);
    assert_eq!(s.run(500), [7]);
    assert_eq!(s.ask(&mut a, Request::Status { sock: h }), Err(err::EBADF));
    assert_eq!(s.run(500), []);
}

#[test]
fn only_the_client_it_concerns_is_woken_on_every_connection_it_has() {
    let mut s = Loop::new();
    let (mut a, mut b) = (client(7), client(8));
    let mut a2 = client(7);
    a2.badge = 70;
    s.ask(&mut a2, Request::Info).unwrap();
    s.ask(&mut b, Request::Info).unwrap();
    let h = s.open(&mut a, TCP);
    s.ask(&mut a, Request::Connect { sock: h, addr: V4, port: 7 }).unwrap();
    // sockets are the process's, so either connection may be the one it waits on
    let mut got = s.run(1000);
    got.sort_unstable();
    assert_eq!(got, [7, 70]);
}

#[test]
fn one_signal_until_the_next_request_whatever_else_happens() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let (h, u) = (s.connected(&mut c), s.open(&mut c, UDP));
    s.ask(&mut c, Request::Send { sock: h, data: b"one" }).unwrap();
    s.ask(&mut c, Request::SendTo { sock: u, addr: V4, port: 7, data: b"two" }).unwrap();
    assert_eq!(s.run(1000), [7]);
    s.l.wire.borrow_mut().up = false;
    assert_eq!(s.run(1000), [], "it has not looked yet");
    s.ask(&mut c, Request::Info).unwrap();
    assert_eq!(
        s.run(1000),
        [7],
        "what came before it looked is told once more: this answer said nothing of the sockets"
    );
    s.ask(&mut c, Request::Info).unwrap();
    assert_eq!(s.run(1000), []);
    s.l.wire.borrow_mut().up = true;
    assert_eq!(s.run(10_000), [7], "and then the next change signals again");
}

/// A download at full speed: never more than one signal a round, and one for each time the client had read everything.
#[test]
fn a_busy_download_is_no_storm() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let h = s.open(&mut c, TCP);
    s.ask(&mut c, Request::Listen { sock: h, port: 8080 }).unwrap();
    let p = s.l.peer.connect_to_host(IpAddr::V4(LEASE4).into(), 8080, 5555);
    s.run(1000);
    s.phase(&mut c, h);
    let (mut got, mut left, mut wakes) = (0, 40_000, 0);
    for _ in 0..4000 {
        left -= s.l.peer.client(p).send_slice(&[3; 4096][..left.min(4096)]).unwrap();
        s.round();
        let sent = std::mem::take(&mut s.router.raised);
        assert!(sent.len() <= 1);
        if sent.is_empty() {
            continue;
        }
        wakes += 1;
        let mut b = [0u8; MSG_MAX];
        while let Ok(Reply::Data(d)) = s.call(&mut c, &Request::Recv { sock: h, max: wire::DATA_MAX as u8 }, &mut b) {
            got += d.len();
        }
    }
    assert_eq!(got, 40_000, "all of it by waiting for signals alone");
    assert!(wakes <= 100, "{wakes} wakes");
}

#[test]
fn a_full_mailbox_is_tried_again_and_a_client_that_is_gone_is_not() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let h = s.connected(&mut c);
    s.kernel = err::EAGAIN;
    s.ask(&mut c, Request::Send { sock: h, data: b"x" }).unwrap();
    assert_eq!(s.run(1000), []);
    assert!(s.asked > 2, "every round until it is through");
    s.kernel = 0;
    assert_eq!(s.run(1000), [7]);
    s.ask(&mut c, Request::Recv { sock: h, max: 9 }).unwrap();
    s.ask(&mut c, Request::Send { sock: h, data: b"x" }).unwrap();
    (s.kernel, s.asked) = (err::ENOENT, 0);
    s.run(1000);
    s.l.wire.borrow_mut().up = false;
    s.run(1000);
    assert_eq!(s.asked, 1, "nobody has that badge any more");
}

#[test]
fn a_client_that_ends_with_a_signal_pending_is_not_signalled() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let h = s.connected(&mut c);
    s.kernel = err::EAGAIN;
    s.ask(&mut c, Request::Send { sock: h, data: b"x" }).unwrap();
    s.run(1000);
    assert!(s.asked > 0);
    s.srv.closed(&mut s.l.net, c.badge, c.pid);
    s.kernel = 0;
    assert_eq!(s.run(1000), []);
    // the next process with these sockets is another client
    let mut d = client(9);
    s.connected(&mut d);
}

#[test]
fn every_connection_the_kernel_can_have_is_remembered() {
    assert_eq!(CONNS, lichen_kcore::ipc::CONN_MAX);
    let mut s = Loop::new();
    for round in 0..3 {
        let badges = || (1..=CONNS as u32).map(|b| round * 100 + b);
        badges().for_each(|b| drop(s.ask(&mut Client::new(b, 0), Request::Info)));
        s.l.wire.borrow_mut().up = round % 2 == 1;
        let mut got = s.run(10);
        got.sort_unstable();
        assert_eq!(got, badges().collect::<Vec<_>>());
        badges().for_each(|b| s.srv.closed(&mut s.l.net, b, b));
    }
}

/// The signals look and touch nothing: the same work puts the same frames on the network at the same time with and without them.
#[test]
fn signalling_changes_nothing_on_the_network() {
    let run = |signal: bool| {
        let (mut s, mut c) = (Loop::new(), client(7));
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let turn = std::rc::Rc::new(std::cell::Cell::new(0));
        let (to, at) = (log.clone(), turn.clone());
        s.l.wire.borrow_mut().drop_to_peer = Some(Box::new(move |f| {
            to.borrow_mut().push((at.get(), f.to_vec()));
            false
        }));
        let go = |s: &mut Loop, ms| {
            for _ in 0..ms / 5 {
                turn.set(s.l.now);
                if signal {
                    s.round();
                } else {
                    s.l.run(5);
                }
            }
        };
        let (h, u) = (s.open(&mut c, TCP), s.open(&mut c, UDP));
        s.ask(&mut c, Request::ConnectHost { sock: h, port: 7, host: "v4.test" }).unwrap();
        go(&mut s, 1000);
        for i in 0..40u8 {
            let _ = s.ask(&mut c, Request::Send { sock: h, data: &[i; 190] });
            let _ = s.ask(&mut c, Request::SendTo { sock: u, addr: V4, port: 7 + u16::from(i % 3), data: &[i; 50] });
            go(&mut s, 10);
            let _ = s.ask(&mut c, Request::Recv { sock: h, max: 192 });
            let _ = s.ask(&mut c, Request::RecvFrom { sock: u, max: 192 });
        }
        s.l.wire.borrow_mut().up = false;
        go(&mut s, 100);
        s.l.wire.borrow_mut().up = true;
        go(&mut s, 5000);
        let h = s.open(&mut c, TCP);
        s.ask(&mut c, Request::Connect { sock: h, addr: V4, port: 7 }).unwrap();
        go(&mut s, 1000);
        s.ask(&mut c, Request::Close { sock: h }).unwrap();
        go(&mut s, 1000);
        assert!(s.frames() > 80, "{}", s.frames());
        log.take()
    };
    assert_eq!(run(true), run(false));
}

/// The answer about one socket settles nothing about another, whichever comes first in a turn of the loop.
#[test]
fn news_about_one_socket_survives_a_request_on_another_in_the_same_turn() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let ((a, pa), (b, _)) = (s.accepted(&mut c, 8080), s.accepted(&mut c, 8081));
    let idx = usize::from(Sock::from_raw(a).idx);
    for other in
        [Request::Recv { sock: b, max: 9 }, Request::Status { sock: b }, Request::Recv { sock: 0xdead, max: 9 }]
    {
        assert_eq!(s.read(&mut c, a), Err(err::EAGAIN));
        s.l.peer.client(pa).send_slice(b"news").unwrap();
        // the poll that brings it, then the request, then the signals
        assert!(s.l.until(1000, |l| l.net.tcp_sock(idx).can_recv()));
        let _ = s.ask(&mut c, other);
        assert_eq!(s.run(100), [7], "{other:?}");
        assert!(s.read(&mut c, a).is_ok());
    }
}

/// An answer settles what it carried: that nothing is there to read says nothing of the end that came with it.
#[test]
fn a_status_does_not_settle_the_end_of_the_stream() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let (a, pa) = s.accepted(&mut c, 8080);
    let idx = usize::from(Sock::from_raw(a).idx);
    s.l.peer.client(pa).close();
    assert!(s.l.until(1000, |l| !l.net.tcp_sock(idx).may_recv()));
    assert_eq!(s.phase(&mut c, a), Phase::Established, "which does not show it");
    assert_eq!(s.run(100), [7]);
}

#[test]
fn news_between_the_reads_of_two_sockets_ends_the_next_wait() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let ((a, pa), (b, _)) = (s.accepted(&mut c, 8080), s.accepted(&mut c, 8081));
    assert_eq!(s.read(&mut c, a), Err(err::EAGAIN));
    s.l.peer.client(pa).send_slice(b"news").unwrap();
    assert_eq!(s.run(100), [7], "the bit is up before the app waits");
    assert_eq!(s.read(&mut c, b), Err(err::EAGAIN));
    // the app consumed that signal with the wait; the next one is not held back by it
    assert!(s.read(&mut c, a).is_ok());
    s.l.peer.client(pa).send_slice(b"more").unwrap();
    assert_eq!(s.run(100), [7]);
}

/// A call the kernel or the service refused is a call: the next signal goes out.
#[test]
fn a_refused_call_arms_the_signal_again() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let (a, pa) = s.accepted(&mut c, 8080);
    s.l.peer.client(pa).send_slice(b"one").unwrap();
    assert_eq!(s.run(100), [7]);
    s.l.peer.client(pa).close();
    assert_eq!(s.run(100), []);
    // the service never sees this one (a handle came with it, or its mailbox was full)
    s.router.call(c.badge);
    assert_eq!(s.run(100), [7], "the end that came in between");
    assert!(s.read(&mut c, a).is_ok());
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Rounds(u8),
    /// A turn of the loop with a request between the poll and the signals.
    Turn(usize),
    PeerSends(usize, usize),
    PeerCloses(usize),
    /// A datagram to the echo, or to a port nobody has.
    Ping(bool),
    Network(bool),
    /// A call beside the reading: a status, or one that is refused.
    Status(usize),
    Refused,
    /// The app reads the next socket once, or waits when it has read them all.
    App,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => (1u8..6).prop_map(Step::Rounds),
        3 => (0usize..3).prop_map(Step::Turn),
        4 => (0usize..2, 1usize..500).prop_map(|(k, n)| Step::PeerSends(k, n)),
        1 => (0usize..2).prop_map(Step::PeerCloses),
        2 => any::<bool>().prop_map(Step::Ping),
        1 => any::<bool>().prop_map(Step::Network),
        1 => (0usize..3).prop_map(Step::Status),
        1 => Just(Step::Refused),
        10 => Just(Step::App),
    ]
}

/// An app that keeps the one rule: after a wake every socket until AGAIN (or its end), then wait.
struct App {
    c: Client,
    /// Two connections that came in, and a UDP socket.
    socks: [u32; 3],
    peers: [smoltcp::iface::SocketHandle; 2],
    /// Read to the end or failed: nothing more comes.
    over: [bool; 3],
    /// Still to read before the next wait.
    todo: Vec<usize>,
    bit: bool,
}

impl App {
    fn new(s: &mut Loop) -> App {
        let mut c = client(7);
        let ((a, pa), (b, pb)) = (s.accepted(&mut c, 8080), s.accepted(&mut c, 8081));
        let u = s.open(&mut c, UDP);
        App { c, socks: [a, b, u], peers: [pa, pb], over: [false; 3], todo: std::vec![0, 1, 2], bit: false }
    }
    fn raised(&mut self, s: &mut Loop) {
        self.bit |= !std::mem::take(&mut s.router.raised).is_empty();
    }
    fn act(&mut self, s: &mut Loop) {
        let Some(&k) = self.todo.last() else {
            if std::mem::take(&mut self.bit) {
                self.todo = (0..3).filter(|k| !self.over[*k]).collect();
            }
            return;
        };
        let (sock, max) = (self.socks[k], wire::DATA_MAX as u8);
        let r = s.ask(&mut self.c, if k == 2 { Request::RecvFrom { sock, max } } else { Request::Recv { sock, max } });
        // an error about one datagram ends nothing
        let more = r.as_ref().is_ok_and(|r| r != "Data([])") || r == Err(err::ECONNREFUSED);
        if !more {
            self.over[k] = r != Err(err::EAGAIN);
            self.todo.pop();
        }
    }
    /// What an app that sleeps now would miss, by the sockets themselves.
    fn missed(&self, s: &mut Loop) -> Option<usize> {
        (0..3).filter(|k| !self.over[*k]).find(|&k| {
            let i = usize::from(Sock::from_raw(self.socks[k]).idx);
            if k == 2 {
                let slot = &s.l.net.udp[i];
                s.l.net.udp_sock_ref(i).can_recv() || slot.err.is_some() || slot.lost
            } else {
                let t = s.l.net.tcp_sock(i);
                t.can_recv() || !t.may_recv()
            }
        })
    }
    fn step(&mut self, s: &mut Loop, step: Step) {
        match step {
            Step::Rounds(n) => (0..n).for_each(|_| s.round()),
            Step::Turn(k) => {
                s.l.run(5);
                self.step(s, Step::Status(k));
                s.round();
            }
            Step::PeerSends(k, n) => drop(s.l.peer.client(self.peers[k]).send_slice(&[7; 500][..n])),
            Step::PeerCloses(k) => s.l.peer.client(self.peers[k]).close(),
            Step::Ping(echo) => {
                let to =
                    Request::SendTo { sock: self.socks[2], addr: V4, port: if echo { 7 } else { 9 }, data: b"ping" };
                if s.ask(&mut self.c, to) == Err(err::ENETDOWN) {
                    self.over[2] = true;
                }
            }
            Step::Network(up) => s.l.wire.borrow_mut().up = up,
            Step::Status(k) => drop(s.ask(&mut self.c, Request::Status { sock: self.socks[k] })),
            Step::Refused => s.router.call(self.c.badge),
            Step::App => self.act(s),
        }
        self.raised(s);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, failure_persistence: None, ..ProptestConfig::default() })]

    /// No lost wake-up: when the app read everything until AGAIN and waits, and something is ready, its bit is up.
    #[test]
    fn an_app_that_waits_with_something_ready_has_its_bit_up(steps in proptest::collection::vec(step(), 1..120)) {
        let mut s = Loop::new();
        let mut app = App::new(&mut s);
        for (n, st) in steps.iter().enumerate() {
            app.step(&mut s, *st);
            if app.todo.is_empty() && !app.bit {
                prop_assert_eq!(app.missed(&mut s), None, "asleep after step {} of {:?}", n, steps);
            }
        }
    }
}
