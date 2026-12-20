//! Public vocabulary of the network service: families, capabilities, quotas, handles, errors, status.

use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Largest address list a DNS answer or status carries.
pub const ADDR_MAX: usize = 4;

/// Address family of a socket or a lookup. `Any` is the explicit dual-stack choice.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Family {
    V4,
    V6,
    Any,
}

impl Family {
    pub fn allows(self, a: &IpAddr) -> bool {
        matches!((self, a), (Family::Any, _) | (Family::V4, IpAddr::V4(_)) | (Family::V6, IpAddr::V6(_)))
    }
}

/// The process (or service client) that owns sockets; an index into the owner table.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct OwnerId(pub u8);

/// What an owner may do. Refusal without the capability is `Error::Denied`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Caps(pub u8);

impl Caps {
    pub const NONE: Caps = Caps(0);
    /// Outgoing TCP and DNS lookups.
    pub const CONNECT: Caps = Caps(1);
    /// TCP listen and UDP bind to a chosen port (incoming traffic).
    pub const LISTEN: Caps = Caps(2);
    /// UDP sockets, ephemeral port only unless LISTEN is held too.
    pub const UDP: Caps = Caps(4);
    pub const ALL: Caps = Caps(7);

    pub const fn has(self, c: Caps) -> bool {
        self.0 & c.0 == c.0
    }
    pub const fn with(self, c: Caps) -> Caps {
        Caps(self.0 | c.0)
    }
}

/// Per-owner limits. `bytes` counts the buffer bytes of the owner's sockets.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Quota {
    pub sockets: u8,
    pub bytes: u32,
    pub dns: u8,
}

/// A socket handle: slot index plus generation, so a handle that outlived its socket cannot reach a reused slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sock {
    pub(crate) udp: bool,
    pub(crate) idx: u8,
    pub(crate) gen_no: u8,
}

impl Sock {
    pub const fn is_udp(self) -> bool {
        self.udp
    }
    pub const fn to_raw(self) -> u32 {
        (self.udp as u32) << 16 | (self.idx as u32) << 8 | self.gen_no as u32
    }
    pub const fn from_raw(r: u32) -> Sock {
        Sock { udp: (r >> 16) & 1 == 1, idx: (r >> 8) as u8, gen_no: r as u8 }
    }
}

/// A DNS lookup handle (index plus generation).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DnsId {
    pub(crate) idx: u8,
    pub(crate) gen_no: u8,
}

impl DnsId {
    pub const fn to_raw(self) -> u16 {
        (self.idx as u16) << 8 | self.gen_no as u16
    }
    pub const fn from_raw(r: u16) -> DnsId {
        DnsId { idx: (r >> 8) as u8, gen_no: r as u8 }
    }
}

/// A UDP socket's readiness (`NetStack::udp_status`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct UdpStatus {
    pub bound: bool,
    pub can_recv: bool,
    pub can_send: bool,
    /// The link dropped since the socket was bound: rebind to use it again.
    pub lost: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// The owner is not registered.
    NoOwner,
    /// The owner lacks the capability.
    Denied,
    /// A per-owner quota is exhausted.
    Quota,
    /// No free slot in the shared table.
    NoSlot,
    /// Stale or foreign handle.
    Stale,
    /// The address does not fit the socket's family.
    Family,
    /// No usable local address or route for the family yet.
    NoRoute,
    /// The operation does not fit the socket's state.
    State,
    /// Nothing to read or no room to write right now.
    WouldBlock,
    /// The peer closed its half and everything was read.
    Eof,
    /// The link dropped (C6 reset, Wi-Fi loss); the socket was aborted. Release it.
    LinkLost,
    Refused,
    Reset,
    TimedOut,
    /// Not a valid host name, address or port.
    Invalid,
    /// No DNS server is known.
    NoDns,
    /// The lookup found nothing.
    NotFound,
}

/// A small fixed list of addresses (DNS results, DNS servers).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AddrList {
    list: [Option<IpAddr>; ADDR_MAX],
}

impl Default for AddrList {
    fn default() -> Self {
        AddrList::new()
    }
}

impl AddrList {
    pub const fn new() -> Self {
        AddrList { list: [None; ADDR_MAX] }
    }
    pub fn push(&mut self, a: IpAddr) -> bool {
        if self.iter().any(|x| x == a) {
            return true;
        }
        match self.list.iter_mut().find(|s| s.is_none()) {
            Some(s) => {
                *s = Some(a);
                true
            }
            None => false,
        }
    }
    pub fn iter(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.list.iter().flatten().copied()
    }
    pub fn len(&self) -> usize {
        self.iter().count()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, i: usize) -> Option<IpAddr> {
        self.iter().nth(i)
    }
    /// IPv6 first, each family in answer order (RFC 6724 would prefer v6 when a global address exists).
    pub fn v6_first(&self) -> AddrList {
        let mut out = AddrList::new();
        for a in self.iter().filter(IpAddr::is_ipv6).chain(self.iter().filter(IpAddr::is_ipv4)) {
            out.push(a);
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dad {
    /// IPv6 is switched off by configuration or the link is down.
    Off,
    Probing,
    /// The link-local address is ours.
    Done,
    /// Another node claimed the link-local address: IPv6 stays off on this link.
    Failed,
}

/// What the interface has configured right now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Status {
    pub link_up: bool,
    pub ipv4: Option<(Ipv4Addr, u8)>,
    pub gateway4: Option<Ipv4Addr>,
    pub link_local: Option<Ipv6Addr>,
    /// First global (SLAAC) address and its prefix length.
    pub global6: Option<(Ipv6Addr, u8)>,
    pub dad: Dad,
    pub dns: AddrList,
    /// NTP servers the network offered by DHCP (option 42); empty when none or on a static address (#872).
    pub ntp: AddrList,
    /// The scope id of link-local destinations: this stack has one interface.
    pub scope_id: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TcpPhase {
    /// Open but not connected or listening.
    Idle,
    /// Resolving or connecting.
    Connecting,
    Listening,
    Established,
    /// Closing, or closed after being established: read what is left, then release.
    Closed,
    /// Failed; `TcpStatus::error` says why.
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TcpStatus {
    pub phase: TcpPhase,
    pub can_send: bool,
    pub can_recv: bool,
    pub send_space: usize,
    pub recv_avail: usize,
    pub error: Option<Error>,
    pub peer: Option<(IpAddr, u16)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DnsState {
    Pending,
    Done(AddrList),
    Failed(Error),
}
