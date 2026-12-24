//! Host tests: the stack against a scripted router/DHCP/DNS peer over an in-memory wire.

mod peer;
mod pmtu;
mod recovery;
mod unreach;
mod wire;

use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::boxed::Box;

use peer::*;
use wire::*;

use crate::*;

const APP: OwnerId = OwnerId(0);
const OTHER: OwnerId = OwnerId(1);
/// Both buffers of one TCP socket.
const TCP_COST: usize = Class::STANDARD.tcp_rx + Class::STANDARD.tcp_tx;
const UDP_BUF: usize = Class::STANDARD.udp_buf;
const QUOTA: Quota = Quota { sockets: 4, bytes: 4 * TCP_COST as u32, dns: 2 };

struct Lab {
    wire: W,
    peer: Peer,
    net: NetStack<'static, HostLink>,
    now: u64,
}

fn names() -> std::vec::Vec<(&'static str, Option<Ipv4Addr>, Option<Ipv6Addr>)> {
    std::vec![
        ("dual.test", Some(REMOTE4), Some(REMOTE6)),
        ("v4.test", Some(REMOTE4), None),
        ("v6.test", None, Some(REMOTE6)),
    ]
}

fn lab(pc: PeerCfg, v4: V4Mode, ipv6: bool) -> Lab {
    lab_class(pc, v4, ipv6, Class::STANDARD)
}

fn lab_class(pc: PeerCfg, v4: V4Mode, ipv6: bool, class: Class) -> Lab {
    let wire = new_wire();
    let peer = Peer::new(pc, wire.clone());
    let mut cfg = Config::new(HOST_MAC, 42);
    cfg.ipv4 = v4;
    cfg.ipv6 = ipv6;
    let arena: &'static mut [u8] = Box::leak(std::vec![0u8; class.arena_bytes()].into_boxed_slice());
    let aux: &'static mut Aux = Box::leak(Box::new(Aux::new()));
    let slots: &'static mut Slots<'static> = Box::leak(Box::new(empty_slots()));
    let mut net = NetStack::new(HostLink(wire.clone()), cfg, class, arena, aux, &mut slots[..]).unwrap();
    for o in [APP, OTHER] {
        net.register_owner(o, Caps::ALL, QUOTA).unwrap();
    }
    Lab { wire, peer, net, now: 0 }
}

impl Lab {
    fn run(&mut self, ms: u64) {
        for _ in 0..ms / 5 {
            self.now += 5;
            self.peer.step(self.now);
            self.net.poll(self.now);
        }
    }

    fn until(&mut self, ms: u64, mut f: impl FnMut(&mut Lab) -> bool) -> bool {
        for _ in 0..ms / 5 {
            if f(self) {
                return true;
            }
            self.run(5);
        }
        f(self)
    }

    fn online(&mut self) {
        let ok = self.until(8000, |l| {
            let s = l.net.status();
            let v4 = l.net.cfg.ipv4 == V4Mode::Off || s.ipv4.is_some();
            let v6 = !l.net.cfg.ipv6 || s.dad != Dad::Done || s.global6.is_some();
            v4 && v6 && !s.dns.is_empty() && s.dad != Dad::Probing
        });
        assert!(ok, "not online: {:?}", self.net.status());
    }

    fn lookup(&mut self, name: &str, fam: Family) -> DnsState {
        let id = self.net.dns_query(APP, name, fam).unwrap();
        let mut out = DnsState::Pending;
        self.until(10_000, |l| {
            out = l.net.dns_poll(APP, id).unwrap();
            out != DnsState::Pending
        });
        out
    }

    fn established(&mut self, s: Sock) {
        assert!(self.until(15_000, |l| l.net.tcp_status(APP, s).unwrap().phase != TcpPhase::Connecting));
        assert_eq!(
            self.net.tcp_status(APP, s).unwrap().phase,
            TcpPhase::Established,
            "{:?}",
            self.net.tcp_status(APP, s)
        );
    }

    fn echo_tcp(&mut self, s: Sock) {
        assert_eq!(self.net.tcp_send(APP, s, b"hello lichen").unwrap(), 12);
        let mut buf = [0u8; 64];
        let mut got = 0;
        self.until(3000, |l| {
            if let Ok(n) = l.net.tcp_recv(APP, s, &mut buf[got..]) {
                got += n;
            }
            got >= 12
        });
        assert_eq!(&buf[..got], b"hello lichen");
    }

    fn echo_tcp_as(&mut self, o: OwnerId, s: Sock) {
        assert_eq!(self.net.tcp_send(o, s, b"hello lichen").unwrap(), 12);
        let mut buf = [0u8; 64];
        let mut got = 0;
        self.until(3000, |l| {
            if let Ok(n) = l.net.tcp_recv(o, s, &mut buf[got..]) {
                got += n;
            }
            got >= 12
        });
        assert_eq!(&buf[..got], b"hello lichen");
    }

    fn echo_udp(&mut self, to: IpAddr) {
        let u = self.net.udp_open(APP, Family::Any).unwrap();
        self.net.udp_send_to(APP, u, to, 7, b"ping").unwrap();
        let mut buf = [0u8; 16];
        let mut r = None;
        self.until(3000, |l| {
            r = l.net.udp_recv_from(APP, u, &mut buf).ok();
            r.is_some()
        });
        let (n, from, port) = r.expect("udp echo");
        assert_eq!((&buf[..n], from, port), (&b"ping"[..], to, 7));
        self.net.udp_release(APP, u).unwrap();
    }
}

fn v6_eui(prefix: Ipv6Addr) -> Ipv6Addr {
    let ll = crate::ra::link_local(HOST_MAC).octets();
    let mut o = prefix.octets();
    o[8..].copy_from_slice(&ll[8..]);
    Ipv6Addr::from(o)
}

mod classes;
mod dual;
mod ipv4;
mod ipv6;
mod kernel;
mod life;
mod outside;
mod ra_unit;
mod server;
mod signal;
mod timesync;
