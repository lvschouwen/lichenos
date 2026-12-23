//! What raises a client's bit (#766): each cause once, the right client only, and nothing it was told already.

use std::vec::Vec;

use super::server::{dual, sock, Client};
use super::*;
use crate::server::CONNS;
use lichen_abi::err;
use lichen_abi::manifest::cap;
use lichen_abi::msg::MSG_MAX;
use lichen_abi::svc::net::{self as wire, Phase, Reply, Request};

const TCP: wire::SockKind = wire::SockKind::Tcp;
const UDP: wire::SockKind = wire::SockKind::Udp;
const V4: IpAddr = IpAddr::V4(REMOTE4);

/// The service's loop: poll, then the signals. `sent` has the badges in the order they were signalled.
struct Loop {
    l: Lab,
    srv: Server,
    sent: Vec<u32>,
    /// What the kernel answers to EP_SIGNAL.
    kernel: isize,
}

impl Loop {
    fn new() -> Loop {
        let (l, srv) = dual();
        Loop { l, srv, sent: Vec::new(), kernel: 0 }
    }
    fn round(&mut self) {
        self.l.run(5);
        let (sent, kernel) = (&mut self.sent, self.kernel);
        self.srv.signal(&mut self.l.net, |b| {
            sent.push(b);
            kernel
        });
    }
    /// The badges signalled in `ms`.
    fn run(&mut self, ms: u64) -> Vec<u32> {
        (0..ms / 5).for_each(|_| self.round());
        std::mem::take(&mut self.sent)
    }
    fn ask(&mut self, c: &mut Client, r: Request<'_>) -> Result<std::string::String, isize> {
        let mut b = [0u8; MSG_MAX];
        c.call(&mut self.l, &mut self.srv, &r, &mut b).map(|r| std::format!("{r:?}"))
    }
    fn open(&mut self, c: &mut Client, kind: wire::SockKind) -> u32 {
        sock(c, &mut self.l, &mut self.srv, kind, wire::Family::V4)
    }
    fn phase(&mut self, c: &mut Client, sock: u32) -> Phase {
        match c.call(&mut self.l, &mut self.srv, &Request::Status { sock }, &mut [0u8; MSG_MAX]) {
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
        if std::mem::take(&mut s.sent).contains(&8) {
            told += 1;
            info = s.ask(&mut b, Request::Info).unwrap();
        }
    }
    assert_eq!(info, up);
    assert!((2..=4).contains(&told), "{told}");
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
    assert_eq!(s.run(1000), [], "it has not looked yet, and it will look at everything");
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
        let sent = std::mem::take(&mut s.sent);
        assert!(sent.len() <= 1);
        if sent.is_empty() {
            continue;
        }
        wakes += 1;
        let mut b = [0u8; MSG_MAX];
        while let Ok(Reply::Data(d)) =
            c.call(&mut s.l, &mut s.srv, &Request::Recv { sock: h, max: wire::DATA_MAX as u8 }, &mut b)
        {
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
    assert!(s.run(1000).len() > 2, "every round until it is through");
    s.kernel = 0;
    assert_eq!(s.run(1000), [7]);
    s.ask(&mut c, Request::Recv { sock: h, max: 9 }).unwrap();
    s.ask(&mut c, Request::Send { sock: h, data: b"x" }).unwrap();
    s.kernel = err::ENOENT;
    assert_eq!(s.run(1000), [7], "asked once: nobody has that badge any more");
    s.l.wire.borrow_mut().up = false;
    assert_eq!(s.run(1000), []);
}

#[test]
fn a_client_that_ends_with_a_signal_pending_is_not_signalled() {
    let (mut s, mut c) = (Loop::new(), client(7));
    let h = s.connected(&mut c);
    s.kernel = err::EAGAIN;
    s.ask(&mut c, Request::Send { sock: h, data: b"x" }).unwrap();
    assert!(!s.run(1000).is_empty());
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

/// The signals look and touch nothing: the same work puts the same frames on the network with and without them.
#[test]
fn signalling_changes_nothing_on_the_network() {
    let run = |signal: bool| {
        let (mut s, mut c) = (Loop::new(), client(7));
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let to = log.clone();
        s.l.wire.borrow_mut().drop_to_peer = Some(Box::new(move |f| {
            to.borrow_mut().push(f.to_vec());
            false
        }));
        let go = |s: &mut Loop, ms| if signal { drop(s.run(ms)) } else { s.l.run(ms) };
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
