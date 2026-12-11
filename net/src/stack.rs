//! The stack proper: storage, bring-up (DAD, DHCPv4, SLAAC), link loss and the poll loop.

use core::net::{IpAddr, Ipv4Addr};

use smoltcp::iface::{Config as IfaceConfig, Interface, PollResult, SocketHandle, SocketSet, SocketStorage};
use smoltcp::socket::{dhcpv4, dns, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Cidr};

use crate::dev::{Dev, Link};
use crate::dnsq::DnsJob;
use crate::ra;
use crate::socks::{Owner, TcpSlot, UdpSlot};
use crate::types::{AddrList, Dad, Status};

pub const TCP_SLOTS: usize = 8;
pub const UDP_SLOTS: usize = 4;
pub const DNS_SLOTS: usize = 4;
pub const OWNERS: usize = 6;
pub const TCP_BUF: usize = 2048;
pub const UDP_BUF: usize = 1536;
pub const UDP_PKTS: usize = 4;
/// Sockets in the smoltcp set: TCP, UDP, one DNS, one DHCP.
pub const SOCKET_SLOTS: usize = TCP_SLOTS + UDP_SLOTS + 2;
/// Duplicate address detection: one probe, one second (RFC 4862 defaults).
const DAD_MS: u64 = 1000;
/// Event-loop bound per `poll`: smoltcp reports a change per packet processed.
const POLL_ROUNDS: usize = 16;

/// Socket storage. A `static` in PSRAM in the service; `const fn new` allows that.
pub struct Storage {
    pub(crate) tcp_rx: [[u8; TCP_BUF]; TCP_SLOTS],
    pub(crate) tcp_tx: [[u8; TCP_BUF]; TCP_SLOTS],
    pub(crate) udp_rx_meta: [[udp::PacketMetadata; UDP_PKTS]; UDP_SLOTS],
    pub(crate) udp_tx_meta: [[udp::PacketMetadata; UDP_PKTS]; UDP_SLOTS],
    pub(crate) udp_rx: [[u8; UDP_BUF]; UDP_SLOTS],
    pub(crate) udp_tx: [[u8; UDP_BUF]; UDP_SLOTS],
    pub(crate) dns_q: [Option<dns::DnsQuery>; DNS_SLOTS],
}

impl Storage {
    #[allow(clippy::declare_interior_mutable_const)]
    pub const fn new() -> Self {
        const NONE: Option<dns::DnsQuery> = None;
        Storage {
            tcp_rx: [[0; TCP_BUF]; TCP_SLOTS],
            tcp_tx: [[0; TCP_BUF]; TCP_SLOTS],
            udp_rx_meta: [[udp::PacketMetadata::EMPTY; UDP_PKTS]; UDP_SLOTS],
            udp_tx_meta: [[udp::PacketMetadata::EMPTY; UDP_PKTS]; UDP_SLOTS],
            udp_rx: [[0; UDP_BUF]; UDP_SLOTS],
            udp_tx: [[0; UDP_BUF]; UDP_SLOTS],
            dns_q: [NONE; DNS_SLOTS],
        }
    }
}

impl Default for Storage {
    fn default() -> Self {
        Storage::new()
    }
}

/// The socket-set slots smoltcp keeps its sockets in (the lifetime ties them to the storage).
pub type Slots<'a> = [SocketStorage<'a>; SOCKET_SLOTS];

pub const fn empty_slots<'a>() -> Slots<'a> {
    [const { SocketStorage::EMPTY }; SOCKET_SLOTS]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum V4Mode {
    Off,
    Dhcp,
    Static { addr: Ipv4Addr, prefix: u8, gateway: Option<Ipv4Addr>, dns: Option<Ipv4Addr> },
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub mac: [u8; 6],
    pub ipv4: V4Mode,
    /// Link-local, DAD, SLAAC and RDNSS.
    pub ipv6: bool,
    /// Seeds the stack's initial sequence numbers and ephemeral ports (from the kernel RNG).
    pub seed: u64,
    /// Total time a connect may take.
    pub connect_timeout_ms: u64,
    /// Time one address of a dual-stack connect gets before the next is tried (the last gets the rest).
    pub attempt_ms: u64,
    /// After the first DNS family answers, how long the other may still take.
    pub dns_grace_ms: u64,
    /// A lookup that has not finished by then fails.
    pub dns_timeout_ms: u64,
}

impl Config {
    pub const fn new(mac: [u8; 6], seed: u64) -> Config {
        Config {
            mac,
            ipv4: V4Mode::Dhcp,
            ipv6: true,
            seed,
            connect_timeout_ms: 10_000,
            attempt_ms: 1_500,
            dns_grace_ms: 250,
            dns_timeout_ms: 8_000,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Down,
    Dad,
    Running,
}

pub struct NetStack<'a, L: Link> {
    pub(crate) cfg: Config,
    pub(crate) dev: Dev<L>,
    pub(crate) iface: Option<Interface>,
    pub(crate) sockets: SocketSet<'a>,
    pub(crate) tcp_h: [SocketHandle; TCP_SLOTS],
    pub(crate) udp_h: [SocketHandle; UDP_SLOTS],
    pub(crate) dns_h: SocketHandle,
    dhcp_h: Option<SocketHandle>,
    pub(crate) tcp: [TcpSlot; TCP_SLOTS],
    pub(crate) udp: [UdpSlot; UDP_SLOTS],
    pub(crate) dnsq: [DnsJob; DNS_SLOTS],
    pub(crate) owners: [Option<Owner>; OWNERS],
    pub(crate) phase: Phase,
    pub(crate) now_ms: u64,
    dad_until: u64,
    dad: Dad,
    pub(crate) eph: u16,
    gateway4: Option<Ipv4Addr>,
    dhcp_dns: Option<Ipv4Addr>,
    dns_applied: AddrList,
    /// How often the link went down under live state (tests and diagnostics).
    pub link_losses: u32,
}

impl<'a, L: Link> NetStack<'a, L> {
    pub fn new(link: L, cfg: Config, storage: &'a mut Storage, slots: &'a mut [SocketStorage<'a>]) -> Self {
        let Storage { tcp_rx, tcp_tx, udp_rx_meta, udp_tx_meta, udp_rx, udp_tx, dns_q } = storage;
        let mut sockets = SocketSet::new(slots);
        let mut tx = tcp_tx.iter_mut();
        let mut rx = tcp_rx.iter_mut();
        let tcp_h = core::array::from_fn(|_| match (rx.next(), tx.next()) {
            (Some(r), Some(t)) => {
                sockets.add(tcp::Socket::new(tcp::SocketBuffer::new(&mut r[..]), tcp::SocketBuffer::new(&mut t[..])))
            }
            _ => unreachable!("one buffer per slot"),
        });
        let mut it = udp_rx_meta.iter_mut().zip(udp_tx_meta.iter_mut()).zip(udp_rx.iter_mut().zip(udp_tx.iter_mut()));
        let udp_h = core::array::from_fn(|_| match it.next() {
            Some(((rm, tm), (rb, tb))) => sockets.add(udp::Socket::new(
                udp::PacketBuffer::new(&mut rm[..], &mut rb[..]),
                udp::PacketBuffer::new(&mut tm[..], &mut tb[..]),
            )),
            None => unreachable!("one buffer per slot"),
        });
        let dns_h = sockets.add(dns::Socket::new(&[], &mut dns_q[..]));
        let dhcp_h = (cfg.ipv4 == V4Mode::Dhcp).then(|| sockets.add(dhcpv4::Socket::new()));
        let eph = 49152 + (cfg.seed % 16000) as u16;
        NetStack {
            dev: Dev::new(link, cfg.mac),
            cfg,
            iface: None,
            sockets,
            tcp_h,
            udp_h,
            dns_h,
            dhcp_h,
            tcp: [TcpSlot::FREE; TCP_SLOTS],
            udp: [UdpSlot::FREE; UDP_SLOTS],
            dnsq: [DnsJob::FREE; DNS_SLOTS],
            owners: [None; OWNERS],
            phase: Phase::Down,
            now_ms: 0,
            dad_until: 0,
            dad: Dad::Off,
            eph,
            gateway4: None,
            dhcp_dns: None,
            dns_applied: AddrList::new(),
            link_losses: 0,
        }
    }

    /// Runs the stack: link up/down, DAD, packets, DHCP, timers. Call when the link has frames, a socket call
    /// changed state or `next_wakeup` passed.
    pub fn poll(&mut self, now_ms: u64) {
        self.now_ms = now_ms;
        let up = self.dev.link.up();
        match (self.phase, up) {
            (Phase::Down, true) => self.link_up(),
            (Phase::Dad | Phase::Running, false) => self.link_down(),
            _ => {}
        }
        match self.phase {
            Phase::Down => {}
            Phase::Dad => self.step_dad(),
            Phase::Running => self.step_running(),
        }
    }

    /// When `poll` should run next at the latest (None: only on events). Socket deadlines are checked on every
    /// poll, so a caller that polls at least every 100 ms meets them.
    pub fn next_wakeup(&mut self) -> Option<u64> {
        match self.phase {
            Phase::Down => None,
            Phase::Dad => Some(self.dad_until),
            Phase::Running => {
                let now = self.now_ms;
                let ts = Instant::from_millis(now as i64);
                let iface = self.iface.as_mut()?;
                let at = iface.poll_at(ts, &self.sockets).map_or(u64::MAX, |t| t.total_millis().max(0) as u64);
                Some(at.min(now.saturating_add(100)))
            }
        }
    }

    pub fn status(&self) -> Status {
        let mut s = Status {
            link_up: self.phase != Phase::Down,
            ipv4: None,
            gateway4: self.gateway4,
            link_local: None,
            global6: None,
            dad: self.dad,
            dns: self.dns_applied,
            scope_id: crate::LINK_SCOPE,
        };
        for c in self.iface.iter().flat_map(|i| i.ip_addrs()) {
            match c {
                IpCidr::Ipv4(c) => s.ipv4 = s.ipv4.or(Some((c.address(), c.prefix_len()))),
                IpCidr::Ipv6(c) if ra::link_local(self.cfg.mac) == c.address() => s.link_local = Some(c.address()),
                IpCidr::Ipv6(c) => s.global6 = s.global6.or(Some((c.address(), c.prefix_len()))),
            }
        }
        s
    }

    pub fn dropped_tx(&self) -> u32 {
        self.dev.tx_dropped
    }

    fn link_up(&mut self) {
        self.dev.dad_conflict = false;
        if self.cfg.ipv6 {
            let ll = ra::link_local(self.cfg.mac);
            self.dev.dad_target = Some(ll);
            let mut f = [0u8; 80];
            if let Some(n) = ra::dad_probe(self.cfg.mac, &ll, &mut f) {
                self.dev.send_raw(f.get(..n).unwrap_or(&[]));
            }
            self.dad = Dad::Probing;
            self.dad_until = self.now_ms.saturating_add(DAD_MS);
            self.phase = Phase::Dad;
        } else {
            self.dad = Dad::Off;
            self.start_running();
        }
    }

    fn step_dad(&mut self) {
        self.dev.drain(self.now_ms);
        if self.dev.dad_conflict {
            self.dad = Dad::Failed;
        } else if self.now_ms >= self.dad_until {
            self.dad = Dad::Done;
        } else {
            return;
        }
        self.dev.dad_target = None;
        self.start_running();
    }

    fn start_running(&mut self) {
        let v6 = self.dad == Dad::Done;
        let mut c = IfaceConfig::new(HardwareAddress::Ethernet(EthernetAddress(self.cfg.mac)));
        c.random_seed = self.cfg.seed;
        c.slaac = v6;
        let ts = Instant::from_millis(self.now_ms as i64);
        let mut iface = Interface::new(c, &mut self.dev, ts);
        iface.update_ip_addrs(|a| {
            if v6 {
                let _ = a.push(IpCidr::new(IpAddress::Ipv6(ra::link_local(self.cfg.mac)), 64));
            }
            if let V4Mode::Static { addr, prefix, .. } = self.cfg.ipv4 {
                let _ = a.push(IpCidr::Ipv4(Ipv4Cidr::new(addr, prefix)));
            }
        });
        if let V4Mode::Static { gateway: Some(g), .. } = self.cfg.ipv4 {
            let _ = iface.routes_mut().add_default_ipv4_route(g);
        }
        if let Some(h) = self.dhcp_h {
            self.sockets.get_mut::<dhcpv4::Socket>(h).reset();
        }
        self.gateway4 = match self.cfg.ipv4 {
            V4Mode::Static { gateway, .. } => gateway,
            _ => None,
        };
        self.dhcp_dns = match self.cfg.ipv4 {
            V4Mode::Static { dns, .. } => dns,
            _ => None,
        };
        self.dns_applied = AddrList::new();
        self.iface = Some(iface);
        self.phase = Phase::Running;
        self.refresh_dns_servers(true);
    }

    /// The link dropped (C6 reset, Wi-Fi loss): every address, lease, route and DNS server goes, every live socket
    /// aborts with `LinkLost` and stays until its owner releases it.
    fn link_down(&mut self) {
        self.link_losses = self.link_losses.wrapping_add(1);
        self.iface = None;
        self.phase = Phase::Down;
        self.dad = Dad::Off;
        self.dev.dad_target = None;
        self.dev.rdnss = Default::default();
        self.gateway4 = None;
        self.dhcp_dns = None;
        self.dns_applied = AddrList::new();
        self.sockets.get_mut::<dns::Socket>(self.dns_h).update_servers(&[]);
        self.abort_all_for_link_loss();
    }

    fn step_running(&mut self) {
        let ts = Instant::from_millis(self.now_ms as i64);
        if let Some(iface) = self.iface.as_mut() {
            for _ in 0..POLL_ROUNDS {
                if iface.poll(ts, &mut self.dev, &mut self.sockets) == PollResult::None {
                    break;
                }
            }
        }
        self.step_dhcp();
        self.dev.expire_rdnss(self.now_ms);
        self.refresh_dns_servers(false);
        self.step_tcp();
        self.step_dns();
        self.step_hosts();
    }

    fn step_dhcp(&mut self) {
        let (Some(h), Some(iface)) = (self.dhcp_h, self.iface.as_mut()) else { return };
        match self.sockets.get_mut::<dhcpv4::Socket>(h).poll() {
            Some(dhcpv4::Event::Configured(c)) => {
                iface.update_ip_addrs(|a| {
                    a.retain(|x| !matches!(x, IpCidr::Ipv4(_)));
                    let _ = a.push(IpCidr::Ipv4(c.address));
                });
                match c.router {
                    Some(r) => {
                        let _ = iface.routes_mut().add_default_ipv4_route(r);
                    }
                    None => {
                        iface.routes_mut().remove_default_ipv4_route();
                    }
                }
                self.gateway4 = c.router;
                self.dhcp_dns = c.dns_servers.first().copied();
            }
            Some(dhcpv4::Event::Deconfigured) => {
                iface.update_ip_addrs(|a| a.retain(|x| !matches!(x, IpCidr::Ipv4(_))));
                iface.routes_mut().remove_default_ipv4_route();
                self.gateway4 = None;
                self.dhcp_dns = None;
            }
            None => {}
        }
    }

    /// DNS servers: the DHCP or static one, then the RDNSS ones, in that order.
    fn refresh_dns_servers(&mut self, force: bool) {
        if !force && !self.dev.rdnss_changed && self.dns_applied.iter().next() == self.dhcp_dns.map(IpAddr::V4) {
            return;
        }
        self.dev.rdnss_changed = false;
        let mut l = AddrList::new();
        if let Some(a) = self.dhcp_dns {
            l.push(IpAddr::V4(a));
        }
        for r in self.dev.rdnss.iter().flatten() {
            l.push(IpAddr::V6(r.addr));
        }
        if l != self.dns_applied || force {
            let mut v = [IpAddress::Ipv4(Ipv4Addr::UNSPECIFIED); crate::types::ADDR_MAX];
            let mut n = 0;
            for (slot, a) in v.iter_mut().zip(l.iter()) {
                *slot = a.into();
                n += 1;
            }
            self.sockets.get_mut::<dns::Socket>(self.dns_h).update_servers(v.get(..n).unwrap_or(&[]));
            self.dns_applied = l;
        }
    }

    pub(crate) fn next_port(&mut self) -> u16 {
        self.eph = if self.eph >= 65534 { 49152 } else { self.eph + 1 };
        self.eph
    }

    pub(crate) fn have_v4(&self) -> bool {
        self.iface.as_ref().is_some_and(|i| i.ipv4_addr().is_some())
    }

    pub(crate) fn have_global6(&self) -> bool {
        self.status().global6.is_some()
    }

    pub(crate) fn have_ll6(&self) -> bool {
        self.iface.as_ref().is_some_and(|i| i.ipv6_addr().is_some())
    }

    pub(crate) fn usable(&self, a: &IpAddr) -> bool {
        match a {
            IpAddr::V4(_) => self.have_v4(),
            IpAddr::V6(v) => {
                let ll = v.segments().first().is_some_and(|s| s & 0xffc0 == 0xfe80);
                self.have_global6() || (ll && self.have_ll6())
            }
        }
    }
}
