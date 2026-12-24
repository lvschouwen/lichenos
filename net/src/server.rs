//! The service half of the socket ABI (`lichen_abi::svc::net`): decodes a request, checks the caller's kernel-attested
//! capabilities, runs it on the [`NetStack`] for the caller's owner slot and encodes the reply. Pure logic over byte
//! messages, so the U-mode process around it is only the IPC loop (receive, `Server::serve`, reply, and
//! `Server::closed` when a client's connection ends).

use lichen_abi::err;
use lichen_abi::manifest::{cap, permits};
use lichen_abi::msg::{self, Header, Kind, MSG_MAX};
use lichen_abi::svc::id;
use lichen_abi::svc::net as wire;
use lichen_abi::svc::net::{op, Reply, Request};

use crate::dev::Link;
use crate::stack::{NetStack, CLIENT_OWNERS};
use crate::types::*;

/// The errno a service error is reported as (Linux numbers, `lichen_abi::err`).
pub const fn errno(e: Error) -> isize {
    match e {
        Error::NoOwner | Error::Denied => err::EPERM,
        Error::Quota | Error::NoSlot => err::ENOMEM,
        Error::Stale => err::EBADF,
        Error::Family => err::EAFNOSUPPORT,
        Error::NoRoute => err::ENETUNREACH,
        Error::State | Error::Invalid => err::EINVAL,
        Error::WouldBlock => err::EAGAIN,
        Error::Eof => err::EPIPE,
        Error::LinkLost => err::ENETDOWN,
        Error::Refused => err::ECONNREFUSED,
        Error::Reset => err::ECONNRESET,
        Error::TimedOut => err::ETIMEDOUT,
        Error::NoDns => err::EHOSTUNREACH,
        Error::NotFound => err::ENOENT,
    }
}

/// What the kernel-attested capability bits allow a client to do in the stack.
pub const fn caps_of(out_caps: u32) -> Caps {
    let mut c = 0;
    if out_caps & cap::NET != 0 {
        c |= Caps::CONNECT.0 | Caps::UDP.0;
    }
    if out_caps & cap::NET_LISTEN != 0 {
        c |= Caps::LISTEN.0;
    }
    Caps(c)
}

fn family(f: wire::Family) -> Family {
    match f {
        wire::Family::Any => Family::Any,
        wire::Family::V4 => Family::V4,
        wire::Family::V6 => Family::V6,
    }
}

/// Connections the service keeps for `signal`: as many as the kernel has for every service together (`kcore`'s `CONN_MAX`,
/// which a test compares), so there is always room for one more.
pub(crate) const CONNS: usize = 48;

/// A connection a request came over, by the badge the kernel gave it.
#[derive(Clone, Copy)]
struct Conn {
    badge: u32,
    pid: u32,
    /// Something changed for its client that it has not been told.
    owed: bool,
}

/// Client table: the kernel pid of each connected client and the owner slot it holds, and the connections to signal.
pub struct Server {
    pids: [Option<u32>; CLIENT_OWNERS],
    quota: Quota,
    conns: [Option<Conn>; CONNS],
    /// The network as every client was told: link, IPv4, link-local and global IPv6 address.
    network: [bool; 4],
}

impl Server {
    /// `quota` is what each client gets (sockets, buffer bytes, lookups).
    pub const fn new(quota: Quota) -> Self {
        Server { pids: [None; CLIENT_OWNERS], quota, conns: [None; CONNS], network: [false; 4] }
    }

    /// Owner slots in use.
    pub fn clients(&self) -> usize {
        self.pids.iter().flatten().count()
    }

    fn owner<L: Link>(&mut self, net: &mut NetStack<'_, L>, pid: u32, out_caps: u32) -> Result<OwnerId, Error> {
        let caps = caps_of(out_caps);
        if let Some(i) = self.pids.iter().position(|p| *p == Some(pid)) {
            let id = OwnerId(i as u8);
            net.set_owner_caps(id, caps)?;
            return Ok(id);
        }
        let i = self.pids.iter().position(Option::is_none).ok_or(Error::NoSlot)?;
        let id = OwnerId(i as u8);
        net.register_owner(id, caps, self.quota)?;
        self.pids[i] = Some(pid);
        Ok(id)
    }

    /// A client's connection ended (PEER_CLOSED) or the process died: abort and free everything it held. Its sockets go with
    /// any of its connections, so the ones it has left are told to ask.
    pub fn closed<L: Link>(&mut self, net: &mut NetStack<'_, L>, badge: u32, pid: u32) {
        self.forget(badge);
        if let Some(i) = self.pids.iter().position(|p| *p == Some(pid)) {
            net.release_owner(OwnerId(i as u8));
            self.pids[i] = None;
            self.conns.iter_mut().flatten().filter(|c| c.pid == pid).for_each(|c| c.owed = true);
        }
    }

    /// The connection with that badge ended.
    pub fn forget(&mut self, badge: u32) {
        self.conns.iter_mut().filter(|c| c.is_some_and(|c| c.badge == badge)).for_each(|c| *c = None);
    }

    /// A request came over the connection: from here on its client is signalled. `serve` does this; the caller does it for a
    /// request it refuses itself, also before there is a stack. A process that has sockets already may have missed something
    /// about them before this connection, so it is told to ask.
    pub fn heard(&mut self, badge: u32, pid: u32) {
        if self.conns.iter().flatten().any(|c| c.badge == badge) {
            return;
        }
        if let Some(free) = self.conns.iter_mut().find(|c| c.is_none()) {
            *free = Some(Conn { badge, pid, owed: self.pids.contains(&Some(pid)) });
        }
    }

    /// What changed on its own since the last look is owed to the clients it concerns: the network to every one, a socket or
    /// a lookup to its owner's connections.
    fn note<L: Link>(&mut self, net: &mut NetStack<'_, L>) {
        let owners = net.changed();
        let s = net.status();
        let network = [s.link_up, s.ipv4.is_some(), s.link_local.is_some(), s.global6.is_some()];
        let all = network != self.network;
        self.network = network;
        if !all && owners.is_empty() {
            return;
        }
        for c in self.conns.iter_mut().flatten() {
            let owner = self.pids.iter().position(|p| *p == Some(c.pid));
            c.owed |= all || owner.is_some_and(|i| owners.has(OwnerId(i as u8)));
        }
    }

    /// Signals the clients something changed for. Call it after `poll`. `send` raises the notify bit of the connection with
    /// that badge (EP_SIGNAL) and returns the kernel's answer: after EAGAIN it comes again at the next call, after ENOENT the
    /// connection is forgotten. The signal only says "ask": it carries nothing, and a client that has no bit loses nothing.
    /// That a client gets one at most until its next call is the kernel's: it sees every call, also one that is refused or
    /// never gets here, and it keeps what comes in between until after that call.
    pub fn signal<L: Link>(&mut self, net: &mut NetStack<'_, L>, mut send: impl FnMut(u32) -> isize) {
        self.note(net);
        for slot in &mut self.conns {
            let Some(c) = slot.as_mut().filter(|c| c.owed) else { continue };
            match send(c.badge) {
                err::EAGAIN => {}
                err::ENOENT => *slot = None,
                _ => c.owed = false,
            }
        }
    }

    /// Whether a client is still to be signalled (EAGAIN): `signal` is due again soon.
    pub fn owes(&self) -> bool {
        self.conns.iter().flatten().any(|c| c.owed)
    }

    /// The whole boundary for one message over the connection `badge`: bytes in, bytes out (the reply length). A request
    /// that does not decode, or speaks another version, is answered the way every service does (`EPROTO`/`ENOTSUP` replies
    /// cannot be built without a header, so an undecodable header is `None`: the loop drops it).
    pub fn serve<L: Link>(
        &mut self,
        net: &mut NetStack<'_, L>,
        badge: u32,
        pid: u32,
        out_caps: u32,
        req: &[u8],
        out: &mut [u8; MSG_MAX],
    ) -> Option<usize> {
        self.note(net);
        self.heard(badge, pid);
        self.answer(net, pid, out_caps, req, out)
    }

    fn answer<L: Link>(
        &mut self,
        net: &mut NetStack<'_, L>,
        pid: u32,
        out_caps: u32,
        req: &[u8],
        out: &mut [u8; MSG_MAX],
    ) -> Option<usize> {
        let hdr = Header::peek(req).ok()?;
        if hdr.service != id::NET || hdr.kind != Kind::Request {
            return None;
        }
        let code = match msg::decode::<Request>(req) {
            Err(lichen_abi::wire::WireError::Version) => err::ENOTSUP,
            Err(_) | Ok((_, Err(_))) => err::EPROTO,
            Ok((h, Ok(r))) => {
                let mut data = [0u8; wire::DATA_MAX];
                return match self.handle(net, pid, out_caps, &r, &mut data) {
                    Ok(rep) => msg::encode_at(&rep, h.version, h.txn, &mut out[..]).ok(),
                    Err(e) => msg::encode_error(&h, e, &mut out[..]).ok(),
                };
            }
        };
        msg::encode_error(&hdr, code, &mut out[..]).ok()
    }

    /// One decoded request. `Err` is the errno of the reply.
    pub fn handle<'r, L: Link>(
        &mut self,
        net: &mut NetStack<'_, L>,
        pid: u32,
        out_caps: u32,
        req: &Request<'_>,
        data: &'r mut [u8; wire::DATA_MAX],
    ) -> Result<Reply<'r>, isize> {
        let op = op_of(req);
        permits(out_caps, id::NET, op, None)?;
        let status = net.status();
        match *req {
            Request::Info => {
                return Ok(Reply::Info {
                    link_up: status.link_up,
                    has_v4: status.ipv4.is_some(),
                    has_v6: status.global6.is_some() || status.link_local.is_some(),
                });
            }
            Request::Addrs => return Ok(Reply::Addrs(addr_info(&status))),
            Request::NtpServers => return Ok(Reply::NtpServers(ntp_list(&status))),
            _ => {}
        }
        let o = self.owner(net, pid, out_caps).map_err(errno)?;
        let r = self.socket_op(net, o, req, data);
        net.settle();
        r.map_err(errno)
    }

    fn socket_op<'r, L: Link>(
        &mut self,
        net: &mut NetStack<'_, L>,
        o: OwnerId,
        req: &Request<'_>,
        data: &'r mut [u8; wire::DATA_MAX],
    ) -> Result<Reply<'r>, Error> {
        let s = |raw: u32| Sock::from_raw(raw);
        match *req {
            Request::Open { kind: wire::SockKind::Tcp, family: f } => {
                Ok(Reply::Sock(net.tcp_open(o, family(f))?.to_raw()))
            }
            Request::Open { kind: wire::SockKind::Udp, family: f } => {
                Ok(Reply::Sock(net.udp_open(o, family(f))?.to_raw()))
            }
            Request::Connect { sock, addr, port } => net.tcp_connect(o, s(sock), addr, port).map(|_| Reply::Connected),
            Request::ConnectHost { sock, port, host } => {
                net.tcp_connect_host(o, s(sock), host, port).map(|_| Reply::Connecting)
            }
            Request::Listen { sock, port } => net.tcp_listen(o, s(sock), port).map(|_| Reply::Listening),
            Request::Bind { sock, port } => net.udp_bind(o, s(sock), port).map(|_| Reply::Bound),
            Request::Send { sock, data: d } => net.tcp_send(o, s(sock), d).map(|n| Reply::Sent(n as u16)),
            Request::Recv { sock, max } => match net.tcp_recv(o, s(sock), &mut data[..usize::from(max)]) {
                Ok(n) => Ok(Reply::Data(&data[..n])),
                Err(Error::Eof) => Ok(Reply::Data(&[])),
                Err(e) => Err(e),
            },
            Request::SendTo { sock, addr, port, data: d } => {
                net.udp_send_to(o, s(sock), addr, port, d).map(|_| Reply::SentTo)
            }
            Request::RecvFrom { sock, max } => {
                let (n, addr, port) = net.udp_recv_from(o, s(sock), &mut data[..usize::from(max)])?;
                Ok(Reply::From { addr, port, data: &data[..n] })
            }
            Request::Status { sock } => self.status(net, o, s(sock)),
            Request::Close { sock } => net.tcp_close(o, s(sock)).map(|_| Reply::Closed),
            Request::Cancel { sock } => net.tcp_cancel(o, s(sock)).map(|_| Reply::Cancelled),
            Request::Release { sock } => {
                let k = s(sock);
                if k.is_udp() { net.udp_release(o, k) } else { net.tcp_release(o, k) }.map(|_| Reply::Released)
            }
            Request::DnsStart { family: f, host } => {
                net.dns_query(o, host, family(f)).map(|d| Reply::DnsStarted(d.to_raw()))
            }
            Request::DnsPoll { id } => match net.dns_poll(o, DnsId::from_raw(id))? {
                DnsState::Pending => Ok(Reply::DnsPending),
                DnsState::Done(l) => {
                    let mut out = [None; wire::ADDRS_MAX];
                    for (slot, a) in out.iter_mut().zip(l.iter()) {
                        *slot = Some(a);
                    }
                    Ok(Reply::DnsDone(out))
                }
                DnsState::Failed(e) => Err(e),
            },
            Request::DnsCancel { id } => net.dns_cancel(o, DnsId::from_raw(id)).map(|_| Reply::DnsCancelled),
            Request::Info | Request::Addrs | Request::NtpServers => Err(Error::Invalid),
        }
    }

    fn status<L: Link>(&mut self, net: &mut NetStack<'_, L>, o: OwnerId, k: Sock) -> Result<Reply<'static>, Error> {
        if k.is_udp() {
            let u = net.udp_status(o, k)?;
            return Ok(Reply::Status(wire::SockStatus {
                phase: if u.lost {
                    wire::Phase::Failed
                } else if u.bound {
                    wire::Phase::Established
                } else {
                    wire::Phase::Idle
                },
                can_send: u.can_send,
                can_recv: u.can_recv,
                send_space: 0,
                recv_avail: 0,
                error: if u.lost { errno(Error::LinkLost).unsigned_abs() as u16 } else { 0 },
                peer: None,
            }));
        }
        let t = net.tcp_status(o, k)?;
        Ok(Reply::Status(wire::SockStatus {
            phase: match t.phase {
                TcpPhase::Idle => wire::Phase::Idle,
                TcpPhase::Connecting => wire::Phase::Connecting,
                TcpPhase::Listening => wire::Phase::Listening,
                TcpPhase::Established => wire::Phase::Established,
                TcpPhase::Closed => wire::Phase::Closed,
                TcpPhase::Failed => wire::Phase::Failed,
            },
            can_send: t.can_send,
            can_recv: t.can_recv,
            send_space: t.send_space.min(usize::from(u16::MAX)) as u16,
            recv_avail: t.recv_avail.min(usize::from(u16::MAX)) as u16,
            error: t.error.map_or(0, |e| errno(e).unsigned_abs() as u16),
            peer: t.peer,
        }))
    }
}

fn ntp_list(s: &Status) -> [Option<core::net::IpAddr>; wire::ADDRS_MAX] {
    let mut out = [None; wire::ADDRS_MAX];
    for (slot, a) in out.iter_mut().zip(s.ntp.iter()) {
        *slot = Some(a);
    }
    out
}

fn addr_info(s: &Status) -> wire::AddrInfo {
    let mut dns = [None; wire::ADDRS_MAX];
    for (slot, a) in dns.iter_mut().zip(s.dns.iter()) {
        *slot = Some(a);
    }
    wire::AddrInfo {
        link_up: s.link_up,
        dad: match s.dad {
            Dad::Off => wire::Dad::Off,
            Dad::Probing => wire::Dad::Probing,
            Dad::Done => wire::Dad::Done,
            Dad::Failed => wire::Dad::Failed,
        },
        ipv4: s.ipv4,
        gateway4: s.gateway4,
        link_local: s.link_local,
        global6: s.global6,
        dns,
    }
}

fn op_of(r: &Request<'_>) -> u16 {
    match r {
        Request::Info => op::INFO,
        Request::Open { .. } => op::OPEN,
        Request::Connect { .. } => op::CONNECT,
        Request::ConnectHost { .. } => op::CONNECT_HOST,
        Request::Listen { .. } => op::LISTEN,
        Request::Bind { .. } => op::BIND,
        Request::Send { .. } => op::SEND,
        Request::Recv { .. } => op::RECV,
        Request::SendTo { .. } => op::SENDTO,
        Request::RecvFrom { .. } => op::RECVFROM,
        Request::Status { .. } => op::STATUS,
        Request::Close { .. } => op::CLOSE,
        Request::Cancel { .. } => op::CANCEL,
        Request::Release { .. } => op::RELEASE,
        Request::DnsStart { .. } => op::DNS_START,
        Request::DnsPoll { .. } => op::DNS_POLL,
        Request::DnsCancel { .. } => op::DNS_CANCEL,
        Request::Addrs => op::ADDRS,
        Request::NtpServers => op::NTP_SERVERS,
    }
}
