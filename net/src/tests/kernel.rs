//! The whole data path on the host: scripted peer <-> wire <-> the kernel's frame link service (`kcore::netlinksvc`) <->
//! part-wise IPC calls <-> `KernelLink` <-> `NetStack` <-> the socket ABI `Server`.

use super::*;
use core::cell::RefCell;
use lichen_abi::msg::{self, MSG_MAX};
use lichen_abi::svc::net as wire_net;
use lichen_abi::svc::netlink as wire_link;
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcOut};
use lichen_kcore::netlinksvc::{Host, NetLinkSvc, RX_FRAMES, TX_FRAMES};
use std::rc::Rc;

mod waits;

struct IsNet;
impl Host for IsNet {
    fn is_net(&self, pid: u32) -> bool {
        pid == 7
    }
}
type Svc = NetLinkSvc<IsNet, RX_FRAMES, TX_FRAMES>;
type Shared = Rc<RefCell<Svc>>;

/// The connection's pid, and what the next calls run into instead of an answer: `fail` says for which.
struct Ipc(Shared, u32, Fail);
type Fail = Rc<RefCell<Option<Box<dyn FnMut(&wire_link::Request<'_>) -> Option<isize>>>>>;
impl Transport for Ipc {
    fn call(&mut self, req: &[u8], rep: &mut [u8; MSG_MAX]) -> Result<usize, isize> {
        if let Some(f) = self.2.borrow_mut().as_mut()
            && let Some(e) = f(&msg::decode::<wire_link::Request>(req).unwrap().1.unwrap())
        {
            return Err(e);
        }
        rep[..req.len()].copy_from_slice(req);
        let c = ConnInfo { conn: 1, client: 1, pid: self.1, badge: 0, caps: 0 };
        match self.0.borrow_mut().call(lichen_abi::svc::id::NETLINK, &c, rep, req.len(), Moved::NONE, false) {
            SvcOut::Reply { len, .. } => Ok(len as usize),
            SvcOut::Fail(e) => Err(e),
            SvcOut::Hold => Err(lichen_abi::err::EPROTO),
        }
    }
}

struct Path {
    wire: W,
    peer: Peer,
    svc: Shared,
    net: NetStack<'static, KernelLink<Ipc>>,
    now: u64,
    fail: Fail,
    /// The way out at the pace of the real one; None: every frame goes at once.
    air: Option<Air>,
}

/// One frame per ms goes from the kernel to the C6, which holds 4 in the link's queue and 8 in the driver, and one per `ms` from
/// there on.
#[derive(Default)]
struct Air {
    ms: u64,
    held: std::collections::VecDeque<std::vec::Vec<u8>>,
    pass_at: u64,
    air_at: u64,
}

impl Air {
    fn pass(&mut self, now: u64, s: &mut Svc, w: &mut Wire) {
        if now >= self.air_at + self.ms {
            self.air_at = now;
            w.to_peer.extend(self.held.pop_front());
        }
        if now > self.pass_at {
            self.pass_at = now;
            if self.held.len() < 12
                && let Some(f) = s.take_tx()
            {
                self.held.push_back(f.to_vec());
                s.tx_sent();
            }
        }
    }
}

fn path(pc: PeerCfg) -> Path {
    let wire = new_wire();
    let svc: Shared = Rc::new(RefCell::new(Svc::new(IsNet)));
    let fail = Fail::default();
    let class = Class::STANDARD;
    let arena: &'static mut [u8] = Box::leak(std::vec![0u8; class.arena_bytes()].into_boxed_slice());
    let aux: &'static mut Aux = Box::leak(Box::new(Aux::new()));
    let slots: &'static mut Slots<'static> = Box::leak(Box::new(empty_slots()));
    let mut cfg = Config::new(HOST_MAC, 3);
    cfg.ipv4 = V4Mode::Dhcp;
    let net = NetStack::new(KernelLink::new(Ipc(svc.clone(), 7, fail.clone())), cfg, class, arena, aux, &mut slots[..])
        .unwrap();
    Path { wire: wire.clone(), peer: Peer::new(pc, wire), svc, net, now: 0, fail, air: None }
}

impl Path {
    /// The kernel's link driver: C6 frames into the service, queued frames out to the C6.
    fn driver(&mut self) {
        let mut s = self.svc.borrow_mut();
        let up = self.wire.borrow().up;
        s.set_link(up);
        let mut w = self.wire.borrow_mut();
        while let Some(f) = w.to_host.pop_front() {
            s.deliver(&f);
        }
        if let Some(air) = &mut self.air {
            return air.pass(self.now, &mut s, &mut w);
        }
        while let Some(f) = s.take_tx() {
            if w.up && !w.drop_to_peer.as_mut().is_some_and(|lost| lost(f)) {
                w.to_peer.push_back(f.to_vec());
            }
            s.tx_sent();
        }
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms / 5 {
            self.now += 5;
            self.peer.step(self.now);
            self.driver();
            self.net.dev_link().refresh(self.now);
            self.net.poll(self.now);
            self.driver();
        }
    }

    fn until(&mut self, ms: u64, mut f: impl FnMut(&mut Path) -> bool) -> bool {
        for _ in 0..ms / 5 {
            if f(self) {
                return true;
            }
            self.run(5);
        }
        f(self)
    }
}

/// net-svc's loop as it runs since #986: `Inbox` says when it looks, on the kernel's signal or when its own sleep is over.
struct Sleeper {
    inbox: Inbox,
    next: u64,
    looks: u32,
}

/// The time that passes in a sleep, up to `end`; no client is there, the tests call the stack themselves.
struct Clock<'a> {
    p: &'a mut Path,
    end: u64,
    /// `end` came before the sleep was over: the next `run` goes on with it.
    cut: bool,
}

impl Port for Clock<'_> {
    fn receive(&mut self, _: usize) -> Option<Got> {
        None
    }
    fn wait(&mut self, ms: u64) -> Woken {
        let from = self.p.now;
        let until = self.end.min(from + ms);
        let mut link = false;
        while !link && self.p.now < until {
            self.p.now += 1;
            self.p.peer.step(self.p.now);
            self.p.driver();
            self.p.svc.borrow_mut().poll(&mut |_, _| link = true);
        }
        self.cut = !link && until < from + ms;
        Woken { clients: false, link }
    }
}

impl Sleeper {
    /// A request was served: the loop polls and works out its sleep again.
    fn request(&mut self, p: &mut Path) {
        p.net.dev_link().refresh(p.now);
        p.net.poll(p.now);
        p.driver();
        self.next = p.now + p.net.loop_sleep_ms(p.now, false);
    }

    fn new() -> Sleeper {
        Sleeper { inbox: Inbox::new(), next: 0, looks: 0 }
    }

    fn run(&mut self, p: &mut Path, ms: u64) {
        let end = p.now + ms;
        while p.now < end {
            let sleep = self.next.saturating_sub(p.now);
            let mut clock = Clock { p: &mut *p, end, cut: false };
            let message = self.inbox.next(&mut clock, sleep);
            let cut = clock.cut;
            assert!(!message);
            if cut {
                return;
            }
            self.looks += 1;
            p.net.dev_link().refresh(p.now);
            p.net.poll(p.now);
            self.next = p.now + p.net.loop_sleep_ms(p.now, false);
            p.driver();
        }
    }
}

#[test]
fn a_frame_is_answered_without_waiting_for_a_look_and_an_idle_service_sleeps() {
    let mut p = path(PeerCfg { rdnss: Some(REMOTE6), dns: names(), ..PeerCfg::default() });
    let mut s = Sleeper::new();
    s.run(&mut p, 8000);
    assert!(p.net.status().ipv4.is_some() && p.net.status().global6.is_some(), "{:?}", p.net.status());

    p.net.register_owner(APP, Caps::ALL, QUOTA).unwrap();
    let t = p.net.tcp_open(APP, Family::V4).unwrap();
    p.net.tcp_connect(APP, t, IpAddr::V4(ROUTER4), 7).unwrap();
    // a request wakes the service: the loop polls after it
    p.net.poll(p.now);
    s.run(&mut p, 10);
    assert_eq!(p.net.tcp_status(APP, t).unwrap().phase, TcpPhase::Established, "ten 1 ms steps, no 20 ms look");
    p.net.tcp_send(APP, t, b"hello lichen").unwrap();
    p.net.poll(p.now);
    s.run(&mut p, 10);
    let mut b = [0u8; 32];
    assert_eq!(p.net.tcp_recv(APP, t, &mut b), Ok(12), "and the echo as soon as it is there");

    // nothing to do: about one look a second, where a look every 20 ms made 500 in ten
    s.run(&mut p, 1000);
    s.looks = 0;
    s.run(&mut p, 10_000);
    assert!((9..=25).contains(&s.looks), "{} looks in 10 s", s.looks);
}

/// A connect nobody answers ends when its time is over, not at the next look after it.
#[test]
fn a_deadline_ends_the_sleep() {
    let mut p = path(PeerCfg::default());
    let mut s = Sleeper::new();
    s.run(&mut p, 8000);
    // the request ends a sleep of up to a second, and its time counts from now
    p.net.at(p.now);
    // every IPv4 TCP frame of ours is lost
    p.wire.borrow_mut().drop_to_peer =
        Some(Box::new(|f: &[u8]| f.get(12..14) == Some(&[0x08, 0x00]) && f.get(23) == Some(&6)));
    p.net.register_owner(APP, Caps::ALL, QUOTA).unwrap();
    let t = p.net.tcp_open(APP, Family::V4).unwrap();
    p.net.tcp_connect(APP, t, IpAddr::V4(ROUTER4), 7).unwrap();
    p.net.poll(p.now);
    s.next = p.now + p.net.sleep_ms(p.now);
    let limit = p.net.cfg.connect_timeout_ms;
    s.run(&mut p, limit - 1);
    assert_eq!(p.net.tcp_status(APP, t).unwrap().phase, TcpPhase::Connecting);
    s.run(&mut p, 1 + REST_MS);
    assert_eq!(p.net.tcp_status(APP, t).unwrap().error, Some(Error::TimedOut));
}

/// A network without IPv6, and one whose router offers none.
fn v4_only() -> [PeerCfg; 2] {
    [PeerCfg { v6: false, ..PeerCfg::default() }, PeerCfg { ra_valid_secs: 0, router_secs: 0, ..PeerCfg::default() }]
}

fn connected(p: &mut Path, s: &mut Sleeper) -> Sock {
    let t = p.net.tcp_open(APP, Family::V4).unwrap();
    p.net.at(p.now);
    p.net.tcp_connect(APP, t, IpAddr::V4(ROUTER4), 7).unwrap();
    s.request(p);
    s.run(p, 2500);
    assert_eq!(p.net.tcp_status(APP, t).unwrap().phase, TcpPhase::Established);
    t
}

/// An idle service looks about once a second on every kind of network, with two idle connections open too (#766).
#[test]
fn an_idle_service_sleeps_on_a_network_without_ipv6() {
    for pc in v4_only() {
        let mut p = path(pc);
        let mut s = Sleeper::new();
        s.run(&mut p, 15_000);
        p.net.register_owner(APP, Caps::ALL, QUOTA).unwrap();
        for open in [0, 2] {
            for _ in 0..open {
                connected(&mut p, &mut s);
            }
            for after in [0, 45_000] {
                s.run(&mut p, after);
                s.looks = 0;
                s.run(&mut p, 10_000);
                assert!((9..=25).contains(&s.looks), "{} looks in 10 s, {open} open", s.looks);
            }
        }
    }
}

/// A lost segment is sent again when its time comes (a second here), not at the next idle look after it.
#[test]
fn a_lost_segment_is_repeated_on_time_on_a_network_without_ipv6() {
    for pc in v4_only() {
        let mut p = path(pc);
        let mut s = Sleeper::new();
        s.run(&mut p, 15_000);
        p.net.register_owner(APP, Caps::ALL, QUOTA).unwrap();
        let t = connected(&mut p, &mut s);
        let sent = Rc::new(core::cell::Cell::new(0u32));
        let n = sent.clone();
        p.wire.borrow_mut().drop_to_peer = Some(Box::new(move |f: &[u8]| {
            // longer than a bare acknowledgement
            let data = f.get(23) == Some(&6) && f.len() > 90;
            n.set(n.get() + u32::from(data));
            data && n.get() == 1
        }));
        assert_eq!(p.net.tcp_send(APP, t, &[7; 64]), Ok(64));
        s.request(&mut p);
        // a request half a second later moves the idle looks away from the segment's own time
        s.run(&mut p, 500);
        s.request(&mut p);
        s.run(&mut p, 480);
        assert_eq!(sent.get(), 1, "not before its time");
        s.run(&mut p, 60);
        assert_eq!(sent.get(), 2, "within 40 ms of its time");
        assert_eq!(p.net.tcp_recv(APP, t, &mut [0; 128]), Ok(64));
    }
}

/// The service sleeps up to a second, so a loss it did not see must bring the next look by itself.
#[test]
fn an_unseen_reset_is_over_at_the_next_look() {
    let mut p = path(PeerCfg::default());
    let mut s = Sleeper::new();
    s.run(&mut p, 8000);
    p.svc.borrow_mut().set_link(false);
    p.svc.borrow_mut().set_link(true);
    s.run(&mut p, 1 + REST_MS);
    assert_eq!((p.net.link_losses, p.net.status().link_up), (1, true), "down and up again");
}

/// The kernel's core is busy for a while now and then: a call it did not answer in time is no lost link, and what it left is
/// done soon after, although nothing signals.
#[test]
fn a_call_without_an_answer_in_time_costs_no_connection() {
    use lichen_abi::err::ETIMEDOUT;
    let mut p = path(PeerCfg::default());
    let mut s = Sleeper::new();
    s.run(&mut p, 15_000);
    p.net.register_owner(APP, Caps::ALL, QUOTA).unwrap();
    let t = connected(&mut p, &mut s);

    // STATUS, some times in a row
    let mut left = 4;
    *p.fail.borrow_mut() = Some(Box::new(move |r| {
        (matches!(r, wire_link::Request::Status) && left > 0).then(|| {
            left -= 1;
            ETIMEDOUT
        })
    }));
    s.run(&mut p, 3000);
    assert_eq!((p.net.link_losses, p.net.tcp_status(APP, t).unwrap().phase), (0, TcpPhase::Established));

    // reading a frame: it is still read soon, once
    let mut left = 1;
    *p.fail.borrow_mut() = Some(Box::new(move |r| {
        (matches!(r, wire_link::Request::RxRead { .. }) && left > 0).then(|| {
            left -= 1;
            ETIMEDOUT
        })
    }));
    p.net.tcp_send(APP, t, b"hello").unwrap();
    s.request(&mut p);
    s.run(&mut p, 10 + ASK_AGAIN_MS);
    assert_eq!(p.net.tcp_recv(APP, t, &mut [0; 32]), Ok(5));

    // no answer at all: lost, and back soon after the kernel is
    *p.fail.borrow_mut() = Some(Box::new(|_| Some(ETIMEDOUT)));
    s.run(&mut p, 2000);
    assert_eq!((p.net.link_losses, p.net.status().link_up), (1, false));
    *p.fail.borrow_mut() = None;
    s.run(&mut p, ASK_AGAIN_MS + 1);
    assert!(p.net.status().link_up);
}

/// The kernel says that there is no such service: the link is down, and asking again waits for the idle look.
#[test]
fn without_the_frame_service_the_loop_sleeps() {
    let mut p = path(PeerCfg::default());
    *p.fail.borrow_mut() = Some(Box::new(|_| Some(lichen_abi::err::ENODEV)));
    let mut s = Sleeper::new();
    s.run(&mut p, 10_000);
    assert!(!p.net.status().link_up && s.looks <= 11, "{} looks in 10 s", s.looks);
}

#[test]
fn dhcp_dns_tcp_and_udp_through_the_kernel_frame_service() {
    let mut p = path(PeerCfg { rdnss: Some(REMOTE6), dns: names(), ..PeerCfg::default() });
    let mut srv = Server::new(Quota { sockets: 4, bytes: 64 * 1024, dns: 2 });
    let caps = lichen_abi::manifest::cap::NET;
    assert!(
        p.until(8000, |p| {
            let s = p.net.status();
            s.ipv4.is_some() && s.global6.is_some() && !s.dns.is_empty()
        }),
        "{:?}",
        p.net.status()
    );
    assert_eq!(p.net.status().ipv4, Some((LEASE4, 24)));

    let call = |p: &mut Path, srv: &mut Server, r: &wire_net::Request<'_>| -> Option<std::string::String> {
        let mut rq = [0u8; MSG_MAX];
        let n = msg::encode(r, 1, &mut rq).unwrap();
        let mut out = [0u8; MSG_MAX];
        let got = srv.serve(&mut p.net, 7, 7, caps, &rq[..n], &mut out)?;
        Some(std::format!("{:?}", msg::decode::<wire_net::Reply>(&out[..got]).unwrap().1))
    };
    // TCP echo to the off-link IPv6 peer by name: the frames cross the kernel service in parts both ways
    let Some(r) = call(
        &mut p,
        &mut srv,
        &wire_net::Request::Open { kind: wire_net::SockKind::Tcp, family: wire_net::Family::Any },
    ) else {
        panic!()
    };
    let h: u32 = r.trim_start_matches("Ok(Sock(").trim_end_matches("))").parse().unwrap();
    assert!(call(&mut p, &mut srv, &wire_net::Request::ConnectHost { sock: h, port: 7, host: "dual.test" })
        .unwrap()
        .contains("Connecting"));
    assert!(p.until(15_000, |p| {
        call(p, &mut srv, &wire_net::Request::Status { sock: h }).unwrap().contains("phase: Established")
    }));
    let big = [0x5Au8; 190];
    assert!(call(&mut p, &mut srv, &wire_net::Request::Send { sock: h, data: &big }).unwrap().contains("Sent(190)"));
    let mut got = 0usize;
    p.until(5000, |p| {
        let r = call(p, &mut srv, &wire_net::Request::Recv { sock: h, max: 192 }).unwrap();
        if let Some(n) = r.split("Data([").nth(1).map(|d| d.split(',').count()) {
            got += n;
        }
        got >= 190
    });
    assert_eq!(got, 190, "the echo came back whole");
    // UDP too
    let Some(r) = call(
        &mut p,
        &mut srv,
        &wire_net::Request::Open { kind: wire_net::SockKind::Udp, family: wire_net::Family::V4 },
    ) else {
        panic!()
    };
    let u: u32 = r.trim_start_matches("Ok(Sock(").trim_end_matches("))").parse().unwrap();
    let to = IpAddr::V4(ROUTER4);
    call(&mut p, &mut srv, &wire_net::Request::SendTo { sock: u, addr: to, port: 7, data: b"ping" }).unwrap();
    assert!(p.until(3000, |p| {
        call(p, &mut srv, &wire_net::Request::RecvFrom { sock: u, max: 16 }).unwrap().contains("From")
    }));
    // the kernel service saw traffic both ways and dropped nothing
    let st = std::format!("{:?}", p.svc.borrow_mut().take_tx().is_none());
    assert_eq!(st, "true");
}

#[test]
fn a_reset_the_service_did_not_see_still_takes_the_stack_down_and_back() {
    let mut p = path(PeerCfg { rdnss: Some(REMOTE6), dns: names(), ..PeerCfg::default() });
    assert!(p.until(8000, |p| p.net.status().ipv4.is_some()));
    // the kernel's link driver flips the link down and up between two polls of net-svc: only the epoch shows it
    p.svc.borrow_mut().set_link(false);
    p.svc.borrow_mut().set_link(true);
    p.run(50);
    assert_eq!(p.net.link_losses, 1, "the epoch change was treated as a loss");
    assert!(p.until(10_000, |p| p.net.status().ipv4.is_some()), "and the stack came back up on its own");
}
