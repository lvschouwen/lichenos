//! Memory classes and the storage a stack is built on. The big parts (socket buffers) are carved from one byte arena
//! the caller provides, which is the service's heap block in PSRAM (`manifest::service_heap_block`, #770); the small
//! typed parts (UDP packet metadata, DNS query slots, smoltcp's socket slots) are [`Aux`] and a slot array, so
//! nothing here needs an allocator or `unsafe`.

use smoltcp::iface::SocketStorage;
use smoltcp::socket::{dns, udp};

use crate::types::Error;

/// Most TCP and UDP sockets any class holds (array bounds of the tables).
pub const MAX_TCP: usize = 16;
pub const MAX_UDP: usize = 8;
/// What the apps may have together of the lookups: as many as two lookups of both families take (#968); one app has at
/// most half while another is there. The rest of the
/// slots are the time sync's, so that the clock can always be synchronised.
pub const APP_LOOKUPS: usize = 4;
pub const APP_QUERIES: usize = 4;
/// Lookups in flight, all classes: the apps' and the time sync's one.
pub const DNS_SLOTS: usize = APP_LOOKUPS + 1;
/// Queries in flight: one of each family per lookup, so the time sync's takes two.
pub const DNS_QUERIES: usize = APP_QUERIES + 2;
/// UDP sockets one app may hold (#968). The apps together hold at most all of the class but one, which is the time
/// sync's. Known use: one socket at a time (the SDK's SNTP, nettool).
pub const UDP_PER_APP: usize = 2;
/// Bytes of a DHCP reply kept (a reply with a long option list is cut: smoltcp then keeps only what it parsed).
pub const DHCP_RX: usize = 640;
/// Datagrams queued per UDP socket and direction.
pub const UDP_PKTS: usize = 4;
/// Sockets in smoltcp's set beyond the TCP and UDP ones: DNS and DHCP.
const EXTRA_SOCKETS: usize = 2;
/// Slots the socket set needs for the largest class.
pub const MAX_SLOTS: usize = MAX_TCP + MAX_UDP + EXTRA_SOCKETS;

/// How many sockets a stack holds and how big their buffers are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Class {
    pub tcp: usize,
    pub udp: usize,
    /// Bytes per TCP receive buffer (the window a peer sees) and per transmit buffer.
    pub tcp_rx: usize,
    pub tcp_tx: usize,
    /// Bytes per UDP buffer (receive and transmit each).
    pub udp_buf: usize,
}

impl Class {
    /// 4 TCP and 2 UDP sockets: a handful of apps, 22.5 KiB of buffers.
    pub const SMALL: Class = Class { tcp: 4, udp: 2, tcp_rx: 2048, tcp_tx: 2048, udp_buf: 1536 };
    /// 8 TCP and 4 UDP sockets, 172 KiB: what net-svc and the host tests use. A connection moves at most one buffer per round
    /// trip, and the way over the C6 makes that several ms (#986). 12 KiB in and 8 KiB out is what still fits a 256 KiB heap
    /// block with the service's own state; more to receive than to send, since apps mostly fetch.
    pub const STANDARD: Class = Class { tcp: 8, udp: 4, tcp_rx: 12_288, tcp_tx: 8192, udp_buf: 1536 };
    /// 16 TCP and 8 UDP sockets with 8 KiB TCP buffers (TLS-record sized), 280 KiB.
    pub const LARGE: Class = Class { tcp: 16, udp: 8, tcp_rx: 8192, tcp_tx: 8192, udp_buf: 1536 };

    pub const fn valid(&self) -> bool {
        self.tcp >= 1
            && self.tcp <= MAX_TCP
            && self.udp <= MAX_UDP
            && self.tcp_rx >= 512
            && self.tcp_tx >= 512
            && self.udp_buf >= 256
    }

    /// Buffer bytes a stack of this class takes from the arena.
    pub const fn arena_bytes(&self) -> usize {
        self.tcp * (self.tcp_rx + self.tcp_tx) + 2 * self.udp * self.udp_buf
    }

    /// Slots smoltcp's socket set needs.
    pub const fn socket_slots(&self) -> usize {
        self.tcp + self.udp + EXTRA_SOCKETS
    }

    /// A heap grant that holds the arena plus `rest` bytes of the service's other heap use (frame rings, tables,
    /// stack of boxed state): what a manifest's `heap_max` should say.
    pub const fn heap_grant(&self, rest: usize) -> usize {
        self.arena_bytes() + rest
    }
}

/// Heap a service needs beyond the arena, measured by the host tests (`what_the_state_costs`): smoltcp's socket slots
/// (26 x 488 B = 12.7 KB), `Aux` (3.8 KB), the stack (6.3 KB), the link's frame rings (16 x 1536 B = 24 KB) and 17 KB
/// for the service's own state and stack. The manifest's `heap_max` is `class.heap_grant(SERVICE_OVERHEAD)`.
pub const SERVICE_OVERHEAD: usize = 64 << 10;

/// The typed small state; `const fn new` so a service can keep it in its data place or box it.
pub struct Aux {
    pub(crate) udp_rx_meta: [[udp::PacketMetadata; UDP_PKTS]; MAX_UDP],
    pub(crate) udp_tx_meta: [[udp::PacketMetadata; UDP_PKTS]; MAX_UDP],
    pub(crate) dns_q: [Option<dns::DnsQuery>; DNS_QUERIES],
    /// The last DHCP reply, kept so its options beyond smoltcp's own (NTP servers) can be read.
    pub(crate) dhcp_rx: [u8; DHCP_RX],
}

impl Aux {
    #[allow(clippy::declare_interior_mutable_const)]
    pub const fn new() -> Self {
        const NONE: Option<dns::DnsQuery> = None;
        Aux {
            udp_rx_meta: [[udp::PacketMetadata::EMPTY; UDP_PKTS]; MAX_UDP],
            udp_tx_meta: [[udp::PacketMetadata::EMPTY; UDP_PKTS]; MAX_UDP],
            dns_q: [NONE; DNS_QUERIES],
            dhcp_rx: [0; DHCP_RX],
        }
    }
}

impl Default for Aux {
    fn default() -> Self {
        Aux::new()
    }
}

/// The socket-set slots smoltcp keeps its sockets in (the lifetime ties them to the storage).
pub type Slots<'a> = [SocketStorage<'a>; MAX_SLOTS];

pub const fn empty_slots<'a>() -> Slots<'a> {
    [const { SocketStorage::EMPTY }; MAX_SLOTS]
}

/// The arena split into the socket buffers of a class.
pub(crate) struct Buffers<'a> {
    pub tcp_rx: [&'a mut [u8]; MAX_TCP],
    pub tcp_tx: [&'a mut [u8]; MAX_TCP],
    pub udp_rx: [&'a mut [u8]; MAX_UDP],
    pub udp_tx: [&'a mut [u8]; MAX_UDP],
}

fn carve<'a>(rest: &mut &'a mut [u8], n: usize) -> &'a mut [u8] {
    let all = core::mem::take(rest);
    let (head, tail) = all.split_at_mut(n.min(all.len()));
    *rest = tail;
    head
}

impl<'a> Buffers<'a> {
    /// Splits `arena`; `Error::NoSlot` when the class is invalid or the arena is too small.
    pub fn carve(arena: &'a mut [u8], class: Class) -> Result<Buffers<'a>, Error> {
        if !class.valid() || arena.len() < class.arena_bytes() {
            return Err(Error::NoSlot);
        }
        let mut rest = arena;
        let rest = &mut rest;
        let mut take = |n: usize, on: bool| if on { carve(rest, n) } else { Default::default() };
        let tcp_rx = core::array::from_fn(|i| take(class.tcp_rx, i < class.tcp));
        let tcp_tx = core::array::from_fn(|i| take(class.tcp_tx, i < class.tcp));
        let udp_rx = core::array::from_fn(|i| take(class.udp_buf, i < class.udp));
        let udp_tx = core::array::from_fn(|i| take(class.udp_buf, i < class.udp));
        Ok(Buffers { tcp_rx, tcp_tx, udp_rx, udp_tx })
    }
}
