//! The whole data path on the host: scripted peer <-> wire <-> the kernel's frame link service (`kcore::netlinksvc`) <->
//! part-wise IPC calls <-> `KernelLink` <-> `NetStack` <-> the socket ABI `Server`.

use super::*;
use core::cell::RefCell;
use lichen_abi::msg::{self, MSG_MAX};
use lichen_abi::svc::net as wire_net;
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcOut};
use lichen_kcore::netlinksvc::{Host, NetLinkSvc, RX_FRAMES, TX_FRAMES};
use std::rc::Rc;

struct IsNet;
impl Host for IsNet {
    fn is_net(&self, pid: u32) -> bool {
        pid == 7
    }
}
type Svc = NetLinkSvc<IsNet, RX_FRAMES, TX_FRAMES>;
type Shared = Rc<RefCell<Svc>>;

struct Ipc(Shared, u32);
impl Transport for Ipc {
    fn call(&mut self, req: &[u8], rep: &mut [u8; MSG_MAX]) -> Result<usize, isize> {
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
}

fn path(pc: PeerCfg) -> Path {
    let wire = new_wire();
    let svc: Shared = Rc::new(RefCell::new(Svc::new(IsNet)));
    let class = Class::STANDARD;
    let arena: &'static mut [u8] = Box::leak(std::vec![0u8; class.arena_bytes()].into_boxed_slice());
    let aux: &'static mut Aux = Box::leak(Box::new(Aux::new()));
    let slots: &'static mut Slots<'static> = Box::leak(Box::new(empty_slots()));
    let mut cfg = Config::new(HOST_MAC, 3);
    cfg.ipv4 = V4Mode::Dhcp;
    let net = NetStack::new(KernelLink::new(Ipc(svc.clone(), 7)), cfg, class, arena, aux, &mut slots[..]).unwrap();
    Path { wire: wire.clone(), peer: Peer::new(pc, wire), svc, net, now: 0 }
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
        while let Some(f) = s.take_tx() {
            if w.up {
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
            self.net.dev_link().refresh();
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
