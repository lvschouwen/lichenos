//! The stack proper: storage, bring-up (DAD, DHCPv4, SLAAC), link loss and the poll loop.

use core::net::{IpAddr, Ipv4Addr};

use smoltcp::iface::{Config as IfaceConfig, Interface, PollResult, Route, SocketHandle, SocketSet, SocketStorage};
use smoltcp::socket::{dhcpv4, dns, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Cidr};

use crate::dev::{Dev, Link};
use crate::dnsq::DnsJob;
use crate::ra;
use crate::socks::{Owner, TcpSlot, UdpSlot};
use crate::storage::{Aux, Buffers, Class, DNS_SLOTS, MAX_TCP, MAX_UDP};
use crate::types::{AddrList, Dad, Status};

pub const OWNERS: usize = 6;
/// Owner slots the socket service gives its clients; the last one is the service's own (the time sync, `timesync`).
pub const CLIENT_OWNERS: usize = OWNERS - 1;
/// The service's own owner slot: no client ever holds it.
pub const SERVICE_OWNER: crate::types::OwnerId = crate::types::OwnerId(CLIENT_OWNERS as u8);
/// Duplicate address detection: one probe, one second (RFC 4862 defaults).
const DAD_MS: u64 = 1000;
/// Event-loop bound per `poll`: smoltcp reports a change per packet processed.
const POLL_ROUNDS: usize = 16;
/// The bounds of `NetStack::sleep_ms`. Frames and requests wake the service themselves (#986); once a second is for what only
/// a look finds (the time sync's schedule, an expired DNS server).
pub const IDLE_MS: u64 = 1_000;
pub const REST_MS: u64 = 5;
/// How soon the next look comes while something is under way and no timer names a moment for it.
pub const LOOK_MS: u64 = 20;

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

/// Options the DHCP client asks for: subnet mask, router, DNS servers and NTP servers.
const DHCP_REQUEST: &[u8] = &[1, 3, 6, NTP_OPTION];
const NTP_OPTION: u8 = 42;

/// An address one host can have. A DHCP server may name anything, and smoltcp panics on a gateway that is not one.
fn is_host4(a: &Ipv4Addr) -> bool {
    !(a.is_unspecified() || a.is_loopback() || a.is_multicast() || a.is_broadcast())
}

/// The gateway of a lease. smoltcp keeps the routes of both families in one small table: when advertisements (from any
/// number of routers, true or not) have filled it, the first of theirs makes room: smoltcp uses the last of equal routes, so
/// the first is not in use, and it puts a router that is still valid back itself when another one goes.
fn set_gateway4(iface: &mut Interface, gateway: Option<Ipv4Addr>) {
    iface.routes_mut().remove_default_ipv4_route();
    let Some(g) = gateway else { return };
    iface.routes_mut().update(|t| {
        if t.is_full() {
            t.remove(0);
        }
        let _ = t.push(Route::new_ipv4_gateway(g));
    });
}

/// Lets smoltcp bring its table up to date with the advertised routers, with the IPv4 gateway out of it for that moment:
/// smoltcp 0.14 adds no IPv6 router to a table that holds an IPv4 route (`sync_slaac_state`), so a lease that came before
/// the first advertisement would leave IPv6 without a way out. `poll` does this first of all, and then finds it done.
fn sync_routers(iface: &mut Interface, ts: Instant, gateway: Option<Ipv4Addr>) {
    iface.routes_mut().remove_default_ipv4_route();
    iface.poll_maintenance(ts);
    set_gateway4(iface, gateway);
}

/// The NTP servers of a DHCP reply (option 42: a list of IPv4 addresses). Whole addresses only, and only ones a client
/// can use.
fn ntp_servers(p: &smoltcp::wire::DhcpPacket<&[u8]>) -> AddrList {
    let mut l = AddrList::new();
    for o in p.options().filter(|o| o.kind == NTP_OPTION) {
        for q in o.data.as_chunks::<4>().0 {
            let a = Ipv4Addr::from(*q);
            if is_host4(&a) {
                l.push(IpAddr::V4(a));
            }
        }
    }
    l
}

pub struct NetStack<'a, L: Link> {
    pub(crate) cfg: Config,
    pub(crate) dev: Dev<L>,
    pub(crate) iface: Option<Interface>,
    pub(crate) sockets: SocketSet<'a>,
    pub(crate) class: Class,
    pub(crate) tcp_h: [Option<SocketHandle>; MAX_TCP],
    pub(crate) udp_h: [Option<SocketHandle>; MAX_UDP],
    pub(crate) dns_h: SocketHandle,
    dhcp_h: Option<SocketHandle>,
    pub(crate) tcp: [TcpSlot; MAX_TCP],
    pub(crate) udp: [UdpSlot; MAX_UDP],
    pub(crate) dnsq: [DnsJob; DNS_SLOTS],
    pub(crate) owners: [Option<Owner>; OWNERS],
    pub(crate) phase: Phase,
    pub(crate) now_ms: u64,
    dad_until: u64,
    dad: Dad,
    pub(crate) eph: u16,
    gateway4: Option<Ipv4Addr>,
    dhcp_dns: Option<Ipv4Addr>,
    dhcp_ntp: AddrList,
    dns_applied: AddrList,
    /// A global IPv6 address was held at the last poll (its loss takes the v6 connections down).
    had_global6: bool,
    /// How often the link went down under live state (tests and diagnostics).
    pub link_losses: u32,
}

impl<'a, L: Link> NetStack<'a, L> {
    /// Builds a stack of `class`: socket buffers are carved from `arena` (at least `class.arena_bytes()`), `aux` and
    /// `slots` (at least `class.socket_slots()` long) are the typed state. `Error::NoSlot` when they do not fit.
    pub fn new(
        link: L,
        cfg: Config,
        class: Class,
        arena: &'a mut [u8],
        aux: &'a mut Aux,
        slots: &'a mut [SocketStorage<'a>],
    ) -> Result<Self, crate::types::Error> {
        if slots.len() < class.socket_slots() {
            return Err(crate::types::Error::NoSlot);
        }
        let Buffers { tcp_rx, tcp_tx, udp_rx, udp_tx } = Buffers::carve(arena, class)?;
        let Aux { udp_rx_meta, udp_tx_meta, dns_q, dhcp_rx } = aux;
        let mut sockets = SocketSet::new(slots);
        let mut tcp_bufs = tcp_rx.into_iter().zip(tcp_tx);
        let tcp_h = core::array::from_fn(|i| {
            let (r, t) = tcp_bufs.next()?;
            (i < class.tcp).then(|| sockets.add(tcp::Socket::new(tcp::SocketBuffer::new(r), tcp::SocketBuffer::new(t))))
        });
        let mut udp_bufs = udp_rx_meta.iter_mut().zip(udp_tx_meta.iter_mut()).zip(udp_rx.into_iter().zip(udp_tx));
        let udp_h = core::array::from_fn(|i| {
            let ((rm, tm), (rb, tb)) = udp_bufs.next()?;
            (i < class.udp).then(|| {
                sockets.add(udp::Socket::new(
                    udp::PacketBuffer::new(&mut rm[..], rb),
                    udp::PacketBuffer::new(&mut tm[..], tb),
                ))
            })
        });
        let dns_h = sockets.add(dns::Socket::new(&[], &mut dns_q[..]));
        let dhcp_h = (cfg.ipv4 == V4Mode::Dhcp).then(|| {
            let mut d = dhcpv4::Socket::new();
            // option 42 is not in smoltcp's own list; the kept reply lets `step_dhcp` read it
            d.set_parameter_request_list(DHCP_REQUEST);
            d.set_receive_packet_buffer(&mut dhcp_rx[..]);
            sockets.add(d)
        });
        let eph = 49152 + (cfg.seed % 16000) as u16;
        Ok(NetStack {
            dev: Dev::new(link, cfg.mac),
            class,
            cfg,
            iface: None,
            sockets,
            tcp_h,
            udp_h,
            dns_h,
            dhcp_h,
            tcp: [TcpSlot::FREE; MAX_TCP],
            udp: [UdpSlot::FREE; MAX_UDP],
            dnsq: [DnsJob::FREE; DNS_SLOTS],
            owners: [None; OWNERS],
            phase: Phase::Down,
            now_ms: 0,
            dad_until: 0,
            dad: Dad::Off,
            eph,
            gateway4: None,
            dhcp_dns: None,
            dhcp_ntp: AddrList::new(),
            dns_applied: AddrList::new(),
            had_global6: false,
            link_losses: 0,
        })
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

    /// The time, for the deadlines of a request that ended the sleep: the last `poll` may be a second old.
    pub fn at(&mut self, now_ms: u64) {
        self.now_ms = now_ms;
    }

    /// When `poll` should run next at the latest (None: only on events): smoltcp's timers and our own deadlines. What has
    /// no moment of its own here (the lifetime of an advertised DNS server) waits for the caller's next look anyway.
    ///
    /// Only a time to come (or 0, "now") counts as a timer's. A time in the past is no reason to look every `REST_MS`: `poll`
    /// has just done what was due. Without a timer the sockets decide: `LOOK_MS` while one has something under way.
    pub fn next_wakeup(&mut self) -> Option<u64> {
        match self.phase {
            Phase::Down => None,
            Phase::Dad => Some(self.dad_until),
            Phase::Running => {
                let ts = Instant::from_millis(self.now_ms as i64);
                let timers = self.iface.as_mut()?.poll_at(ts, &self.sockets).map(|t| t.total_millis().max(0) as u64);
                let timers = timers
                    .filter(|&t| t == 0 || t > self.now_ms)
                    .or_else(|| self.under_way().then(|| self.now_ms.saturating_add(LOOK_MS)));
                [timers, self.tcp_deadline(), self.dns_deadline()].into_iter().flatten().min()
            }
        }
    }

    /// How long the service may sleep when no frame and no request wakes it: until `next_wakeup`, at most `IDLE_MS`, and at
    /// least `REST_MS`, so that a timer that stays due does not keep the processor busy.
    pub fn sleep_ms(&mut self, now_ms: u64) -> u64 {
        self.next_wakeup().map_or(IDLE_MS, |at| at.saturating_sub(now_ms)).clamp(REST_MS, IDLE_MS)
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
            ntp: self.dhcp_ntp,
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

    /// The link, for the caller that drives it (the kernel link adapter's `refresh`).
    pub fn dev_link(&mut self) -> &mut L {
        &mut self.dev.link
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
        self.dhcp_ntp = AddrList::new();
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
        // another network, other paths
        self.dev.pmtu.clear();
        self.gateway4 = None;
        self.dhcp_dns = None;
        self.dhcp_ntp = AddrList::new();
        self.dns_applied = AddrList::new();
        self.had_global6 = false;
        self.dev.egress.allow_all();
        self.sockets.get_mut::<dns::Socket>(self.dns_h).update_servers(&[]);
        self.abort_all_for_link_loss();
    }

    fn step_running(&mut self) {
        let ts = Instant::from_millis(self.now_ms as i64);
        if let Some(iface) = self.iface.as_mut() {
            for _ in 0..POLL_ROUNDS {
                sync_routers(iface, ts, self.gateway4);
                if iface.poll(ts, &mut self.dev, &mut self.sockets) == PollResult::None {
                    break;
                }
            }
        }
        self.step_dhcp();
        self.step_global6();
        self.dev.expire_rdnss(self.now_ms);
        self.refresh_dns_servers(false);
        self.step_unreachable();
        self.step_tcp();
        self.step_dns();
        self.step_hosts();
    }

    fn step_dhcp(&mut self) {
        let (Some(h), Some(iface)) = (self.dhcp_h, self.iface.as_mut()) else { return };
        match self.sockets.get_mut::<dhcpv4::Socket>(h).poll() {
            Some(dhcpv4::Event::Configured(c)) => {
                // a lease that moved the address strands the connections made from the old one
                let addr = c.address.address();
                let moved = iface.ipv4_addr().is_some_and(|old| old != c.address.address());
                iface.update_ip_addrs(|a| {
                    a.retain(|x| !matches!(x, IpCidr::Ipv4(_)));
                    let _ = a.push(IpCidr::Ipv4(c.address));
                });
                self.gateway4 = c.router.filter(is_host4);
                set_gateway4(iface, self.gateway4);
                self.dhcp_dns = c.dns_servers.iter().copied().find(is_host4);
                self.dhcp_ntp = c.packet.as_ref().map_or_else(AddrList::new, ntp_servers);
                if moved {
                    self.abort_family(true);
                }
                self.dev.egress.allow(IpAddr::V4(addr));
            }
            Some(dhcpv4::Event::Deconfigured) => {
                iface.update_ip_addrs(|a| a.retain(|x| !matches!(x, IpCidr::Ipv4(_))));
                iface.routes_mut().remove_default_ipv4_route();
                self.gateway4 = None;
                self.dhcp_dns = None;
                self.dhcp_ntp = AddrList::new();
                // the lease is gone: connections over it can no longer work, and the client is already discovering again
                self.abort_family(true);
            }
            None => {}
        }
    }

    /// The global IPv6 address went away (the prefix's valid lifetime ran out with no new advertisement): connections to
    /// global peers go down; link-local ones and the sockets themselves stay, and an advertisement brings it back.
    fn step_global6(&mut self) {
        let now = self.have_global6();
        if self.had_global6 && !now {
            self.abort_family(false);
        }
        if now && !self.had_global6 {
            self.dev.egress.allow_all();
        }
        self.had_global6 = now;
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
