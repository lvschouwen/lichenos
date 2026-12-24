//! The scripted far end: a second smoltcp interface (TCP/UDP echo, DNS, DHCP server) plus hand-built router
//! advertisements (with RDNSS) and a DAD defender. TCP is never hand-rolled.

use core::net::{Ipv4Addr, Ipv6Addr};
use std::cell::RefCell;
use std::rc::Rc;
use std::string::String;
use std::vec;
use std::vec::Vec;

use smoltcp::iface::{Config as IfCfg, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{tcp, udp, udp::UdpMetadata};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::*;

use super::wire::W;

pub const PEER_MAC: [u8; 6] = [2, 0, 0, 0, 0, 1];
pub const HOST_MAC: [u8; 6] = [2, 0, 0, 0, 0, 2];
pub const ROUTER4: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
pub const LEASE4: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 50);
/// Reachable only through the router (off-link): exercises the default route.
pub const REMOTE4: Ipv4Addr = Ipv4Addr::new(10, 9, 0, 9);
pub const REMOTE6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 9, 0, 0, 0, 0, 9);
pub const ROUTER6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 1, 0, 0, 0, 0, 1);
pub const PREFIX6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 1, 0, 0, 0, 0, 0);

pub fn peer_ll() -> Ipv6Addr {
    crate::ra::link_local(PEER_MAC)
}

pub struct PeerCfg {
    pub v4: bool,
    pub v6: bool,
    pub dhcp: bool,
    pub rdnss: Option<Ipv6Addr>,
    pub rdnss_life: u32,
    pub dad_conflict: bool,
    pub dns: Vec<(&'static str, Option<Ipv4Addr>, Option<Ipv6Addr>)>,
    /// NTP servers the DHCP server offers (option 42), as raw option bytes.
    pub ntp: Vec<u8>,
    /// An NTP server on UDP 123 (and a decoy on 124), and how it answers.
    pub ntp_server: Option<NtpScript>,
    /// The server on this address tells another time: its UTC when the lab clock reads zero.
    pub ntp_other: Option<(Ipv4Addr, u64)>,
    /// DHCP lease, router-advertised prefix valid time (seconds): short ones let a test see them run out.
    pub lease_secs: u32,
    pub ra_valid_secs: u32,
    pub router_secs: u32,
    /// TCP echo sockets, and the bytes each buffers per direction.
    pub echo: usize,
    pub echo_buf: usize,
    /// The router option of the DHCP reply.
    pub router: Option<Ipv4Addr>,
}

/// How the scripted NTP server answers a request (`timesync` tests).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NtpMode {
    Good,
    /// A transmit time of zero.
    ZeroTime,
    /// Stratum 0 with the code `RATE`.
    Kod,
    /// Echoes another origin timestamp than the request's.
    WrongOrigin,
    Stratum16,
    /// Never answers.
    Silent,
    /// A good answer from port 124 first (an answer from a source that was not asked), then the real one.
    Decoy,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct NtpScript {
    pub mode: NtpMode,
    /// The server's UTC (µs since the Unix epoch) when the lab clock reads zero; it runs with the lab clock.
    pub utc_at_zero_us: u64,
}

fn ntp_ts(unix_us: u64) -> u64 {
    let secs = unix_us / 1_000_000 + 2_208_988_800;
    let frac = ((unix_us % 1_000_000) << 32) / 1_000_000;
    ((secs & 0xFFFF_FFFF) << 32) | frac
}

impl Default for PeerCfg {
    fn default() -> Self {
        PeerCfg {
            v4: true,
            v6: true,
            dhcp: true,
            rdnss: None,
            rdnss_life: 600,
            dad_conflict: false,
            dns: Vec::new(),
            ntp: Vec::new(),
            ntp_server: None,
            ntp_other: None,
            lease_secs: 3600,
            ra_valid_secs: 86400,
            router_secs: 1800,
            echo: 3,
            echo_buf: 4096,
            router: Some(ROUTER4),
        }
    }
}

struct PDev {
    wire: W,
    seen: Rc<RefCell<Vec<Vec<u8>>>>,
}
struct PRx(Vec<u8>);
struct PTx(W);

impl RxToken for PRx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}
impl TxToken for PTx {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0u8; len];
        let r = f(&mut b);
        let mut w = self.0.borrow_mut();
        if w.up {
            w.to_host.push_back(b);
        }
        r
    }
}
impl Device for PDev {
    type RxToken<'a> = PRx;
    type TxToken<'a> = PTx;
    fn receive(&mut self, _t: Instant) -> Option<(PRx, PTx)> {
        let f = self.wire.borrow_mut().to_peer.pop_front()?;
        self.seen.borrow_mut().push(f.clone());
        Some((PRx(f), PTx(self.wire.clone())))
    }
    fn transmit(&mut self, _t: Instant) -> Option<PTx> {
        Some(PTx(self.wire.clone()))
    }
    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1514;
        c
    }
}

pub struct Peer {
    cfg: PeerCfg,
    wire: W,
    dev: PDev,
    iface: Interface,
    sockets: SocketSet<'static>,
    echo: Vec<SocketHandle>,
    udp_echo: SocketHandle,
    udp_dns: SocketHandle,
    udp_dhcp: SocketHandle,
    udp_ntp: SocketHandle,
    udp_decoy: SocketHandle,
    now_ms: u64,
    /// NTP requests served.
    pub ntp_seen: u32,
    /// Those of them sent to `ntp_other`'s address.
    pub ntp_other_seen: u32,
    /// Every request that arrived, answered or not.
    pub ntp_requests: u32,
    /// Peer-initiated connections (incoming-socket test).
    pub clients: Vec<SocketHandle>,
    seen: Rc<RefCell<Vec<Vec<u8>>>>,
    ra_pending: bool,
    pub rs_seen: u32,
    pub dad_probes_seen: u32,
}

fn tcp_sock(buf: usize) -> tcp::Socket<'static> {
    tcp::Socket::new(tcp::SocketBuffer::new(vec![0; buf]), tcp::SocketBuffer::new(vec![0; buf]))
}

fn udp_sock(port: u16) -> udp::Socket<'static> {
    let mut s = udp::Socket::new(
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
    );
    s.bind(port).unwrap();
    s
}

impl Peer {
    pub fn new(cfg: PeerCfg, wire: W) -> Peer {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut dev = PDev { wire: wire.clone(), seen: seen.clone() };
        let mut c = IfCfg::new(HardwareAddress::Ethernet(EthernetAddress(PEER_MAC)));
        c.random_seed = 7;
        let mut iface = Interface::new(c, &mut dev, Instant::from_millis(0));
        iface.update_ip_addrs(|a| {
            if cfg.v4 {
                a.push(IpCidr::new(ROUTER4.into(), 24)).unwrap();
                a.push(IpCidr::new(REMOTE4.into(), 24)).unwrap();
            }
            if cfg.v6 {
                a.push(IpCidr::new(peer_ll().into(), 64)).unwrap();
                a.push(IpCidr::new(ROUTER6.into(), 64)).unwrap();
                a.push(IpCidr::new(REMOTE6.into(), 64)).unwrap();
            }
        });
        let mut sockets = SocketSet::new(Vec::new());
        let echo = (0..cfg.echo).map(|_| sockets.add(tcp_sock(cfg.echo_buf))).collect();
        let udp_echo = sockets.add(udp_sock(7));
        let udp_dns = sockets.add(udp_sock(53));
        let udp_dhcp = sockets.add(udp_sock(67));
        let udp_ntp = sockets.add(udp_sock(123));
        let udp_decoy = sockets.add(udp_sock(124));
        Peer {
            cfg,
            wire,
            dev,
            iface,
            sockets,
            echo,
            udp_echo,
            udp_dns,
            udp_dhcp,
            udp_ntp,
            udp_decoy,
            now_ms: 0,
            ntp_seen: 0,
            ntp_other_seen: 0,
            ntp_requests: 0,
            clients: Vec::new(),
            seen,
            ra_pending: false,
            rs_seen: 0,
            dad_probes_seen: 0,
        }
    }

    pub fn step(&mut self, now: u64) {
        let ts = Instant::from_millis(now as i64);
        self.iface.poll(ts, &mut self.dev, &mut self.sockets);
        self.inspect();
        self.serve_tcp();
        self.now_ms = now;
        self.serve_udp();
        self.serve_ntp();
        self.serve_dhcp();
        self.iface.poll(ts, &mut self.dev, &mut self.sockets);
        if self.ra_pending {
            self.ra_pending = false;
            self.send_ra();
        }
    }

    /// Raw-frame duties of the router: answer solicitations, defend addresses.
    fn inspect(&mut self) {
        let frames: Vec<Vec<u8>> = self.seen.borrow_mut().drain(..).collect();
        for f in frames {
            let Some((src, icmp)) = icmp6(&f) else { continue };
            match icmp.first() {
                Some(133) => {
                    self.rs_seen += 1;
                    self.ra_pending = true;
                }
                Some(135) if src.is_unspecified() => {
                    self.dad_probes_seen += 1;
                    let target = Ipv6Addr::from(<[u8; 16]>::try_from(&icmp[8..24]).unwrap());
                    if self.cfg.dad_conflict && self.cfg.v6 {
                        self.send_na(target);
                    }
                }
                _ => {}
            }
        }
    }

    fn put6(&self, dst_mac: [u8; 6], src: Ipv6Addr, dst: Ipv6Addr, mut icmp: Vec<u8>) {
        Icmpv6Packet::new_unchecked(&mut icmp[..]).fill_checksum(&src, &dst);
        let mut f = vec![0u8; 14 + 40 + icmp.len()];
        let mut e = EthernetFrame::new_unchecked(&mut f[..]);
        e.set_src_addr(EthernetAddress(PEER_MAC));
        e.set_dst_addr(EthernetAddress(dst_mac));
        e.set_ethertype(EthernetProtocol::Ipv6);
        let ip = Ipv6Repr {
            src_addr: src,
            dst_addr: dst,
            next_header: IpProtocol::Icmpv6,
            payload_len: icmp.len(),
            hop_limit: 255,
        };
        let mut p = Ipv6Packet::new_unchecked(e.payload_mut());
        ip.emit(&mut p);
        p.payload_mut().copy_from_slice(&icmp);
        self.wire.borrow_mut().to_host.push_back(f);
    }

    fn emit_icmp(repr: &Icmpv6Repr) -> Vec<u8> {
        let mut b = vec![0u8; repr.buffer_len()];
        let any = Ipv6Addr::UNSPECIFIED;
        repr.emit(&any, &any, &mut Icmpv6Packet::new_unchecked(&mut b[..]), &ChecksumCapabilities::default());
        b
    }

    /// The DHCP server answers (or stops answering).
    pub fn set_dhcp(&mut self, on: bool) {
        self.cfg.dhcp = on;
    }

    /// An unsolicited router advertisement at the next step (what a real router sends every few minutes).
    pub fn send_ra_soon(&mut self) {
        self.ra_pending = true;
    }

    fn send_ra(&self) {
        if !self.cfg.v6 {
            return;
        }
        let repr = Icmpv6Repr::Ndisc(NdiscRepr::RouterAdvert {
            hop_limit: 64,
            flags: NdiscRouterFlags::empty(),
            router_lifetime: Duration::from_secs(u64::from(self.cfg.router_secs)),
            reachable_time: Duration::from_millis(0),
            retrans_time: Duration::from_millis(0),
            lladdr: Some(EthernetAddress(PEER_MAC).into()),
            mtu: None,
            prefix_info: Some(NdiscPrefixInformation {
                prefix_len: 64,
                flags: NdiscPrefixInfoFlags::ON_LINK | NdiscPrefixInfoFlags::ADDRCONF,
                valid_lifetime: Duration::from_secs(u64::from(self.cfg.ra_valid_secs)),
                preferred_lifetime: Duration::from_secs(14400.min(u64::from(self.cfg.ra_valid_secs))),
                prefix: PREFIX6,
            }),
        });
        let mut icmp = Self::emit_icmp(&repr);
        if let Some(s) = self.cfg.rdnss {
            icmp.extend_from_slice(&[25, 3, 0, 0]);
            icmp.extend_from_slice(&self.cfg.rdnss_life.to_be_bytes());
            icmp.extend_from_slice(&s.octets());
        }
        let all_nodes = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
        self.put6([0x33, 0x33, 0, 0, 0, 1], peer_ll(), all_nodes, icmp);
    }

    fn send_na(&self, target: Ipv6Addr) {
        let repr = Icmpv6Repr::Ndisc(NdiscRepr::NeighborAdvert {
            flags: NdiscNeighborFlags::OVERRIDE,
            target_addr: target,
            lladdr: Some(EthernetAddress(PEER_MAC).into()),
        });
        let all_nodes = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
        self.put6([0x33, 0x33, 0, 0, 0, 1], target, all_nodes, Self::emit_icmp(&repr));
    }

    fn serve_tcp(&mut self) {
        let hs: Vec<_> = self.echo.clone();
        for h in hs {
            let s = self.sockets.get_mut::<tcp::Socket>(h);
            if !s.is_open() {
                s.listen(7).unwrap();
            }
            let room = s.send_capacity() - s.send_queue();
            if s.can_recv() && s.can_send() {
                let mut buf = [0u8; 1024];
                let n = s.recv_slice(&mut buf[..room.min(1024)]).unwrap();
                s.send_slice(&buf[..n]).unwrap();
            }
            if !s.may_recv() && s.may_send() {
                s.close();
            }
        }
    }

    /// Established connections on the echo sockets (the owner-kill test expects them to vanish).
    pub fn established(&mut self) -> usize {
        let hs = self.echo.clone();
        hs.iter().filter(|h| self.sockets.get::<tcp::Socket>(**h).state() == tcp::State::Established).count()
    }

    /// Peer-initiated connection to the host.
    pub fn connect_to_host(&mut self, dst: IpAddress, port: u16, local: u16) -> SocketHandle {
        let h = self.sockets.add(tcp_sock(4096));
        let cx = self.iface.context();
        self.sockets.get_mut::<tcp::Socket>(h).connect(cx, (dst, port), local).unwrap();
        self.clients.push(h);
        h
    }

    pub fn client(&mut self, h: SocketHandle) -> &mut tcp::Socket<'static> {
        self.sockets.get_mut::<tcp::Socket>(h)
    }

    fn serve_udp(&mut self) {
        let mut buf = [0u8; 1500];
        let s = self.sockets.get_mut::<udp::Socket>(self.udp_echo);
        while let Ok((n, meta)) = s.recv_slice(&mut buf) {
            let _ = s.send_slice(&buf[..n], meta);
        }
        let mut reply: Vec<(Vec<u8>, UdpMetadata)> = Vec::new();
        let s = self.sockets.get_mut::<udp::Socket>(self.udp_dns);
        while let Ok((n, meta)) = s.recv_slice(&mut buf) {
            if let Some(r) = dns_answer(&self.cfg.dns, &buf[..n]) {
                reply.push((r, meta));
            }
        }
        for (r, m) in reply {
            let _ = s.send_slice(&r, m);
        }
    }

    fn serve_ntp(&mut self) {
        let Some(script) = self.cfg.ntp_server else { return };
        let mut buf = [0u8; 128];
        let mut out: Vec<(Vec<u8>, UdpMetadata, bool)> = Vec::new();
        let s = self.sockets.get_mut::<udp::Socket>(self.udp_ntp);
        while let Ok((n, meta)) = s.recv_slice(&mut buf) {
            self.ntp_requests += u32::from(n >= 48);
            if n < 48 || script.mode == NtpMode::Silent {
                continue;
            }
            self.ntp_seen += 1;
            let other = self.cfg.ntp_other.filter(|(a, _)| meta.local_address == Some((*a).into()));
            self.ntp_other_seen += u32::from(other.is_some());
            let now = other.map_or(script.utc_at_zero_us, |(_, utc)| utc) + self.now_ms * 1000;
            let mut p = [0u8; 48];
            p[0] = 0b00_100_100;
            p[1] = 2;
            p[24..32].copy_from_slice(&buf[40..48]);
            p[32..40].copy_from_slice(&ntp_ts(now).to_be_bytes());
            p[40..48].copy_from_slice(&ntp_ts(now).to_be_bytes());
            match script.mode {
                NtpMode::ZeroTime => p[40..48].fill(0),
                NtpMode::Kod => {
                    p[1] = 0;
                    p[12..16].copy_from_slice(b"RATE");
                }
                NtpMode::WrongOrigin => p[31] ^= 1,
                NtpMode::Stratum16 => p[1] = 16,
                NtpMode::Decoy => out.push((p.to_vec(), meta, true)),
                NtpMode::Good | NtpMode::Silent => {}
            }
            out.push((p.to_vec(), meta, false));
        }
        for (r, m, decoy) in out {
            let h = if decoy { self.udp_decoy } else { self.udp_ntp };
            let _ = self.sockets.get_mut::<udp::Socket>(h).send_slice(&r, m);
        }
    }

    fn serve_dhcp(&mut self) {
        if !self.cfg.dhcp {
            return;
        }
        let mut buf = [0u8; 1500];
        let s = self.sockets.get_mut::<udp::Socket>(self.udp_dhcp);
        while let Ok((n, _)) = s.recv_slice(&mut buf) {
            let Ok(pkt) = DhcpPacket::new_checked(&buf[..n]) else { continue };
            let Ok(req) = DhcpRepr::parse(&pkt) else { continue };
            let kind = match req.message_type {
                DhcpMessageType::Discover => DhcpMessageType::Offer,
                DhcpMessageType::Request => DhcpMessageType::Ack,
                _ => continue,
            };
            let opt = [DhcpOption { kind: 42, data: &self.cfg.ntp }];
            let rep = DhcpRepr {
                message_type: kind,
                transaction_id: req.transaction_id,
                secs: 0,
                client_hardware_address: req.client_hardware_address,
                client_ip: Ipv4Addr::UNSPECIFIED,
                your_ip: LEASE4,
                server_ip: ROUTER4,
                router: self.cfg.router,
                subnet_mask: Some(Ipv4Addr::new(255, 255, 255, 0)),
                relay_agent_ip: Ipv4Addr::UNSPECIFIED,
                broadcast: true,
                requested_ip: None,
                client_identifier: None,
                server_identifier: Some(ROUTER4),
                parameter_request_list: None,
                dns_servers: Some(heapless::Vec::from_slice(&[ROUTER4]).unwrap()),
                max_size: None,
                lease_duration: Some(self.cfg.lease_secs),
                renew_duration: None,
                rebind_duration: None,
                additional_options: if self.cfg.ntp.is_empty() { &[] } else { &opt },
            };
            let mut out = vec![0u8; rep.buffer_len()];
            rep.emit(&mut DhcpPacket::new_unchecked(&mut out[..])).unwrap();
            let dst = IpEndpoint::new(Ipv4Addr::BROADCAST.into(), 68);
            let _ = s.send_slice(&out, dst);
        }
    }
}

fn icmp6(f: &[u8]) -> Option<(Ipv6Addr, Vec<u8>)> {
    let e = EthernetFrame::new_checked(f).ok()?;
    if e.ethertype() != EthernetProtocol::Ipv6 {
        return None;
    }
    let p = Ipv6Packet::new_checked(e.payload()).ok()?;
    (p.next_header() == IpProtocol::Icmpv6).then(|| (p.src_addr(), p.payload().to_vec()))
}

fn dns_answer(db: &[(&'static str, Option<Ipv4Addr>, Option<Ipv6Addr>)], q: &[u8]) -> Option<Vec<u8>> {
    let mut name = String::new();
    let mut i = 12;
    while *q.get(i)? != 0 {
        let l = usize::from(q[i]);
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(core::str::from_utf8(q.get(i + 1..i + 1 + l)?).ok()?);
        i += 1 + l;
    }
    let qtype = u16::from_be_bytes([q[i + 1], q[i + 2]]);
    let end = i + 5;
    let rec = db.iter().find(|r| r.0 == name);
    let mut out = q[..2].to_vec();
    let rcode = if rec.is_some() { 0 } else { 3 };
    out.extend_from_slice(&[0x81, 0x80 | rcode, 0, 1]);
    let rdata: Option<Vec<u8>> = match (qtype, rec) {
        (1, Some(r)) => r.1.map(|a| a.octets().to_vec()),
        (28, Some(r)) => r.2.map(|a| a.octets().to_vec()),
        _ => None,
    };
    out.extend_from_slice(&[0, u8::from(rdata.is_some()), 0, 0, 0, 0]);
    out.extend_from_slice(&q[12..end]);
    if let Some(d) = rdata {
        out.extend_from_slice(&[0xc0, 0x0c, (qtype >> 8) as u8, qtype as u8, 0, 1, 0, 0, 0, 60, 0, d.len() as u8]);
        out.extend_from_slice(&d);
    }
    Some(out)
}
