//! What an owner has not heard of yet (#766): every socket and lookup keeps what its owner knows of it, and `changed`
//! compares that with how it is now. It only looks: nothing here touches a socket, so nothing it does reaches the network.
//!
//! News is a change the owner may be waiting for: a phase that moved (a connect that ended, an incoming connection, a loss),
//! something to read where there was nothing, the peer's end of stream, an error, room to send after a send that found
//! none, a finished lookup. More data behind unread data is no news: who reads, reads until EAGAIN or the end.

use smoltcp::socket::tcp;

use crate::dev::Link;
use crate::stack::{NetStack, OWNERS};
use crate::types::{OwnerId, TcpPhase};

/// The owners with news, a bit per `OwnerId`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Owners(u8);
const _: () = assert!(OWNERS <= 8);

impl Owners {
    pub const fn has(self, id: OwnerId) -> bool {
        self.0 >> id.0 & 1 != 0
    }
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    fn add(&mut self, id: OwnerId) {
        self.0 |= 1 << id.0;
    }
}

/// How a socket is, or what its owner knows of it: the facts below in the low half, a TCP socket's phase above them.
/// A free slot's is 0, an idle socket with nothing to tell.
pub(crate) type Facts = u8;
const READ: Facts = 1;
const END: Facts = 2;
const ERROR: Facts = 4;
const LOW: Facts = 0xf;

/// Free bytes in a TCP send buffer that are worth a wake: one whole message of the socket ABI.
const ROOM: usize = lichen_abi::svc::net::DATA_MAX;

/// Whether `now` is news to who knows `known`, and learns it when `tell`. Without `tell` it only forgets what is no longer
/// there (the data was read, the error taken), which makes the next one news.
fn learn(known: &mut Facts, now: Facts, tell: bool) -> bool {
    let news = tell && ((*known ^ now) & !LOW != 0 || now & !*known & LOW != 0);
    *known = if tell { now } else { *known & (now | !LOW) };
    news
}

/// What the owner knows of a socket that its own request put in `phase`.
pub(crate) const fn entered(phase: TcpPhase) -> Facts {
    (phase as Facts) << 4
}

fn tcp_facts(phase: TcpPhase, s: &tcp::Socket<'_>) -> Facts {
    use tcp::State::{Established, FinWait1, FinWait2};
    let mut f = entered(phase);
    if matches!(phase, TcpPhase::Established | TcpPhase::Closed) {
        if s.can_recv() {
            f |= READ;
        }
        if !matches!(s.state(), Established | FinWait1 | FinWait2) {
            f |= END;
        }
    }
    f
}

impl<L: Link> NetStack<'_, L> {
    /// The owners with news since the last call.
    pub fn changed(&mut self) -> Owners {
        self.look(true)
    }

    /// A request was answered. All that settles is what its answer took away: that makes the next one news, and cannot hide
    /// any. What is new, on its own socket or another, stays news for `changed`, or an owner would wait for what is there
    /// already; the phase a request puts its socket in it notes itself (`entered`).
    pub(crate) fn settle(&mut self) {
        self.look(false);
    }

    fn look(&mut self, tell: bool) -> Owners {
        let mut out = Owners::default();
        for i in 0..self.class.tcp {
            let slot = self.tcp[i];
            let Some(owner) = slot.owner else { continue };
            let s = self.tcp_sock_ref(i);
            let now = tcp_facts(slot.phase, s);
            let room = tell && slot.full && s.may_send() && s.send_capacity() - s.send_queue() >= ROOM;
            let slot = &mut self.tcp[i];
            slot.full &= !room;
            if learn(&mut slot.known, now, tell) || room {
                out.add(owner);
            }
        }
        for i in 0..self.class.udp {
            let slot = self.udp[i];
            let Some(owner) = slot.owner else { continue };
            let s = self.udp_sock_ref(i);
            let read = if s.can_recv() { READ } else { 0 };
            let error = if slot.lost || slot.err.is_some() { ERROR } else { 0 };
            // a datagram is taken whole or not at all, so room is a queue that went out
            let room = tell && slot.full && s.send_queue() == 0;
            let slot = &mut self.udp[i];
            slot.full &= !room;
            if learn(&mut slot.known, read | error, tell) || room {
                out.add(owner);
            }
        }
        for j in &mut self.dnsq {
            if let (Some(owner), true, false) = (j.owner, tell && j.fin.is_some(), j.known) {
                j.known = true;
                out.add(owner);
            }
        }
        out
    }
}
