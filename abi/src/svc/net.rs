//! The network service (#770, `id::NET`): TCP and UDP sockets and DNS A/AAAA lookups over IPv4 and IPv6, served by the
//! net system process (`lichen-net` behind a U-mode service; the P4 runs the IP stack, the C6 only bridges Ethernet).
//!
//! **Handles, not descriptors.** `OPEN` returns a socket handle (a `u32`: slot and generation, opaque). Every later op names
//! it; a handle that outlived its socket (owner kill, link loss, release) answers `EBADF`. Sockets belong to the
//! connection's process, are counted against a per-process quota, and are all released when the process ends.
//!
//! **Capabilities** (`manifest::op_needs`, kernel-attested): every op that creates traffic needs `cap::NET`; `LISTEN`
//! and `BIND` to a chosen port (incoming traffic) also need `cap::NET_LISTEN`, which no SD app may hold. `INFO` and
//! `ADDRS` and `NTP_SERVERS` need nothing. A refused op is `EPERM`.
//!
//! **Nonblocking.** No op waits on the network: `RECV` with nothing queued is `EAGAIN`, `SEND` with a full buffer is
//! `EAGAIN`, `CONNECT` returns at once and `STATUS` says when it is `Established` or `Failed`. The SDK client polls (or
//! waits on the connection's event bit, when a later version adds one). `RECV` of 0 bytes with `Ok` is end of stream.
//!
//! **Family.** A socket is opened `V4`, `V6` or `Any` (dual-stack, the explicit choice). A destination of the other family
//! is `EAFNOSUPPORT`; `CONNECT_HOST` resolves per the socket's family and tries IPv6 first with a bounded fallback to
//! IPv4. Link-local IPv6 destinations carry no zone on the wire: the badge has one interface (scope 1).
//!
//! **Errors** are errnos on the reply (Linux numbers): `ENETDOWN` (link lost: release the socket), `ENETUNREACH` (no
//! address or route for the family), `ECONNREFUSED`, `ECONNRESET`, `ETIMEDOUT`, `EADDRINUSE`, `EAFNOSUPPORT`, `ENOMEM`
//! (quota or no slot), `EHOSTUNREACH` (no DNS server) and `ENOENT` (the name does not exist).
//!
//! Message size is small (`DATA_MAX` bytes of data a request); bulk transfer through shared memory is a later version.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub const VERSION: u8 = 1;
pub const VERSION_MIN: u8 = 1;

/// Data bytes one SEND, RECV, SENDTO or RECVFROM carries (a message holds at most 240 bytes of body).
pub const DATA_MAX: usize = 192;
/// Longest host name of a lookup or a connect-by-name (smoltcp's name limit is 128).
pub const HOST_MAX: usize = 128;
/// Addresses an ADDRS or DNS reply lists.
pub const ADDRS_MAX: usize = 4;

pub mod op {
    pub const INFO: u16 = 1;
    pub const OPEN: u16 = 2;
    pub const CONNECT: u16 = 3;
    pub const CONNECT_HOST: u16 = 4;
    pub const LISTEN: u16 = 5;
    pub const BIND: u16 = 6;
    pub const SEND: u16 = 7;
    pub const RECV: u16 = 8;
    pub const SENDTO: u16 = 9;
    pub const RECVFROM: u16 = 10;
    pub const STATUS: u16 = 11;
    pub const CLOSE: u16 = 12;
    pub const CANCEL: u16 = 13;
    pub const RELEASE: u16 = 14;
    pub const DNS_START: u16 = 15;
    pub const DNS_POLL: u16 = 16;
    pub const DNS_CANCEL: u16 = 17;
    pub const ADDRS: u16 = 18;
    /// The NTP servers the network offered (DHCP option 42), a list like the DNS servers (#872).
    pub const NTP_SERVERS: u16 = 19;
    pub const LAST: u16 = 19;
}

wire_enum! {
    pub enum SockKind {
        Tcp = 1,
        Udp = 2,
    }
}

wire_enum! {
    pub enum Family {
        Any = 0,
        V4 = 4,
        V6 = 6,
    }
}

wire_enum! {
    /// A TCP socket's phase (`lichen_net::TcpPhase`).
    pub enum Phase {
        Idle = 0,
        Connecting = 1,
        Listening = 2,
        Established = 3,
        /// Closing or closed after being established: read what is left, then release.
        Closed = 4,
        /// Failed: the error is `SockStatus::error`.
        Failed = 5,
    }
}

wire_enum! {
    /// Duplicate address detection of the link-local address.
    pub enum Dad {
        Off = 0,
        Probing = 1,
        Done = 2,
        Failed = 3,
    }
}

fn put_addr(w: &mut Writer, a: &IpAddr) -> WireResult<()> {
    match a {
        IpAddr::V4(v) => {
            w.u8(4)?;
            w.raw(&v.octets())
        }
        IpAddr::V6(v) => {
            w.u8(6)?;
            w.raw(&v.octets())
        }
    }
}

fn get_addr(r: &mut Reader) -> WireResult<IpAddr> {
    let tag = r.u8()?;
    let b = <[u8; 16]>::try_from(r.raw(16)?).map_err(|_| WireError::Short)?;
    match tag {
        // a v4 address uses the first 4 bytes; the rest must be zero so one value has one encoding
        4 if b.iter().skip(4).all(|&x| x == 0) => Ok(IpAddr::V4(Ipv4Addr::new(b[0], b[1], b[2], b[3]))),
        6 => Ok(IpAddr::V6(Ipv6Addr::from(b))),
        _ => Err(WireError::BadValue),
    }
}

fn put_addr_pad(w: &mut Writer, a: &IpAddr) -> WireResult<()> {
    match a {
        IpAddr::V4(v) => {
            w.u8(4)?;
            w.raw(&v.octets())?;
            w.raw(&[0; 12])
        }
        IpAddr::V6(_) => put_addr(w, a),
    }
}

fn host<'a>(r: &mut Reader<'a>) -> WireResult<&'a str> {
    let s = r.str(HOST_MAX)?;
    if s.is_empty() {
        return Err(WireError::BadValue);
    }
    Ok(s)
}

fn data<'a>(r: &mut Reader<'a>) -> WireResult<&'a [u8]> {
    r.bytes(DATA_MAX)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Info,
    Open { kind: SockKind, family: Family },
    Connect { sock: u32, addr: IpAddr, port: u16 },
    ConnectHost { sock: u32, port: u16, host: &'a str },
    Listen { sock: u32, port: u16 },
    Bind { sock: u32, port: u16 },
    Send { sock: u32, data: &'a [u8] },
    Recv { sock: u32, max: u8 },
    SendTo { sock: u32, addr: IpAddr, port: u16, data: &'a [u8] },
    RecvFrom { sock: u32, max: u8 },
    Status { sock: u32 },
    Close { sock: u32 },
    Cancel { sock: u32 },
    Release { sock: u32 },
    DnsStart { family: Family, host: &'a str },
    DnsPoll { id: u16 },
    DnsCancel { id: u16 },
    Addrs,
    NtpServers,
}

fn max_ok(m: u8) -> WireResult<u8> {
    if m >= 1 && m as usize <= DATA_MAX {
        Ok(m)
    } else {
        Err(WireError::BadValue)
    }
}

fn port_ok(p: u16) -> WireResult<u16> {
    if p != 0 {
        Ok(p)
    } else {
        Err(WireError::BadValue)
    }
}

impl Request<'_> {
    fn op_of(&self) -> u16 {
        match self {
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

    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Info | Request::Addrs | Request::NtpServers => Ok(()),
            Request::Open { kind, family } => {
                kind.put(w)?;
                family.put(w)
            }
            Request::Connect { sock, ref addr, port } => {
                w.u32(sock)?;
                put_addr_pad(w, addr)?;
                w.u16(port_ok(port)?)
            }
            Request::ConnectHost { sock, port, host } => {
                w.u32(sock)?;
                w.u16(port_ok(port)?)?;
                w.str(host, HOST_MAX)
            }
            Request::Listen { sock, port } | Request::Bind { sock, port } => {
                w.u32(sock)?;
                // Bind may say 0 for an ephemeral port; Listen may not (checked on decode by the op)
                w.u16(port)
            }
            Request::Send { sock, data } => {
                w.u32(sock)?;
                w.bytes(data, DATA_MAX)
            }
            Request::Recv { sock, max } | Request::RecvFrom { sock, max } => {
                w.u32(sock)?;
                w.u8(max_ok(max)?)
            }
            Request::SendTo { sock, ref addr, port, data } => {
                w.u32(sock)?;
                put_addr_pad(w, addr)?;
                w.u16(port_ok(port)?)?;
                w.bytes(data, DATA_MAX)
            }
            Request::Status { sock }
            | Request::Close { sock }
            | Request::Cancel { sock }
            | Request::Release { sock } => w.u32(sock),
            Request::DnsStart { family, host } => {
                family.put(w)?;
                w.str(host, HOST_MAX)
            }
            Request::DnsPoll { id } | Request::DnsCancel { id } => w.u16(id),
        }
    }
}

impl<'a> Request<'a> {
    fn get_body(o: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match o {
            op::INFO => Request::Info,
            op::ADDRS => Request::Addrs,
            op::NTP_SERVERS => Request::NtpServers,
            op::OPEN => Request::Open { kind: SockKind::get(r)?, family: Family::get(r)? },
            op::CONNECT => Request::Connect { sock: r.u32()?, addr: get_addr(r)?, port: port_ok(r.u16()?)? },
            op::CONNECT_HOST => Request::ConnectHost { sock: r.u32()?, port: port_ok(r.u16()?)?, host: host(r)? },
            op::LISTEN => Request::Listen { sock: r.u32()?, port: port_ok(r.u16()?)? },
            op::BIND => Request::Bind { sock: r.u32()?, port: r.u16()? },
            op::SEND => Request::Send { sock: r.u32()?, data: data(r)? },
            op::RECV => Request::Recv { sock: r.u32()?, max: max_ok(r.u8()?)? },
            op::SENDTO => {
                Request::SendTo { sock: r.u32()?, addr: get_addr(r)?, port: port_ok(r.u16()?)?, data: data(r)? }
            }
            op::RECVFROM => Request::RecvFrom { sock: r.u32()?, max: max_ok(r.u8()?)? },
            op::STATUS => Request::Status { sock: r.u32()? },
            op::CLOSE => Request::Close { sock: r.u32()? },
            op::CANCEL => Request::Cancel { sock: r.u32()? },
            op::RELEASE => Request::Release { sock: r.u32()? },
            op::DNS_START => Request::DnsStart { family: Family::get(r)?, host: host(r)? },
            op::DNS_POLL => Request::DnsPoll { id: r.u16()? },
            op::DNS_CANCEL => Request::DnsCancel { id: r.u16()? },
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request<'a>, id::NET, VERSION_MIN, VERSION, Kind::Request);

/// A socket's state (`STATUS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SockStatus {
    pub phase: Phase,
    pub can_send: bool,
    pub can_recv: bool,
    pub send_space: u16,
    pub recv_avail: u16,
    /// 0 when none, else the errno that ended the socket (a negative errno as its magnitude).
    pub error: u16,
    pub peer: Option<(IpAddr, u16)>,
}

/// What the interface has (`ADDRS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddrInfo {
    pub link_up: bool,
    pub dad: Dad,
    pub ipv4: Option<(Ipv4Addr, u8)>,
    pub gateway4: Option<Ipv4Addr>,
    pub link_local: Option<Ipv6Addr>,
    pub global6: Option<(Ipv6Addr, u8)>,
    pub dns: [Option<IpAddr>; ADDRS_MAX],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    /// `INFO`: whether the link is up and which families have an address.
    Info {
        link_up: bool,
        has_v4: bool,
        has_v6: bool,
    },
    Sock(u32),
    /// CONNECT started (it completes later: STATUS).
    Connected,
    /// CONNECT_HOST started: resolving, then connecting.
    Connecting,
    Listening,
    Bound,
    /// Bytes accepted by SEND.
    Sent(u16),
    /// Bytes read by RECV; empty is the end of the stream.
    Data(&'a [u8]),
    SentTo,
    From {
        addr: IpAddr,
        port: u16,
        data: &'a [u8],
    },
    Status(SockStatus),
    Closed,
    Cancelled,
    Released,
    DnsStarted(u16),
    /// A lookup in progress.
    DnsPending,
    /// A finished lookup: the addresses, IPv6 first. A failed one is an errno on the reply.
    DnsDone([Option<IpAddr>; ADDRS_MAX]),
    DnsCancelled,
    Addrs(AddrInfo),
    /// `NTP_SERVERS`: the servers the network offered, packed like a DNS list; empty when it offered none.
    NtpServers([Option<IpAddr>; ADDRS_MAX]),
}

fn put_opt_v4(w: &mut Writer, a: &Option<(Ipv4Addr, u8)>) -> WireResult<()> {
    match a {
        None => w.u8(0),
        Some((ip, p)) => {
            w.u8(1)?;
            w.raw(&ip.octets())?;
            w.u8(*p)
        }
    }
}

fn get_opt_v4(r: &mut Reader) -> WireResult<Option<(Ipv4Addr, u8)>> {
    Ok(match r.u8()? {
        0 => None,
        1 => {
            let o = r.raw(4)?;
            let p = r.u8()?;
            if p > 32 {
                return Err(WireError::BadValue);
            }
            Some((Ipv4Addr::new(o[0], o[1], o[2], o[3]), p))
        }
        _ => return Err(WireError::BadValue),
    })
}

fn put_opt6(w: &mut Writer, a: &Option<Ipv6Addr>) -> WireResult<()> {
    match a {
        None => w.u8(0),
        Some(ip) => {
            w.u8(1)?;
            w.raw(&ip.octets())
        }
    }
}

fn get_16(r: &mut Reader) -> WireResult<Ipv6Addr> {
    let b = r.raw(16)?;
    <[u8; 16]>::try_from(b).map(Ipv6Addr::from).map_err(|_| WireError::Short)
}

fn get_opt6(r: &mut Reader) -> WireResult<Option<Ipv6Addr>> {
    Ok(match r.u8()? {
        0 => None,
        1 => Some(get_16(r)?),
        _ => return Err(WireError::BadValue),
    })
}

fn put_list(w: &mut Writer, l: &[Option<IpAddr>; ADDRS_MAX]) -> WireResult<()> {
    // packed: a count, then that many addresses; holes are not representable (one encoding per value)
    let n = l.iter().take_while(|a| a.is_some()).count();
    if l.iter().skip(n).any(Option::is_some) {
        return Err(WireError::BadValue);
    }
    w.u8(n as u8)?;
    l.iter().flatten().try_for_each(|a| put_addr_pad(w, a))
}

fn get_list(r: &mut Reader) -> WireResult<[Option<IpAddr>; ADDRS_MAX]> {
    let n = r.u8()? as usize;
    if n > ADDRS_MAX {
        return Err(WireError::BadValue);
    }
    let mut out = [None; ADDRS_MAX];
    for slot in out.iter_mut().take(n) {
        *slot = Some(get_addr(r)?);
    }
    Ok(out)
}

impl Reply<'_> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Info { .. } => op::INFO,
            Reply::Sock(_) => op::OPEN,
            Reply::Connected => op::CONNECT,
            Reply::Connecting => op::CONNECT_HOST,
            Reply::Listening => op::LISTEN,
            Reply::Bound => op::BIND,
            Reply::Sent(_) => op::SEND,
            Reply::Data(_) => op::RECV,
            Reply::SentTo => op::SENDTO,
            Reply::From { .. } => op::RECVFROM,
            Reply::Status(_) => op::STATUS,
            Reply::Closed => op::CLOSE,
            Reply::Cancelled => op::CANCEL,
            Reply::Released => op::RELEASE,
            Reply::DnsStarted(_) => op::DNS_START,
            Reply::DnsPending | Reply::DnsDone(_) => op::DNS_POLL,
            Reply::DnsCancelled => op::DNS_CANCEL,
            Reply::Addrs(_) => op::ADDRS,
            Reply::NtpServers(_) => op::NTP_SERVERS,
        }
    }

    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Info { link_up, has_v4, has_v6 } => {
                w.u8(u8::from(link_up) | u8::from(has_v4) << 1 | u8::from(has_v6) << 2)
            }
            Reply::Sock(s) => w.u32(s),
            Reply::Connected
            | Reply::Connecting
            | Reply::Listening
            | Reply::Bound
            | Reply::SentTo
            | Reply::Closed
            | Reply::Cancelled
            | Reply::Released
            | Reply::DnsCancelled => Ok(()),
            Reply::Sent(n) => w.u16(n),
            Reply::Data(d) => w.bytes(d, DATA_MAX),
            Reply::From { ref addr, port, data } => {
                put_addr_pad(w, addr)?;
                w.u16(port)?;
                w.bytes(data, DATA_MAX)
            }
            Reply::Status(ref s) => {
                s.phase.put(w)?;
                w.u8(u8::from(s.can_send) | u8::from(s.can_recv) << 1)?;
                w.u16(s.send_space)?;
                w.u16(s.recv_avail)?;
                w.u16(s.error)?;
                match &s.peer {
                    None => w.u8(0),
                    Some((a, p)) => {
                        w.u8(1)?;
                        put_addr_pad(w, a)?;
                        w.u16(*p)
                    }
                }
            }
            Reply::DnsStarted(id) => w.u16(id),
            Reply::DnsPending => w.u8(0),
            Reply::DnsDone(ref l) => {
                w.u8(1)?;
                put_list(w, l)
            }
            Reply::NtpServers(ref l) => put_list(w, l),
            Reply::Addrs(ref a) => {
                a.dad.put(w)?;
                w.u8(u8::from(a.link_up))?;
                put_opt_v4(w, &a.ipv4)?;
                w.u8(u8::from(a.gateway4.is_some()))?;
                if let Some(g) = a.gateway4 {
                    w.raw(&g.octets())?;
                }
                put_opt6(w, &a.link_local)?;
                match a.global6 {
                    None => w.u8(0)?,
                    Some((ip, p)) => {
                        w.u8(1)?;
                        w.raw(&ip.octets())?;
                        w.u8(p)?;
                    }
                }
                put_list(w, &a.dns)
            }
        }
    }
}

impl<'a> Reply<'a> {
    fn get_body(o: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match o {
            op::INFO => {
                let f = r.u8()?;
                if f > 7 {
                    return Err(WireError::BadValue);
                }
                Reply::Info { link_up: f & 1 != 0, has_v4: f & 2 != 0, has_v6: f & 4 != 0 }
            }
            op::OPEN => Reply::Sock(r.u32()?),
            op::CONNECT => Reply::Connected,
            op::CONNECT_HOST => Reply::Connecting,
            op::LISTEN => Reply::Listening,
            op::BIND => Reply::Bound,
            op::SEND => Reply::Sent(r.u16()?),
            op::RECV => Reply::Data(data(r)?),
            op::SENDTO => Reply::SentTo,
            op::RECVFROM => Reply::From { addr: get_addr(r)?, port: r.u16()?, data: data(r)? },
            op::STATUS => {
                let phase = Phase::get(r)?;
                let f = r.u8()?;
                if f > 3 {
                    return Err(WireError::BadValue);
                }
                let (send_space, recv_avail, error) = (r.u16()?, r.u16()?, r.u16()?);
                let peer = match r.u8()? {
                    0 => None,
                    1 => Some((get_addr(r)?, r.u16()?)),
                    _ => return Err(WireError::BadValue),
                };
                Reply::Status(SockStatus {
                    phase,
                    can_send: f & 1 != 0,
                    can_recv: f & 2 != 0,
                    send_space,
                    recv_avail,
                    error,
                    peer,
                })
            }
            op::CLOSE => Reply::Closed,
            op::CANCEL => Reply::Cancelled,
            op::RELEASE => Reply::Released,
            op::DNS_START => Reply::DnsStarted(r.u16()?),
            op::DNS_POLL => match r.u8()? {
                0 => Reply::DnsPending,
                1 => Reply::DnsDone(get_list(r)?),
                _ => return Err(WireError::BadValue),
            },
            op::DNS_CANCEL => Reply::DnsCancelled,
            op::NTP_SERVERS => Reply::NtpServers(get_list(r)?),
            op::ADDRS => Reply::Addrs(get_addrs(r)?),
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply<'a>, id::NET, VERSION_MIN, VERSION, Kind::Reply);

fn get_addrs(r: &mut Reader<'_>) -> WireResult<AddrInfo> {
    let dad = Dad::get(r)?;
    let link_up = r.bool()?;
    let ipv4 = get_opt_v4(r)?;
    let gateway4 = match r.u8()? {
        0 => None,
        1 => {
            let o = r.raw(4)?;
            Some(Ipv4Addr::new(o[0], o[1], o[2], o[3]))
        }
        _ => return Err(WireError::BadValue),
    };
    let link_local = get_opt6(r)?;
    let global6 = match r.u8()? {
        0 => None,
        1 => {
            let ip = get_16(r)?;
            let p = r.u8()?;
            if p > 128 {
                return Err(WireError::BadValue);
            }
            Some((ip, p))
        }
        _ => return Err(WireError::BadValue),
    };
    Ok(AddrInfo { link_up, dad, ipv4, gateway4, link_local, global6, dns: get_list(r)? })
}

/// The `ADDRS` reply alone, for a client that asks for nothing else: it decodes this one body instead of every `Reply`
/// (a core app's text is 64 KiB, and the full decoder is 3 KB of it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddrsReply(pub AddrInfo);

impl<'a> crate::msg::Payload<'a> for AddrsReply {
    const SERVICE: u16 = id::NET;
    const VERSION_MIN: u8 = VERSION_MIN;
    const VERSION: u8 = VERSION;
    const KIND: Kind = Kind::Reply;
    fn op(&self) -> u16 {
        op::ADDRS
    }
    fn put(&self, version: u8, w: &mut Writer) -> WireResult<()> {
        crate::msg::Payload::put(&Reply::Addrs(self.0), version, w)
    }
    fn get(op: u16, _version: u8, r: &mut Reader<'a>) -> WireResult<Self> {
        if op != op::ADDRS {
            return Err(WireError::UnknownOp);
        }
        get_addrs(r).map(AddrsReply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;

    const V4: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9));
    const V6: IpAddr = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 9));

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(
            Request,
            &[
                Request::Info,
                Request::Addrs,
                Request::NtpServers,
                Request::Open { kind: SockKind::Tcp, family: Family::Any },
                Request::Open { kind: SockKind::Udp, family: Family::V6 },
                Request::Connect { sock: 1, addr: V4, port: 80 },
                Request::Connect { sock: 1, addr: V6, port: 443 },
                Request::ConnectHost { sock: 2, port: 80, host: "example.test" },
                Request::Listen { sock: 3, port: 8080 },
                Request::Bind { sock: 4, port: 0 },
                Request::Send { sock: 5, data: b"hello" },
                Request::Recv { sock: 5, max: 192 },
                Request::SendTo { sock: 6, addr: V6, port: 53, data: b"q" },
                Request::RecvFrom { sock: 6, max: 1 },
                Request::Status { sock: 7 },
                Request::Close { sock: 7 },
                Request::Cancel { sock: 7 },
                Request::Release { sock: 7 },
                Request::DnsStart { family: Family::Any, host: "a.test" },
                Request::DnsPoll { id: 0x0102 },
                Request::DnsCancel { id: 0x0102 },
            ]
        );
        assert!((op::INFO..=op::LAST).all(|o| ops[o as usize]), "every op has a sample");
    }

    #[test]
    fn fuzz_replies() {
        let status = SockStatus {
            phase: Phase::Established,
            can_send: true,
            can_recv: false,
            send_space: 2000,
            recv_avail: 0,
            error: 0,
            peer: Some((V6, 443)),
        };
        let info = AddrInfo {
            link_up: true,
            dad: Dad::Done,
            ipv4: Some((Ipv4Addr::new(10, 0, 0, 50), 24)),
            gateway4: Some(Ipv4Addr::new(10, 0, 0, 1)),
            link_local: Some(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
            global6: Some((Ipv6Addr::new(0x2001, 0xdb8, 1, 0, 0, 0, 0, 5), 64)),
            dns: [Some(V4), Some(V6), None, None],
        };
        let ops = check_payload!(
            Reply,
            &[
                Reply::Info { link_up: true, has_v4: false, has_v6: true },
                Reply::Sock(0x0001_0203),
                Reply::Connected,
                Reply::Connecting,
                Reply::Listening,
                Reply::Bound,
                Reply::Sent(192),
                Reply::Data(b""),
                Reply::Data(b"abc"),
                Reply::SentTo,
                Reply::From { addr: V4, port: 53, data: b"x" },
                Reply::Status(status),
                Reply::Status(SockStatus { peer: None, phase: Phase::Failed, error: 111, ..status }),
                Reply::Closed,
                Reply::Cancelled,
                Reply::Released,
                Reply::DnsStarted(9),
                Reply::DnsPending,
                Reply::DnsDone([Some(V6), Some(V4), None, None]),
                Reply::DnsCancelled,
                Reply::Addrs(info),
                Reply::NtpServers([Some(V4), Some(V6), None, None]),
                Reply::NtpServers([None; ADDRS_MAX]),
                Reply::Addrs(AddrInfo {
                    ipv4: None,
                    gateway4: None,
                    link_local: None,
                    global6: None,
                    dns: [None; ADDRS_MAX],
                    link_up: false,
                    dad: Dad::Off
                }),
            ]
        );
        assert!((op::INFO..=op::LAST).all(|o| ops[o as usize]), "every op has a sample");
    }

    #[test]
    fn bounds_hold_on_both_sides() {
        let mut buf = [0u8; 256];
        let long = [0u8; DATA_MAX + 1];
        let mut w = |r: &Request| r.put_body(&mut Writer::new(&mut buf));
        assert_eq!(w(&Request::Send { sock: 1, data: &long }), Err(WireError::TooLong));
        assert_eq!(w(&Request::Recv { sock: 1, max: 0 }), Err(WireError::BadValue));
        assert_eq!(w(&Request::Recv { sock: 1, max: 193 }), Err(WireError::BadValue));
        assert_eq!(w(&Request::Connect { sock: 1, addr: V4, port: 0 }), Err(WireError::BadValue));
        // a host name of 129 bytes, an empty one and one with a NUL never decode
        let mut b = [0u8; 256];
        let mut wr = Writer::new(&mut b);
        wr.u8(Family::Any as u8).unwrap();
        wr.u16(0).unwrap();
        assert_eq!(Request::get_body(op::DNS_START, &mut Reader::new(&b[..3])), Err(WireError::BadValue));
        let mut wr = Writer::new(&mut b);
        wr.u8(Family::Any as u8).unwrap();
        wr.str("a\0b", 8).ok();
        assert!(Request::get_body(op::DNS_START, &mut Reader::new(&b[..6])).is_err());
    }

    #[test]
    fn an_address_has_one_encoding() {
        // a v4 tag with a nonzero tail, and an unknown tag, are refused
        let mut b = [0u8; 17];
        b[0] = 4;
        b[10] = 1;
        assert_eq!(get_addr(&mut Reader::new(&b)), Err(WireError::BadValue));
        b[0] = 5;
        assert_eq!(get_addr(&mut Reader::new(&b)), Err(WireError::BadValue));
    }

    #[test]
    fn the_capabilities_a_net_op_needs() {
        use crate::manifest::{cap, op_needs};
        let n = |o| op_needs(id::NET, o);
        for o in [op::INFO, op::ADDRS, op::NTP_SERVERS] {
            assert_eq!(n(o), 0, "read-only status needs nothing");
        }
        for o in [op::OPEN, op::CONNECT, op::CONNECT_HOST, op::SEND, op::RECV, op::SENDTO, op::DNS_START, op::STATUS] {
            assert_eq!(n(o), cap::NET, "op {o}");
        }
        for o in [op::LISTEN, op::BIND] {
            assert_eq!(n(o), cap::NET | cap::NET_LISTEN, "incoming traffic is a second capability, op {o}");
        }
    }

    #[test]
    fn addrs_reply_decodes_what_the_full_reply_encodes_and_nothing_else() {
        use crate::msg::{decode, encode};
        let info = AddrInfo {
            link_up: true,
            dad: Dad::Done,
            ipv4: Some((Ipv4Addr::new(10, 0, 0, 50), 24)),
            gateway4: None,
            link_local: Some(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
            global6: None,
            dns: [None; ADDRS_MAX],
        };
        let mut buf = [0u8; crate::msg::MSG_MAX];
        let n = encode(&Reply::Addrs(info), 7, &mut buf).unwrap();
        let (_, lean) = decode::<AddrsReply>(&buf[..n]).unwrap();
        assert_eq!(lean, Ok(AddrsReply(info)));
        let n = encode(&Reply::Connected, 7, &mut buf).unwrap();
        assert!(!matches!(decode::<AddrsReply>(&buf[..n]), Ok((_, Ok(_)))));
    }
}
