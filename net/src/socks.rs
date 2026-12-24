//! Owners, quotas and the TCP/UDP socket table.

use core::net::IpAddr;

use smoltcp::socket::{tcp, udp};
use smoltcp::wire::{IpAddress, IpEndpoint};

use crate::dev::Link;
use crate::icmperr::{Inner, Msg};
use crate::ready::{entered, Facts};
use crate::stack::{NetStack, Phase, SERVICE_OWNER};
use crate::storage::UDP_PER_APP;
use crate::types::*;

#[derive(Clone, Copy)]
pub(crate) struct Owner {
    pub caps: Caps,
    pub quota: Quota,
    pub sockets: u8,
    pub bytes: u32,
    pub dns: u8,
}

/// How long a peer has to finish the handshake it started with a listener. smoltcp waits for ever, and the socket is the
/// listener: one SYN and silence would keep everyone else out (#965).
pub const HALF_OPEN_MS: u64 = 5_000;

/// A connect to a host name: resolve, then try the addresses in turn.
#[derive(Clone, Copy)]
pub(crate) struct HostJob {
    pub dns: DnsId,
    pub resolved: bool,
    pub addrs: AddrList,
    pub next: usize,
    pub port: u16,
    pub total_deadline: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct TcpSlot {
    pub owner: Option<OwnerId>,
    pub gen_no: u8,
    pub family: Family,
    pub phase: TcpPhase,
    pub err: Option<Error>,
    /// When the connect, or a listener's half-open connection, has taken too long. 0: no half-open connection seen.
    pub deadline: u64,
    pub lport: u16,
    pub closing: bool,
    pub job: Option<HostJob>,
    /// The peer once established: smoltcp clears the socket's remote endpoint when it resets the socket itself (an
    /// address it held went away), and the family of the loss is read from here.
    pub peer: Option<IpAddr>,
    /// What the owner knows (`ready`), and that its last send found no room for all of it.
    pub known: Facts,
    pub full: bool,
}

impl TcpSlot {
    pub const FREE: TcpSlot = TcpSlot {
        owner: None,
        gen_no: 0,
        family: Family::Any,
        phase: TcpPhase::Idle,
        err: None,
        deadline: 0,
        lport: 0,
        closing: false,
        job: None,
        peer: None,
        known: 0,
        full: false,
    };
}

#[derive(Clone, Copy)]
pub(crate) struct UdpSlot {
    pub owner: Option<OwnerId>,
    pub gen_no: u8,
    pub family: Family,
    pub lost: bool,
    /// Where the last datagram went: an ICMP error is believed only when it is about that one.
    pub last_dst: Option<(IpAddr, u16)>,
    /// A router or the peer said the last datagram did not arrive: reported by the next send or receive, once.
    pub err: Option<Error>,
    /// As in `TcpSlot`.
    pub known: Facts,
    pub full: bool,
}

impl UdpSlot {
    pub const FREE: UdpSlot = UdpSlot {
        owner: None,
        gen_no: 0,
        family: Family::Any,
        lost: false,
        last_dst: None,
        err: None,
        known: 0,
        full: false,
    };
}

impl<'a, L: Link> NetStack<'a, L> {
    /// Registers (or re-registers, when it holds nothing) an owner with its capabilities and limits.
    pub fn register_owner(&mut self, id: OwnerId, caps: Caps, quota: Quota) -> Result<(), Error> {
        let slot = self.owners.get_mut(usize::from(id.0)).ok_or(Error::NoOwner)?;
        if slot.is_some_and(|o| o.sockets > 0 || o.dns > 0) {
            return Err(Error::State);
        }
        *slot = Some(Owner { caps, quota, sockets: 0, bytes: 0, dns: 0 });
        Ok(())
    }

    /// Changes what a registered owner may do, keeping its sockets and usage (the kernel attests the caller's
    /// capabilities on every request, so the service refreshes them each time).
    pub fn set_owner_caps(&mut self, id: OwnerId, caps: Caps) -> Result<(), Error> {
        self.owner(id)?.caps = caps;
        Ok(())
    }

    /// The owner died: abort and free every socket and lookup it held, then forget it.
    pub fn release_owner(&mut self, id: OwnerId) {
        for i in 0..self.class.tcp {
            if self.tcp.get(i).is_some_and(|s| s.owner == Some(id)) {
                self.free_tcp(i);
            }
        }
        for i in 0..self.class.udp {
            if self.udp.get(i).is_some_and(|s| s.owner == Some(id)) {
                self.free_udp(i);
            }
        }
        for i in 0..self.dnsq.len() {
            if self.dnsq.get(i).is_some_and(|j| j.owner == Some(id)) {
                self.free_dns(i);
            }
        }
        if let Some(o) = self.owners.get_mut(usize::from(id.0)) {
            *o = None;
        }
    }

    /// (sockets, bytes, lookups) the owner holds.
    pub fn owner_usage(&self, id: OwnerId) -> Option<(u8, u32, u8)> {
        self.owners.get(usize::from(id.0))?.map(|o| (o.sockets, o.bytes, o.dns))
    }

    fn tcp_cost(&self) -> u32 {
        (self.class.tcp_rx + self.class.tcp_tx) as u32
    }

    fn udp_cost(&self) -> u32 {
        (2 * self.class.udp_buf) as u32
    }

    pub(crate) fn owner(&mut self, id: OwnerId) -> Result<&mut Owner, Error> {
        self.owners.get_mut(usize::from(id.0)).and_then(Option::as_mut).ok_or(Error::NoOwner)
    }

    pub(crate) fn need(&mut self, id: OwnerId, cap: Caps) -> Result<(), Error> {
        if self.owner(id)?.caps.has(cap) {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }

    fn charge(&mut self, id: OwnerId, cost: u32) -> Result<(), Error> {
        let o = self.owner(id)?;
        let bytes = o.bytes.checked_add(cost).ok_or(Error::Quota)?;
        if o.sockets >= o.quota.sockets || bytes > o.quota.bytes {
            return Err(Error::Quota);
        }
        o.sockets += 1;
        o.bytes = bytes;
        Ok(())
    }

    fn refund(&mut self, id: OwnerId, cost: u32) {
        if let Ok(o) = self.owner(id) {
            o.sockets = o.sockets.saturating_sub(1);
            o.bytes = o.bytes.saturating_sub(cost);
        }
    }

    pub(crate) fn tcp_idx(&self, owner: OwnerId, s: Sock) -> Result<usize, Error> {
        let i = usize::from(s.idx);
        match self.tcp.get(i) {
            Some(t) if !s.udp && t.owner == Some(owner) && t.gen_no == s.gen_no => Ok(i),
            _ => Err(Error::Stale),
        }
    }

    fn udp_idx(&self, owner: OwnerId, s: Sock) -> Result<usize, Error> {
        let i = usize::from(s.idx);
        match self.udp.get(i) {
            Some(t) if s.udp && t.owner == Some(owner) && t.gen_no == s.gen_no => Ok(i),
            _ => Err(Error::Stale),
        }
    }

    pub(crate) fn tcp_sock(&mut self, i: usize) -> &mut tcp::Socket<'a> {
        let h = self.tcp_h.get(i).copied().flatten().expect("a tcp slot of the class");
        self.sockets.get_mut::<tcp::Socket>(h)
    }

    pub(crate) fn tcp_sock_ref(&self, i: usize) -> &tcp::Socket<'a> {
        let h = self.tcp_h.get(i).copied().flatten().expect("a tcp slot of the class");
        self.sockets.get::<tcp::Socket>(h)
    }

    pub(crate) fn udp_sock_ref(&self, i: usize) -> &udp::Socket<'a> {
        let h = self.udp_h.get(i).copied().flatten().expect("a udp slot of the class");
        self.sockets.get::<udp::Socket>(h)
    }

    fn udp_sock(&mut self, i: usize) -> &mut udp::Socket<'a> {
        let h = self.udp_h.get(i).copied().flatten().expect("a udp slot of the class");
        self.sockets.get_mut::<udp::Socket>(h)
    }

    pub(crate) fn free_tcp(&mut self, i: usize) {
        let Some(slot) = self.tcp.get(i).copied() else { return };
        let Some(owner) = slot.owner else { return };
        if let Some(j) = slot.job {
            self.free_job_dns(slot.owner, &j);
        }
        self.tcp_sock(i).abort();
        self.refund(owner, self.tcp_cost());
        self.tcp[i] = TcpSlot { gen_no: slot.gen_no.wrapping_add(1), ..TcpSlot::FREE };
    }

    fn free_udp(&mut self, i: usize) {
        let Some(slot) = self.udp.get(i).copied() else { return };
        let Some(owner) = slot.owner else { return };
        self.udp_sock(i).close();
        self.refund(owner, self.udp_cost());
        self.udp[i] = UdpSlot { gen_no: slot.gen_no.wrapping_add(1), ..UdpSlot::FREE };
    }

    pub fn tcp_open(&mut self, owner: OwnerId, family: Family) -> Result<Sock, Error> {
        let caps = self.owner(owner)?.caps;
        if !caps.has(Caps::CONNECT) && !caps.has(Caps::LISTEN) {
            return Err(Error::Denied);
        }
        let i = self.tcp.iter().take(self.class.tcp).position(|s| s.owner.is_none()).ok_or(Error::NoSlot)?;
        self.charge(owner, self.tcp_cost())?;
        self.tcp_sock(i).abort();
        let slot = &mut self.tcp[i];
        let gen_no = slot.gen_no;
        *slot = TcpSlot { owner: Some(owner), gen_no, family, ..TcpSlot::FREE };
        Ok(Sock { udp: false, idx: i as u8, gen_no })
    }

    pub fn tcp_connect(&mut self, owner: OwnerId, s: Sock, addr: IpAddr, port: u16) -> Result<(), Error> {
        let i = self.tcp_idx(owner, s)?;
        self.need(owner, Caps::CONNECT)?;
        let slot = self.tcp[i];
        if slot.phase != TcpPhase::Idle {
            return Err(self.tcp_err(i).unwrap_or(Error::State));
        }
        if !slot.family.allows(&addr) {
            return Err(Error::Family);
        }
        if port == 0 {
            return Err(Error::Invalid);
        }
        self.connect_to(i, addr, port)?;
        self.tcp[i].phase = TcpPhase::Connecting;
        self.tcp[i].known = entered(TcpPhase::Connecting);
        self.tcp[i].deadline = self.now_ms.saturating_add(self.cfg.connect_timeout_ms);
        Ok(())
    }

    /// Starts the smoltcp connect of slot `i`; shared by the plain connect and the host job's attempts.
    pub(crate) fn connect_to(&mut self, i: usize, addr: IpAddr, port: u16) -> Result<(), Error> {
        if self.phase != Phase::Running {
            return Err(Error::NoRoute);
        }
        if !self.usable(&addr) {
            return Err(Error::NoRoute);
        }
        let local = self.next_port();
        let h = self.tcp_h.get(i).copied().flatten().ok_or(Error::Stale)?;
        let iface = self.iface.as_mut().ok_or(Error::NoRoute)?;
        let sock = self.sockets.get_mut::<tcp::Socket>(h);
        sock.set_timeout(None);
        sock.connect(iface.context(), IpEndpoint::new(IpAddress::from(addr), port), local).map_err(|e| match e {
            tcp::ConnectError::InvalidState => Error::State,
            tcp::ConnectError::Unaddressable => Error::NoRoute,
        })
    }

    pub fn tcp_listen(&mut self, owner: OwnerId, s: Sock, port: u16) -> Result<(), Error> {
        let i = self.tcp_idx(owner, s)?;
        self.need(owner, Caps::LISTEN)?;
        if self.tcp[i].phase != TcpPhase::Idle {
            return Err(self.tcp_err(i).unwrap_or(Error::State));
        }
        if port == 0 {
            return Err(Error::Invalid);
        }
        self.tcp_sock(i).listen(port).map_err(|_| Error::State)?;
        self.tcp[i].phase = TcpPhase::Listening;
        self.tcp[i].known = entered(TcpPhase::Listening);
        self.tcp[i].lport = port;
        self.tcp[i].deadline = 0;
        Ok(())
    }

    pub(crate) fn tcp_err(&self, i: usize) -> Option<Error> {
        self.tcp.get(i).and_then(|s| s.err)
    }

    pub fn tcp_send(&mut self, owner: OwnerId, s: Sock, data: &[u8]) -> Result<usize, Error> {
        let i = self.tcp_idx(owner, s)?;
        if let Some(e) = self.tcp_err(i) {
            return Err(e);
        }
        if self.tcp[i].phase != TcpPhase::Established {
            return Err(Error::State);
        }
        let sock = self.tcp_sock(i);
        if !sock.may_send() {
            return Err(Error::State);
        }
        let n = sock.send_slice(data).map_err(|_| Error::State)?;
        // one that fits does not take back that an earlier one did not: that is still to be told
        self.tcp[i].full |= n < data.len();
        if n == 0 && !data.is_empty() {
            Err(Error::WouldBlock)
        } else {
            Ok(n)
        }
    }

    pub fn tcp_recv(&mut self, owner: OwnerId, s: Sock, buf: &mut [u8]) -> Result<usize, Error> {
        let i = self.tcp_idx(owner, s)?;
        if let Some(e) = self.tcp_err(i) {
            return Err(e);
        }
        let closing = self.tcp[i].closing;
        match self.tcp[i].phase {
            TcpPhase::Established | TcpPhase::Closed => {}
            _ => return Err(Error::State),
        }
        match self.tcp_sock(i).recv_slice(buf) {
            Ok(0) if !buf.is_empty() => Err(Error::WouldBlock),
            Ok(n) => Ok(n),
            Err(tcp::RecvError::Finished) => Err(Error::Eof),
            Err(tcp::RecvError::InvalidState) => Err(if closing { Error::Eof } else { Error::Reset }),
        }
    }

    /// Graceful close (FIN); data already queued is still delivered. `tcp_release` frees the slot.
    pub fn tcp_close(&mut self, owner: OwnerId, s: Sock) -> Result<(), Error> {
        let i = self.tcp_idx(owner, s)?;
        self.tcp[i].closing = true;
        self.tcp_sock(i).close();
        Ok(())
    }

    /// Cancels a connect or lookup in progress and aborts the connection (RST); the socket is idle again.
    pub fn tcp_cancel(&mut self, owner: OwnerId, s: Sock) -> Result<(), Error> {
        let i = self.tcp_idx(owner, s)?;
        let slot = self.tcp[i];
        if let Some(j) = slot.job {
            self.free_job_dns(slot.owner, &j);
        }
        self.tcp_sock(i).abort();
        self.tcp[i] = TcpSlot {
            phase: TcpPhase::Idle,
            known: entered(TcpPhase::Idle),
            job: None,
            err: None,
            closing: false,
            full: false,
            ..slot
        };
        Ok(())
    }

    /// Aborts and frees the socket and returns its quota.
    pub fn tcp_release(&mut self, owner: OwnerId, s: Sock) -> Result<(), Error> {
        let i = self.tcp_idx(owner, s)?;
        self.free_tcp(i);
        Ok(())
    }

    pub fn tcp_status(&mut self, owner: OwnerId, s: Sock) -> Result<TcpStatus, Error> {
        let i = self.tcp_idx(owner, s)?;
        let slot = self.tcp[i];
        let sock = self.tcp_sock(i);
        let peer = sock.remote_endpoint().map(|e| (IpAddr::from(e.addr), e.port));
        let full = sock.may_send() && !sock.can_send();
        let status = TcpStatus {
            phase: slot.phase,
            can_send: sock.may_send() && sock.can_send(),
            can_recv: sock.can_recv(),
            send_space: sock.send_capacity().saturating_sub(sock.send_queue()),
            recv_avail: sock.recv_queue(),
            error: slot.err,
            peer,
        };
        self.tcp[i].full |= full;
        Ok(status)
    }

    pub fn udp_open(&mut self, owner: OwnerId, family: Family) -> Result<Sock, Error> {
        self.need(owner, Caps::UDP)?;
        let i = self.udp.iter().take(self.class.udp).position(|s| s.owner.is_none()).ok_or(Error::NoSlot)?;
        if owner != SERVICE_OWNER {
            self.admit_app_udp(owner)?;
        }
        self.charge(owner, self.udp_cost())?;
        let slot = &mut self.udp[i];
        let gen_no = slot.gen_no;
        *slot = UdpSlot { owner: Some(owner), gen_no, family, ..UdpSlot::FREE };
        Ok(Sock { udp: true, idx: i as u8, gen_no })
    }

    /// One app's share of the UDP sockets, and the apps' together: never the last one (#968).
    fn admit_app_udp(&self, owner: OwnerId) -> Result<(), Error> {
        let slots = self.udp.iter().take(self.class.udp);
        let mine = slots.clone().filter(|s| s.owner == Some(owner)).count();
        let apps = slots.filter(|s| s.owner.is_some_and(|o| o != SERVICE_OWNER)).count();
        if mine >= UDP_PER_APP || apps + 1 >= self.class.udp {
            return Err(Error::Quota);
        }
        Ok(())
    }

    /// Binds to `port`; 0 picks an ephemeral port. A chosen port needs `LISTEN`. Rebinding after a link loss
    /// clears the loss.
    pub fn udp_bind(&mut self, owner: OwnerId, s: Sock, port: u16) -> Result<(), Error> {
        let i = self.udp_idx(owner, s)?;
        self.need(owner, if port == 0 { Caps::UDP } else { Caps::LISTEN })?;
        let port = if port == 0 { self.next_port() } else { port };
        let sock = self.udp_sock(i);
        sock.close();
        sock.bind(port).map_err(|_| Error::State)?;
        self.udp[i].lost = false;
        Ok(())
    }

    pub fn udp_send_to(&mut self, owner: OwnerId, s: Sock, addr: IpAddr, port: u16, data: &[u8]) -> Result<(), Error> {
        let i = self.udp_idx(owner, s)?;
        let slot = self.udp[i];
        if slot.lost {
            return Err(Error::LinkLost);
        }
        if let Some(e) = self.udp[i].err.take() {
            return Err(e);
        }
        if !slot.family.allows(&addr) {
            return Err(Error::Family);
        }
        if !self.usable(&addr) {
            return Err(Error::NoRoute);
        }
        if !self.udp_sock(i).is_open() {
            self.udp_bind(owner, s, 0)?;
        }
        // IP header + UDP header + payload must fit the path (a router's Packet Too Big, `pmtu`); Invalid is EINVAL, there
        // is no EMSGSIZE in the ABI
        let wire = (data.len() as u64) + 8 + u64::from(crate::pmtu::ip_header(&addr));
        if self.dev.pmtu.get(&addr, self.now_ms).is_some_and(|m| wire > u64::from(m)) {
            return Err(Error::Invalid);
        }
        let ep = IpEndpoint::new(IpAddress::from(addr), port);
        let sent = self.udp_sock(i).send_slice(data, ep);
        self.udp[i].full |= sent == Err(udp::SendError::BufferFull);
        sent.map_err(|e| match e {
            udp::SendError::BufferFull => Error::WouldBlock,
            udp::SendError::Unaddressable => Error::Invalid,
        })?;
        self.udp[i].last_dst = Some((addr, port));
        Ok(())
    }

    pub fn udp_recv_from(&mut self, owner: OwnerId, s: Sock, buf: &mut [u8]) -> Result<(usize, IpAddr, u16), Error> {
        let i = self.udp_idx(owner, s)?;
        let slot = self.udp[i];
        if slot.lost {
            return Err(Error::LinkLost);
        }
        // a datagram that did arrive wins over an error about an earlier one
        if !self.udp_sock(i).can_recv()
            && let Some(e) = self.udp[i].err.take()
        {
            return Err(e);
        }
        loop {
            let (n, meta) = self.udp_sock(i).recv_slice(buf).map_err(|e| match e {
                udp::RecvError::Exhausted => Error::WouldBlock,
                udp::RecvError::Truncated => Error::Invalid,
            })?;
            let from = IpAddr::from(meta.endpoint.addr);
            // A V4 socket does not see V6 datagrams and vice versa; smoltcp delivers both to a bound port.
            if slot.family.allows(&from) {
                return Ok((n, from, meta.endpoint.port));
            }
        }
    }

    pub fn udp_status(&mut self, owner: OwnerId, s: Sock) -> Result<UdpStatus, Error> {
        let i = self.udp_idx(owner, s)?;
        let lost = self.udp[i].lost;
        let sock = self.udp_sock(i);
        let (bound, can_recv, room) = (sock.is_open(), sock.can_recv(), sock.can_send());
        self.udp[i].full |= !room;
        Ok(UdpStatus { bound, can_recv, can_send: room && !lost, lost })
    }

    pub fn udp_release(&mut self, owner: OwnerId, s: Sock) -> Result<(), Error> {
        let i = self.udp_idx(owner, s)?;
        self.free_udp(i);
        Ok(())
    }

    /// Link loss: abort every live socket with `LinkLost`; owners release them.
    pub(crate) fn abort_all_for_link_loss(&mut self) {
        for i in 0..self.class.tcp {
            let slot = self.tcp[i];
            if slot.owner.is_some() && slot.phase != TcpPhase::Idle {
                if let Some(j) = slot.job {
                    self.free_job_dns(slot.owner, &j);
                }
                self.tcp_sock(i).abort();
                let t = &mut self.tcp[i];
                t.phase = TcpPhase::Failed;
                t.err = Some(Error::LinkLost);
                t.job = None;
            }
        }
        for i in 0..self.class.udp {
            if self.udp[i].owner.is_some() {
                self.udp_sock(i).close();
                self.udp[i].lost = true;
            }
        }
        for j in self.dnsq.iter_mut().filter(|j| j.owner.is_some() && j.fin.is_none()) {
            j.fin = Some(DnsState::Failed(Error::LinkLost));
        }
    }

    /// The addresses of one family went away (a lost or moved DHCP lease, an expired prefix): connecting sockets try the
    /// next address of their job or fail, established ones fail, all with `NoRoute`; the owner releases them. Listeners,
    /// idle sockets and, for IPv6, connections to link-local peers are not touched.
    pub(crate) fn abort_family(&mut self, v4: bool) {
        for i in 0..self.class.tcp {
            let slot = self.tcp[i];
            if slot.owner.is_none() || !matches!(slot.phase, TcpPhase::Connecting | TcpPhase::Established) {
                continue;
            }
            let sock = self.tcp_sock(i);
            let (open, live) =
                (sock.state() != tcp::State::Closed, sock.remote_endpoint().map(|e| IpAddr::from(e.addr)));
            // a socket smoltcp itself reset (its local address went away) is Closed with no remote left: use the slot's
            let peer = live.or(if open { None } else { slot.peer });
            let hit = match peer {
                Some(IpAddr::V4(_)) => v4,
                Some(IpAddr::V6(a)) => !v4 && a.segments().first().is_some_and(|s| s & 0xffc0 != 0xfe80),
                None => false,
            };
            if !hit {
                continue;
            }
            // the RST an abort sends would leave from an address we no longer hold: the egress refuses that source
            if let Some(a) = self.tcp_sock(i).local_endpoint().map(|e| IpAddr::from(e.addr)) {
                self.dev.egress.deny(a);
            }
            if slot.phase == TcpPhase::Connecting {
                self.attempt_failed(i, Error::NoRoute);
            } else {
                self.tcp_sock(i).abort();
                self.tcp[i].phase = TcpPhase::Failed;
                self.tcp[i].err = Some(Error::NoRoute);
            }
        }
    }

    /// Whether a socket or a lookup may have to send without a frame or a request to wake the stack: a repeat, a late
    /// acknowledgement, a datagram that waits for a neighbour. Idle connections do not count, however many are open (#766).
    pub(crate) fn under_way(&self) -> bool {
        use tcp::State as S;
        // the acknowledgement of a lone segment goes out at the first look after its short delay
        let just_came = self.dev.last_rx_ms.is_some_and(|t| self.now_ms.saturating_sub(t) < crate::stack::LOOK_MS);
        let tcp = self.tcp_h.iter().flatten().any(|&h| {
            let s = self.sockets.get::<tcp::Socket>(h);
            match s.state() {
                S::Closed | S::Listen | S::TimeWait => false,
                S::Established | S::CloseWait | S::FinWait2 => just_came || s.send_queue() > 0,
                S::SynSent | S::SynReceived | S::FinWait1 | S::Closing | S::LastAck => true,
            }
        });
        tcp || self.dns_deadline().is_some()
            || self.udp_h.iter().flatten().any(|&h| self.sockets.get::<udp::Socket>(h).send_queue() > 0)
    }

    /// When the first of the deadlines `step_tcp` and `step_hosts` look at passes.
    pub(crate) fn tcp_deadline(&self) -> Option<u64> {
        let of = |t: &TcpSlot| match (t.phase, t.job) {
            (TcpPhase::Connecting, Some(j)) if !j.resolved => Some(j.total_deadline),
            (TcpPhase::Connecting, _) => Some(t.deadline),
            (TcpPhase::Listening, _) => (t.deadline != 0).then_some(t.deadline),
            _ => None,
        };
        self.tcp.iter().filter(|t| t.owner.is_some()).filter_map(of).min()
    }

    /// Per-poll TCP bookkeeping: connect completion, failure, timeout, accepted listeners.
    pub(crate) fn step_tcp(&mut self) {
        let now = self.now_ms;
        for i in 0..self.class.tcp {
            let slot = self.tcp[i];
            if slot.owner.is_none() {
                continue;
            }
            let state = self.tcp_sock(i).state();
            match slot.phase {
                TcpPhase::Connecting if slot.job.is_some_and(|j| !j.resolved) => {}
                TcpPhase::Connecting => match state {
                    tcp::State::Closed => self.attempt_failed(i, Error::Refused),
                    tcp::State::SynSent | tcp::State::SynReceived if now >= slot.deadline => {
                        self.attempt_failed(i, Error::TimedOut)
                    }
                    tcp::State::SynSent | tcp::State::SynReceived => {}
                    _ => {
                        self.tcp[i].peer = self.tcp_sock(i).remote_endpoint().map(|e| IpAddr::from(e.addr));
                        self.tcp[i].phase = TcpPhase::Established;
                    }
                },
                TcpPhase::Listening => self.step_listener(i, state),
                TcpPhase::Established if state == tcp::State::Closed => self.tcp[i].phase = TcpPhase::Closed,
                _ => {}
            }
        }
    }

    /// A router said a TCP attempt's destination is unreachable: that attempt ends now (the next address of a host job
    /// follows at once). Only a socket in SYN-SENT whose four-tuple the message names is touched; an off-path forger
    /// needs the random ephemeral port as well.
    pub(crate) fn step_unreachable(&mut self) {
        let msgs = core::mem::take(&mut self.dev.icmp);
        for m in msgs.into_iter().flatten() {
            match m {
                Msg::Unreach { inner, port_closed } if inner.proto == 17 => self.udp_unreachable(&inner, port_closed),
                Msg::Unreach { inner, port_closed } => self.tcp_unreachable(&inner, port_closed),
                Msg::TooBig { inner, mtu } => {
                    if self.owns_flow(&inner) {
                        let link = u16::try_from(self.dev.link.mtu().min(crate::dev::FRAME_MAX).saturating_sub(14))
                            .unwrap_or(u16::MAX);
                        self.dev.pmtu.learn(inner.dst, mtu, link, self.now_ms);
                    }
                }
            }
        }
    }

    /// Whether the flow a message quotes is one of ours: a TCP socket with that four-tuple, or the UDP socket that sent
    /// its last datagram there. Anything else is not believed (a forged Packet Too Big would shrink paths and evict
    /// real cache entries).
    fn owns_flow(&self, f: &Inner) -> bool {
        if f.proto == 17 {
            return (0..self.class.udp).any(|i| {
                self.udp[i].owner.is_some()
                    && self.udp[i].last_dst == Some((f.dst, f.dport))
                    && self.udp_sock_ref(i).endpoint().port == f.sport
            });
        }
        (0..self.class.tcp).any(|i| {
            self.tcp[i].owner.is_some() && {
                let s = self.tcp_sock_ref(i);
                s.local_endpoint().is_some_and(|e| e.port == f.sport)
                    && s.remote_endpoint().is_some_and(|e| e.port == f.dport && IpAddr::from(e.addr) == f.dst)
            }
        })
    }

    /// A router said a connect's destination is unreachable. Believed for a socket in SYN-SENT whose four-tuple is
    /// quoted and whose quoted sequence number is the one our SYN carried (RFC 5927: an off-path forger does not know it).
    fn tcp_unreachable(&mut self, u: &Inner, port_closed: bool) {
        let Some(seq) = self.dev.egress.syn_seq(u.dst, u.sport, u.dport) else { return };
        if seq != u.seq {
            return;
        }
        for i in 0..self.class.tcp {
            if self.tcp[i].owner.is_none() || self.tcp[i].phase != TcpPhase::Connecting {
                continue;
            }
            let s = self.tcp_sock(i);
            let hit = s.state() == tcp::State::SynSent
                && s.local_endpoint().is_some_and(|e| e.port == u.sport)
                && s.remote_endpoint().is_some_and(|e| e.port == u.dport && IpAddr::from(e.addr) == u.dst);
            if hit {
                self.attempt_failed(i, if port_closed { Error::Refused } else { Error::NoRoute });
            }
        }
    }

    /// An unreachable message about a UDP datagram: the socket that sent it from that port to that destination reports
    /// `Refused` (the peer has no listener) or `NoRoute` on its next send or receive. A message about anything but the
    /// last datagram sent is ignored.
    fn udp_unreachable(&mut self, u: &Inner, port_closed: bool) {
        for i in 0..self.class.udp {
            let slot = self.udp[i];
            let port = self.udp_sock(i).endpoint().port;
            if slot.owner.is_some() && port == u.sport && slot.last_dst == Some((u.dst, u.dport)) {
                self.udp[i].err = Some(if port_closed { Error::Refused } else { Error::NoRoute });
            }
        }
    }

    fn step_listener(&mut self, i: usize, state: tcp::State) {
        let slot = self.tcp[i];
        let half_open = state == tcp::State::SynReceived;
        match state {
            tcp::State::Listen => return self.tcp[i].deadline = 0,
            tcp::State::SynReceived if slot.deadline == 0 => {
                return self.tcp[i].deadline = self.now_ms.saturating_add(HALF_OPEN_MS);
            }
            tcp::State::SynReceived if self.now_ms < slot.deadline => return,
            _ => self.tcp[i].deadline = 0,
        }
        let sock = self.tcp_sock(i);
        let peer = sock.remote_endpoint().map(|e| IpAddr::from(e.addr));
        if !half_open && state != tcp::State::Closed && peer.is_some_and(|p| slot.family.allows(&p)) {
            self.tcp[i].peer = peer;
            self.tcp[i].phase = TcpPhase::Established;
        } else {
            // Wrong family for this socket, or the half-open connection died or took too long: listen again.
            sock.abort();
            let _ = sock.listen(slot.lport);
        }
    }

    /// A connect attempt failed: next address of a host job, else the socket fails with `err`.
    pub(crate) fn attempt_failed(&mut self, i: usize, err: Error) {
        if self.tcp[i].job.is_some() && self.next_attempt(i) {
            return;
        }
        self.tcp_sock(i).abort();
        let t = &mut self.tcp[i];
        t.phase = TcpPhase::Failed;
        t.err = Some(err);
        t.job = None;
    }
}
