//! The network service (net, service 11, #770): TCP and UDP sockets and DNS A/AAAA over IPv4 and IPv6, from the net
//! system process. The manifest must name the service (`services(&[id::NET])`) and ask `cap::NET`; listening and binding
//! to a chosen port also need `cap::NET_LISTEN` (never an SD app).
//!
//! **Nonblocking, handles, no hidden waiting.** No call waits on the network: `recv` with nothing queued is `AGAIN`,
//! `send` with a full buffer is `AGAIN`, `connect` returns at once and `status` says when the socket is `Established` or
//! `Failed`. **What there is to ask about is told** (#766): after `Net::connect_with` the service raises a bit of the app's hub
//! when a connect or a lookup ended, data or a connection came in, a peer finished, a socket failed, there is room to send
//! again, or the network came or went. One `Hub::wait` then serves sockets, keys and timers: when `ready`, ask **every** open
//! socket and lookup, and read until `AGAIN` or the end of the stream, because one bit stands for all of it and what was left
//! unread is not told again. `Net::wait_on` waits for one thing that way. After a plain `connect` nothing is told, and
//! `Net::wait_for` asks the caller to wait between polls. A [`Socket`] is a plain handle, not an owner: [`Net::release`] frees it
//! (and its quota), and everything the process holds is released when its connection ends.
//!
//! **Family.** `Family::Any` is the explicit dual-stack choice; `connect_host` resolves per the socket's family, tries IPv6
//! first and falls back to IPv4 within a bounded time. A destination of the other family is `AFNOSUPPORT`.
//!
//! **Errors.** `NETDOWN` (the link dropped: release the socket and open a new one once `info` says the link is up),
//! `NETUNREACH`, `CONNREFUSED`, `CONNRESET`, `TIMEDOUT`, `HOSTUNREACH` (no DNS server), `NOENT` (no such name), `NOMEM`
//! (quota), `PERM` (no capability), `BADF` (a handle that is not this process's or already released).
//! The transport's own errors (`PIPE`, `TIMEDOUT`) drop the connection; the next call connects again and old sockets
//! answer `BADF`.
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::id;
pub use crate::abi::svc::net::{AddrInfo, Dad, Family, Phase, SockKind, SockStatus, ADDRS_MAX, DATA_MAX, HOST_MAX};
use crate::abi::svc::net::{Reply, Request};
use crate::abi::version::feat;
use crate::client::Client;
use crate::events::{fired, Hub};
use crate::handle::Timer;
use crate::os::{Error, Os, Result, Sys};
use crate::time::{micros, Clock};
use core::net::IpAddr;
use core::time::Duration;

/// How often an app looks at its sockets on a kernel that cannot tell it (`Net::signals`).
const PACE_US: u32 = 20_000;

/// A socket handle (opaque; see [`Net::release`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Socket(pub u32);

/// A lookup in progress.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Lookup(pub u16);

/// The addresses of a finished lookup, IPv6 first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Addrs(pub [Option<IpAddr>; ADDRS_MAX]);

impl Addrs {
    pub fn iter(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.0.iter().flatten().copied()
    }
    pub fn first(&self) -> Option<IpAddr> {
        self.iter().next()
    }
}

/// What the service says about itself without needing a capability.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Info {
    pub link_up: bool,
    pub has_v4: bool,
    pub has_v6: bool,
}

#[derive(Debug)]
pub struct Net<O: Os = Sys> {
    c: Client<O>,
    /// The hub bit bound to the connection (`connect_with`).
    bit: Option<u32>,
    pace: Option<Pace<O>>,
}

/// Without EP_SIGNAL: a timer on the connection's own bit that runs while there is something to look at, so the app's loop is
/// the same.
#[derive(Debug)]
struct Pace<O: Os> {
    timer: Timer<O>,
    running: bool,
    /// Open sockets and lookups.
    open: u32,
    /// A call, or the last `info` or `addrs`, said that there is no network yet.
    offline: bool,
}

impl<O: Os> Pace<O> {
    fn update(&mut self, clock: Clock<O>) -> Result<()> {
        let want = self.open > 0 || self.offline;
        if want && !self.running {
            self.timer.set(clock.now()?.as_micros().saturating_add(u64::from(PACE_US)), PACE_US)?;
        } else if !want && self.running {
            self.timer.cancel()?;
        }
        self.running = want;
        Ok(())
    }
}

impl<O: Os> Net<O> {
    pub fn connect(os: O) -> Result<Self> {
        Ok(Net { c: Client::connect(os, id::NET, None)?, bit: None, pace: None })
    }

    /// Connects and binds a fresh bit of the hub's notification to the connection: the service raises it when something
    /// changed for this app (the module's text says what). Then `ready`, and ask every open socket and lookup.
    ///
    /// When a call answers EPIPE or ETIMEDOUT the connection is gone, and with it every socket and lookup (`is_connected`).
    /// The wait ends by itself and the next call connects again; while the service restarts that call is refused, and a timer
    /// ends the wait a second after each refusal (`client::RETRY_US`).
    pub fn connect_with(os: O, hub: &mut Hub<O>) -> Result<Self> {
        let (c, bit) = Client::connect_with(os, id::NET, hub)?;
        let mut net = Net { c, bit: Some(bit), pace: None };
        if os.features() & feat::EP_SIGNAL == 0 {
            match Timer::new(hub.notify(), 1 << bit) {
                Ok(timer) => net.pace = Some(Pace { timer, running: false, open: 0, offline: false }),
                Err(e) => {
                    drop(net);
                    hub.free_bit(bit);
                    return Err(e);
                }
            }
        }
        Ok(net)
    }
    /// False after a call that lost the connection or could not make it again: the sockets and lookups are gone.
    pub fn is_connected(&self) -> bool {
        self.c.is_connected()
    }
    /// The hub bit that means "ask the sockets"; None after a plain `connect`.
    pub fn bit(&self) -> Option<u32> {
        self.bit
    }
    /// Whether `bits` from `Hub::wait` say that something may have changed. It is also raised when the service ended, when a
    /// call did not get through and a second after a refused connect: the next call then tells.
    pub fn ready(&self, bits: u32) -> bool {
        self.bit.is_some_and(|b| fired(bits, b))
    }
    /// Whether the service raises the bit itself. If not (a kernel without EP_SIGNAL) a timer raises it every 20 ms while a
    /// socket or a lookup is open, or a call (NETDOWN, NETUNREACH) or the last `info` or `addrs` found no
    /// network; the app does nothing else for it.
    pub fn signals(&self) -> bool {
        self.bit.is_some() && self.pace.is_none()
    }

    /// One more thing to look at, or one less.
    fn watch(&mut self, more: bool) {
        if let Some(p) = &mut self.pace {
            p.open = if more { p.open + 1 } else { p.open.saturating_sub(1) };
            p.offline &= !more;
        }
        self.keep_pace();
    }
    fn keep_pace(&mut self) {
        let clock = Clock(self.c.os());
        if let Some(p) = &mut self.pace {
            // a timer of our own does not refuse, and the call that led here has its own result
            let _ = p.update(clock);
        }
    }

    fn call<'b>(&mut self, req: &Request<'_>, b: &'b mut [u8; MSG_MAX]) -> Result<Reply<'b>> {
        if let Some(p) = self.pace.as_mut().filter(|_| !self.c.is_connected()) {
            // the sockets went with the connection
            p.open = 0;
        }
        let r = self.c.call_plain::<_, Reply>(req, b);
        self.heed(r.as_ref().err());
        r
    }
    /// The network, or a way through it, is not there: something to look for, as an `info` without one.
    fn heed(&mut self, e: Option<&Error>) {
        if matches!(e, Some(&(Error::NETDOWN | Error::NETUNREACH))) {
            self.found(false);
        }
    }
    fn found(&mut self, network: bool) {
        if let Some(p) = &mut self.pace {
            p.offline = !network;
        }
        self.keep_pace();
    }

    /// A call whose reply carries nothing but its kind.
    fn ack(&mut self, req: &Request<'_>, want: fn(&Reply<'_>) -> bool) -> Result<()> {
        let mut b = [0; MSG_MAX];
        let r = self.call(req, &mut b)?;
        if want(&r) {
            Ok(())
        } else {
            Err(Error::PROTO)
        }
    }

    pub fn info(&mut self) -> Result<Info> {
        match self.call(&Request::Info, &mut [0; MSG_MAX])? {
            Reply::Info { link_up, has_v4, has_v6 } => {
                self.found(link_up && (has_v4 || has_v6));
                Ok(Info { link_up, has_v4, has_v6 })
            }
            _ => Err(Error::PROTO),
        }
    }

    /// The addresses, router and DNS servers the interface has now.
    pub fn addrs(&mut self) -> Result<AddrInfo> {
        // `AddrsReply` decodes this one body: the full `Reply` decoder is 3 KB an app that only asks for addresses need not carry
        let r = self.c.call_plain::<_, crate::abi::svc::net::AddrsReply>(&Request::Addrs, &mut [0; MSG_MAX]);
        self.heed(r.as_ref().err());
        let a = r?.0;
        self.found(a.link_up && (a.ipv4.is_some() || a.global6.is_some() || a.link_local.is_some()));
        Ok(a)
    }

    /// The NTP servers the network offered by DHCP (option 42); none when it offered none. A service older than the
    /// op answers an error, which is the caller's "no servers".
    pub fn ntp_servers(&mut self) -> Result<Addrs> {
        match self.call(&Request::NtpServers, &mut [0; MSG_MAX])? {
            Reply::NtpServers(l) => Ok(Addrs(l)),
            _ => Err(Error::PROTO),
        }
    }

    pub fn tcp(&mut self, family: Family) -> Result<Socket> {
        self.open(SockKind::Tcp, family)
    }

    pub fn udp(&mut self, family: Family) -> Result<Socket> {
        self.open(SockKind::Udp, family)
    }

    fn open(&mut self, kind: SockKind, family: Family) -> Result<Socket> {
        match self.call(&Request::Open { kind, family }, &mut [0; MSG_MAX])? {
            Reply::Sock(h) => {
                self.watch(true);
                Ok(Socket(h))
            }
            _ => Err(Error::PROTO),
        }
    }

    /// Starts a TCP connect to `addr`; poll `status` for `Established`.
    pub fn connect_addr(&mut self, s: Socket, addr: IpAddr, port: u16) -> Result<()> {
        self.ack(&Request::Connect { sock: s.0, addr, port }, |r| matches!(r, Reply::Connected))
    }

    /// Resolves `host` and connects (IPv6 first, bounded fallback); poll `status`.
    pub fn connect_host(&mut self, s: Socket, host: &str, port: u16) -> Result<()> {
        self.ack(&Request::ConnectHost { sock: s.0, port, host }, |r| matches!(r, Reply::Connecting))
    }

    /// Listens on `port` (needs `cap::NET_LISTEN`); the socket becomes `Established` when a peer connects, and the app
    /// opens another to listen again.
    pub fn listen(&mut self, s: Socket, port: u16) -> Result<()> {
        self.ack(&Request::Listen { sock: s.0, port }, |r| matches!(r, Reply::Listening))
    }

    /// Binds a UDP socket to `port` (0: any; needs `cap::NET_LISTEN` either way).
    pub fn bind(&mut self, s: Socket, port: u16) -> Result<()> {
        self.ack(&Request::Bind { sock: s.0, port }, |r| matches!(r, Reply::Bound))
    }

    /// Queues up to `DATA_MAX` bytes of `data`; the count taken. `AGAIN` when the send buffer is full.
    pub fn send(&mut self, s: Socket, data: &[u8]) -> Result<usize> {
        let n = data.len().min(DATA_MAX);
        match self.call(&Request::Send { sock: s.0, data: &data[..n] }, &mut [0; MSG_MAX])? {
            Reply::Sent(k) if usize::from(k) <= n => Ok(usize::from(k)),
            _ => Err(Error::PROTO),
        }
    }

    /// Reads up to `buf.len()` (at most `DATA_MAX`) bytes; `Ok(0)` is the end of the stream, `AGAIN` nothing yet.
    pub fn recv(&mut self, s: Socket, buf: &mut [u8]) -> Result<usize> {
        let max = buf.len().min(DATA_MAX);
        if max == 0 {
            return Err(Error::INVAL);
        }
        let mut b = [0; MSG_MAX];
        match self.call(&Request::Recv { sock: s.0, max: max as u8 }, &mut b)? {
            Reply::Data(d) if d.len() <= max => {
                buf[..d.len()].copy_from_slice(d);
                Ok(d.len())
            }
            _ => Err(Error::PROTO),
        }
    }

    pub fn send_to(&mut self, s: Socket, addr: IpAddr, port: u16, data: &[u8]) -> Result<()> {
        let n = data.len().min(DATA_MAX);
        self.ack(&Request::SendTo { sock: s.0, addr, port, data: &data[..n] }, |r| matches!(r, Reply::SentTo))
    }

    /// One datagram: its length, sender address and port. `AGAIN` when none is queued.
    pub fn recv_from(&mut self, s: Socket, buf: &mut [u8]) -> Result<(usize, IpAddr, u16)> {
        let max = buf.len().min(DATA_MAX);
        if max == 0 {
            return Err(Error::INVAL);
        }
        let mut b = [0; MSG_MAX];
        match self.call(&Request::RecvFrom { sock: s.0, max: max as u8 }, &mut b)? {
            Reply::From { addr, port, data } if data.len() <= max => {
                buf[..data.len()].copy_from_slice(data);
                Ok((data.len(), addr, port))
            }
            _ => Err(Error::PROTO),
        }
    }

    pub fn status(&mut self, s: Socket) -> Result<SockStatus> {
        match self.call(&Request::Status { sock: s.0 }, &mut [0; MSG_MAX])? {
            Reply::Status(st) => Ok(st),
            _ => Err(Error::PROTO),
        }
    }

    /// Graceful close of the sending side (FIN); keep reading until `recv` returns 0, then `release`.
    pub fn close(&mut self, s: Socket) -> Result<()> {
        self.ack(&Request::Close { sock: s.0 }, |r| matches!(r, Reply::Closed))
    }

    /// Abandons a connect in progress (and any resolving); the socket is idle again.
    pub fn cancel(&mut self, s: Socket) -> Result<()> {
        self.ack(&Request::Cancel { sock: s.0 }, |r| matches!(r, Reply::Cancelled))
    }

    /// Frees the socket (an established connection is reset) and its quota.
    pub fn release(&mut self, s: Socket) -> Result<()> {
        self.ack(&Request::Release { sock: s.0 }, |r| matches!(r, Reply::Released))?;
        self.watch(false);
        Ok(())
    }

    pub fn dns_start(&mut self, host: &str, family: Family) -> Result<Lookup> {
        match self.call(&Request::DnsStart { family, host }, &mut [0; MSG_MAX])? {
            Reply::DnsStarted(id) => {
                self.watch(true);
                Ok(Lookup(id))
            }
            _ => Err(Error::PROTO),
        }
    }

    /// `Ok(None)` while the lookup runs; `Ok(Some)` once, then the lookup is gone. A failure is the error (`NOENT` for
    /// a name that does not exist, `HOSTUNREACH` without a DNS server, `TIMEDOUT`).
    pub fn dns_poll(&mut self, l: Lookup) -> Result<Option<Addrs>> {
        let r = match self.call(&Request::DnsPoll { id: l.0 }, &mut [0; MSG_MAX]) {
            Ok(Reply::DnsPending) => return Ok(None),
            // still there, or gone and counted off already
            Err(e @ (Error::AGAIN | Error::BADF)) => return Err(e),
            Ok(Reply::DnsDone(a)) => Ok(Some(Addrs(a))),
            Ok(_) => Err(Error::PROTO),
            Err(e) => Err(e),
        };
        self.watch(false);
        r
    }

    pub fn dns_cancel(&mut self, l: Lookup) -> Result<()> {
        self.ack(&Request::DnsCancel { id: l.0 }, |r| matches!(r, Reply::DnsCancelled))?;
        self.watch(false);
        Ok(())
    }

    /// Polls `step` until it yields `Some` or fails, calling `wait` between polls at most `tries` times (then
    /// `TIMEDOUT`). `wait` is where the app sleeps or waits for an event. Use it for `lookup` and for a connect:
    /// `net.wait_for(32, || sleep(), |n| Ok(n.status(s)?.established()))`.
    pub fn wait_for<T>(
        &mut self,
        tries: u32,
        mut wait: impl FnMut(),
        mut step: impl FnMut(&mut Self) -> Result<Option<T>>,
    ) -> Result<T> {
        for _ in 0..tries {
            if let Some(v) = step(self)? {
                return Ok(v);
            }
            wait();
        }
        Err(Error::TIMEDOUT)
    }

    /// Waits until `step` yields `Some` or fails, for at most `timeout` (then `TIMEDOUT`): it runs at once, and again each
    /// time the service says that something changed. `AGAIN` from it is "nothing yet", so a read is
    /// `net.wait_on(&hub, t, |n| n.recv(s, &mut buf).map(Some))`. Needs `connect_with` and its hub (`INVAL` without).
    ///
    /// Only the network ends this wait. What the other sources of the hub signal meanwhile is kept for the next `Hub::wait`,
    /// and so is this connection's bit, because `step` looked at one thing only. An app that shows a key press at once waits on
    /// the hub itself instead.
    pub fn wait_on<T>(
        &mut self,
        hub: &Hub<O>,
        timeout: Duration,
        mut step: impl FnMut(&mut Self) -> Result<Option<T>>,
    ) -> Result<T> {
        let bit = self.bit.ok_or(Error::INVAL)?;
        let deadline = Clock(self.c.os()).now()?.as_micros().saturating_add(micros(timeout));
        let mut woken = false;
        let r = loop {
            match step(self) {
                Ok(Some(v)) => break Ok(v),
                Ok(None) | Err(Error::AGAIN) => {}
                Err(e) => break Err(e),
            }
            match hub.wait_bit(bit, deadline) {
                Ok(true) => woken = true,
                Ok(false) => break Err(Error::TIMEDOUT),
                Err(e) => break Err(e),
            }
        };
        if woken {
            hub.put_back(bit);
        }
        r
    }

    /// A whole lookup with `wait_on`. A literal address answers at once, as in `lookup`.
    pub fn lookup_on(&mut self, hub: &Hub<O>, host: &str, family: Family, timeout: Duration) -> Result<Addrs> {
        self.resolve(host, family, |n, l| n.wait_on(hub, timeout, |n| n.dns_poll(l)))
    }

    /// A whole lookup: start, then poll with `wait` between polls. A literal address answers at once, without a
    /// request to the service (the resolver only knows names).
    pub fn lookup(&mut self, host: &str, family: Family, tries: u32, wait: impl FnMut()) -> Result<Addrs> {
        self.resolve(host, family, |n, l| n.wait_for(tries, wait, |n| n.dns_poll(l)))
    }

    fn resolve(
        &mut self,
        host: &str,
        family: Family,
        finish: impl FnOnce(&mut Self, Lookup) -> Result<Addrs>,
    ) -> Result<Addrs> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return literal(ip, family);
        }
        let l = self.dns_start(host, family)?;
        let r = finish(self, l);
        if r.is_err() {
            // a lookup that timed out here is still running in the service: free its slot
            let _ = self.dns_cancel(l);
        }
        r
    }
}

/// A literal address as its own lookup result. A family the address is not of has no address for the request, which
/// the resolver reports as `NOENT` for a name, so a literal reports the same.
fn literal(ip: IpAddr, family: Family) -> Result<Addrs> {
    let fits = matches!((family, ip), (Family::Any, _) | (Family::V4, IpAddr::V4(_)) | (Family::V6, IpAddr::V6(_)));
    if !fits {
        return Err(Error::NOENT);
    }
    let mut a = [None; ADDRS_MAX];
    a[0] = Some(ip);
    Ok(Addrs(a))
}

/// Convenience on the status: a connect is finished when it is `Established` (or has `Failed`, see `error`).
pub trait StatusExt {
    fn established(&self) -> bool;
    /// The error a failed socket ended with (a positive errno magnitude), if any.
    fn failed(&self) -> Option<Error>;
}

impl StatusExt for SockStatus {
    fn established(&self) -> bool {
        self.phase == Phase::Established
    }
    fn failed(&self) -> Option<Error> {
        (self.phase == Phase::Failed).then(|| Error(-(self.error as isize)))
    }
}

#[cfg(test)]
mod wait_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::abi::svc::net as wire;
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;
    use core::net::{Ipv4Addr, Ipv6Addr};

    const V6: IpAddr = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 9, 0, 0, 0, 0, 9));
    const V4: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 9, 0, 9));

    /// A tiny scripted server: one TCP socket (handle 0x0100_0001) that echoes after `Established`, and a lookup that
    /// is pending twice.
    fn serve(os: &MockOs) {
        let mut sent = std::vec::Vec::new();
        let mut polls = 0;
        let mut st = 0; // 0 idle, 1 connecting, 2 established
        os.serve(id::NET, move |_, bytes| {
            let (h, req) = msg::decode::<wire::Request>(bytes).unwrap();
            use wire::Request as R;
            match req.unwrap() {
                R::Info => reply(&h, &Reply::Info { link_up: true, has_v4: true, has_v6: true }, None),
                R::Open { .. } => reply(&h, &Reply::Sock(0x0100_0001), None),
                R::ConnectHost { host: "nope.test", .. } => error(&h, crate::abi::err::ENOENT),
                R::Connect { addr, .. } if addr == V4 => {
                    st = 1;
                    reply(&h, &Reply::Connected, None)
                }
                R::ConnectHost { .. } => {
                    st = 1;
                    reply(&h, &Reply::Connecting, None)
                }
                R::Status { .. } => {
                    if st == 1 {
                        st = 2;
                    }
                    let phase = if st == 2 { Phase::Established } else { Phase::Idle };
                    let s = SockStatus {
                        phase,
                        can_send: st == 2,
                        can_recv: !sent.is_empty(),
                        send_space: 100,
                        recv_avail: sent.len() as u16,
                        error: 0,
                        peer: Some((V6, 7)),
                    };
                    reply(&h, &Reply::Status(s), None)
                }
                R::Send { data, .. } => {
                    sent.extend_from_slice(data);
                    reply(&h, &Reply::Sent(data.len() as u16), None)
                }
                R::Recv { max, .. } => {
                    if sent.is_empty() {
                        return error(&h, crate::abi::err::EAGAIN);
                    }
                    let n = sent.len().min(max as usize);
                    let d: std::vec::Vec<u8> = sent.drain(..n).collect();
                    reply(&h, &Reply::Data(&d), None)
                }
                R::DnsStart { .. } => reply(&h, &Reply::DnsStarted(0x0102), None),
                R::DnsPoll { .. } => {
                    polls += 1;
                    if polls < 3 {
                        reply(&h, &Reply::DnsPending, None)
                    } else {
                        reply(&h, &Reply::DnsDone([Some(V6), Some(V4), None, None]), None)
                    }
                }
                R::DnsCancel { .. } => reply(&h, &Reply::DnsCancelled, None),
                R::Release { .. } => reply(&h, &Reply::Released, None),
                R::Close { .. } => reply(&h, &Reply::Closed, None),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
    }

    #[test]
    fn connect_by_name_poll_echo_and_release() {
        let os = MockOs::new();
        serve(&os);
        let mut n = Net::connect(&os).unwrap();
        assert_eq!(n.info(), Ok(Info { link_up: true, has_v4: true, has_v6: true }));
        let s = n.tcp(Family::Any).unwrap();
        n.connect_host(s, "dual.test", 7).unwrap();
        let st = n.wait_for(5, || {}, |n| Ok(Some(n.status(s)?).filter(StatusExt::established))).unwrap();
        assert_eq!(st.peer, Some((V6, 7)));
        assert_eq!(n.recv(s, &mut [0; 8]), Err(Error::AGAIN), "nothing is a plain AGAIN");
        assert_eq!(n.send(s, b"hello"), Ok(5));
        let mut b = [0u8; 8];
        assert_eq!(n.recv(s, &mut b), Ok(5));
        assert_eq!(&b[..5], b"hello");
        n.close(s).unwrap();
        n.release(s).unwrap();
    }

    #[test]
    fn a_long_send_is_cut_to_what_a_message_carries() {
        let os = MockOs::new();
        serve(&os);
        let mut n = Net::connect(&os).unwrap();
        let s = n.tcp(Family::V4).unwrap();
        assert_eq!(n.send(s, &[7u8; 1000]), Ok(DATA_MAX), "the caller loops over the rest");
        assert_eq!(n.recv(s, &mut []), Err(Error::INVAL));
    }

    #[test]
    fn lookup_polls_with_the_callers_wait_and_cancels_on_timeout() {
        let os = MockOs::new();
        serve(&os);
        let mut n = Net::connect(&os).unwrap();
        let mut waits = 0;
        let a = n.lookup("dual.test", Family::Any, 10, || waits += 1).unwrap();
        assert_eq!((a.first(), waits), (Some(V6), 2), "two pending answers, two waits");
        assert_eq!(a.iter().count(), 2);
        // too few tries: TIMEDOUT, and the lookup was cancelled (the mock would answer the cancel)
        let os = MockOs::new();
        serve(&os);
        let mut n = Net::connect(&os).unwrap();
        assert_eq!(n.lookup("dual.test", Family::Any, 2, || {}), Err(Error::TIMEDOUT));
    }

    /// A service that counts the requests it gets and fails each one: a literal must not reach it.
    fn counting(os: &MockOs) -> std::rc::Rc<std::cell::Cell<u32>> {
        let asked = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = asked.clone();
        os.serve(id::NET, move |_, bytes| {
            seen.set(seen.get() + 1);
            let (h, _) = msg::decode::<wire::Request>(bytes).unwrap();
            error(&h, crate::abi::err::ENOSYS)
        });
        asked
    }

    #[test]
    fn a_literal_address_answers_at_once_without_a_request() {
        const DOC4: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7));
        const DOC6: IpAddr = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 7));
        let os = MockOs::new();
        let asked = counting(&os);
        let mut n = Net::connect(&os).unwrap();
        asked.set(0);
        for (host, family, ip) in [
            ("192.0.2.7", Family::Any, DOC4),
            ("192.0.2.7", Family::V4, DOC4),
            ("2001:db8::7", Family::Any, DOC6),
            ("2001:db8::7", Family::V6, DOC6),
        ] {
            let a = n.lookup(host, family, 1, || {}).unwrap();
            assert_eq!((a.first(), a.iter().count()), (Some(ip), 1), "{host}");
        }
        assert_eq!(asked.get(), 0, "a literal never reaches the service");
    }

    #[test]
    fn a_literal_of_the_wrong_family_is_noent() {
        let os = MockOs::new();
        let asked = counting(&os);
        let mut n = Net::connect(&os).unwrap();
        asked.set(0);
        assert_eq!(n.lookup("192.0.2.7", Family::V6, 1, || {}), Err(Error::NOENT));
        assert_eq!(n.lookup("2001:db8::7", Family::V4, 1, || {}), Err(Error::NOENT));
        assert_eq!(asked.get(), 0);
    }

    #[test]
    fn a_name_still_goes_to_the_service() {
        let os = MockOs::new();
        let asked = counting(&os);
        let mut n = Net::connect(&os).unwrap();
        asked.set(0);
        assert!(n.lookup("dual.test", Family::Any, 1, || {}).is_err());
        assert_eq!(asked.get(), 1, "a name is one request to the resolver");
    }

    #[test]
    fn service_errors_surface_as_their_errnos_and_a_failed_status_names_its_error() {
        let os = MockOs::new();
        serve(&os);
        let mut n = Net::connect(&os).unwrap();
        let s = n.tcp(Family::Any).unwrap();
        assert_eq!(n.connect_host(s, "nope.test", 7), Err(Error::NOENT));
        let st = SockStatus {
            phase: Phase::Failed,
            can_send: false,
            can_recv: false,
            send_space: 0,
            recv_avail: 0,
            error: Error::NETDOWN.0.unsigned_abs() as u16,
            peer: None,
        };
        assert_eq!(st.failed(), Some(Error::NETDOWN));
        assert_eq!(Error::NETDOWN.name(), "ENETDOWN");
        assert!(!st.established());
    }

    #[test]
    fn a_reply_of_the_wrong_kind_is_a_protocol_error() {
        let os = MockOs::new();
        os.serve(id::NET, |_, bytes| {
            let (h, _) = msg::decode::<wire::Request>(bytes).unwrap();
            reply(&h, &Reply::Closed, None)
        });
        let mut n = Net::connect(&os).unwrap();
        // the transport rejects a reply whose op is not the request's
        assert_eq!(n.info(), Err(Error::PROTO));
    }
}
