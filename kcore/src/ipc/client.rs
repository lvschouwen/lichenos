//! The client side of IPC (#625 group b): what the hart that runs the processes does around a router call. Pure logic
//! over that hart's handle table and objects; the kernel (`kernel/src/ipc.rs`) checks the ranges, stages the bytes
//! in the place's bounce buffer, sends the request and later applies the answer.
//!
//! Ownership of a moved handle, the one-owner rule (abi.md "A handle move is atomic"):
//! - At the call the sender's handle leaves its table into the message (`Handles::lend`): its slot stays held, its
//!   reference travels with the message.
//! - The router either delivers the message (the receiver's answer gives the handle: it is committed into the slot
//!   the receiver reserved when it called, so the commit cannot fail; the sender's answer then drops the original
//!   reference) or answers the sender with it `returned` (refused, timed out, EPIPE): the original goes back into
//!   its held slot.
//! - An answer for a place whose process ended meanwhile (`orphan`): nothing is committed; a received handle was never
//!   referenced here, the lent original is dropped. The place is not reused before that answer (`busy`), so a late
//!   handle never reaches another process.
use super::{Answer, Caller, Moved, Req, Rx, Take};
use crate::grant::Grant;
use crate::handles::{Handles, Obj};
use crate::objects::Objects;
use lichen_abi::err;
use lichen_abi::manifest::Origin;
use lichen_abi::rights::{self, Kind};
use lichen_abi::wire::WireEnum;

/// What a place has in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallKind {
    Send,
    Call,
    Recv,
    Reply,
    Connect,
    Signal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pending {
    kind: Option<CallKind>,
    /// The sender's own handle, out of its table, and the slot it left (held).
    lent: Option<(Obj, u8)>,
    /// A slot reserved for a handle that may arrive.
    take: Option<u8>,
    /// SVC_CONNECT: the endpoint entry held for the connection, and the notification bit to bind.
    held: Option<u16>,
    notify: Option<(u16, u8)>,
    badge: u32,
    recv_ptr: u32,
    desc: u32,
    /// The process ended with this call in flight.
    orphan: bool,
}
const IDLE: Pending = Pending {
    kind: None,
    lent: None,
    take: None,
    held: None,
    notify: None,
    badge: 0,
    recv_ptr: 0,
    desc: 0,
    orphan: false,
};

/// One IPC syscall, as the kernel decoded and checked it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Call {
    /// The checked endpoint or connection handle (SEND, CALL, RECV, EP_SIGNAL).
    pub ep: Option<Obj>,
    pub send_len: u32,
    /// Where the kernel copies the message from (checked at the call; the router never sees it).
    pub send_ptr: u32,
    /// The handle to move (0: none) and the rights the receiver gets.
    pub handle: u32,
    pub rights: u32,
    pub recv_ptr: u32,
    pub recv_cap: u32,
    pub desc: u32,
    /// IPC_REPLY's token.
    pub token: u32,
    /// SVC_CONNECT: the service, and the checked notification with its bit.
    pub service: u16,
    pub notify: Option<(Obj, u8)>,
    /// EP_SIGNAL: the badge the caller names, as it gave it (the router checks it).
    pub badge: u32,
    /// A timeout of 0 (RECV, CALL): no waiting for a peer.
    pub poll: bool,
}

/// What the kernel does with an answer for a live process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub a0: isize,
    /// Out-words for the descriptor at `desc`.
    pub out: Option<[u8; lichen_abi::kobj::IpcDesc::OUT_SIZE]>,
    pub desc: u32,
    /// Copy this many bytes of the bounce buffer to this address (the receive buffer, checked at the call).
    pub copy: Option<(u32, u32)>,
}

/// The client state of `P` places.
pub struct Client<const P: usize> {
    pend: [Pending; P],
    /// Each place's call number (`Caller::tag`), and a cancel it asked for and has not sent yet.
    tag: [u32; P],
    want: [Option<isize>; P],
    /// The place's process ended and the router has not heard yet (`Router::ended`): it is busy until it has.
    gone: [bool; P],
}

impl<const P: usize> Default for Client<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const P: usize> Client<P> {
    pub const fn new() -> Self {
        Self { pend: [IDLE; P], tag: [0; P], want: [None; P], gone: [false; P] }
    }

    /// Place `p` has a call in flight (also an orphan's): nothing may be loaded there.
    /// Place `p` has a call in flight (an ended process's too): the answer that comes for the place is this call's.
    /// Routes answers; never true for a place that only owes its Ended notice.
    pub fn in_flight(&self, p: usize) -> bool {
        self.pend.get(p).is_some_and(|x| x.kind.is_some())
    }

    /// Place `p` may not take a new process or a new call: a call in flight, or its Ended notice not delivered yet.
    pub fn busy(&self, p: usize) -> bool {
        self.in_flight(p) || self.gone.get(p).is_some_and(|&g| g)
    }

    /// The handle place `p` has lent to its call in flight (leak checks: one reference until the answer).
    pub fn lent(&self, p: usize) -> Option<Obj> {
        self.pend.get(p).and_then(|x| x.lent).map(|l| l.0)
    }

    /// Place `p`'s process ended. The router must hear it (`next_gone`), whether or not a call is in flight: it
    /// withdraws that call (EPIPE) and answers EPIPE to every caller whose call this process had received. The answer of
    /// a call in flight, when it comes, is let go. The place is busy until both happened.
    pub fn orphan(&mut self, p: usize) {
        if p >= P {
            return;
        }
        self.gone[p] = true;
        self.want[p] = None;
        if let Some(x) = self.pend.get_mut(p).filter(|x| x.kind.is_some()) {
            x.orphan = true;
        }
    }

    /// The next ended place the router has not heard of; `gone_sent` once it left.
    pub fn next_gone(&self) -> Option<usize> {
        (0..P).find(|&p| self.gone[p])
    }
    pub fn gone_sent(&mut self, p: usize) {
        if let Some(g) = self.gone.get_mut(p) {
            *g = false;
        }
    }

    /// Place `p`'s call is past its deadline: ask the router to withdraw it (ETIMEDOUT). A process end's EPIPE wins.
    pub fn want_cancel(&mut self, p: usize) {
        if self.busy(p) && self.want[p].is_none() {
            self.want[p] = Some(err::ETIMEDOUT);
        }
    }

    /// The next cancel to send: (place, the call's tag, why). `sent` takes it off once it left.
    pub fn next_cancel(&self) -> Option<(usize, u32, isize)> {
        (0..P).find_map(|p| self.want[p].map(|why| (p, self.tag[p], why)))
    }
    pub fn sent(&mut self, p: usize) {
        if let Some(w) = self.want.get_mut(p) {
            *w = None;
        }
    }

    /// The tag of place `p`'s current call.
    pub fn tag(&self, p: usize) -> u32 {
        self.tag.get(p).copied().unwrap_or(0)
    }

    /// The tag the router knows place `p`'s call by.
    pub fn current_tag(&self, p: usize) -> u32 {
        self.tag(p)
    }

    /// Start `kind` for place `p`: every check first, then the move and the reservations. The request for the router,
    /// or the error for the caller with nothing changed.
    pub fn begin(
        &mut self,
        p: usize,
        kind: CallKind,
        c: &Call,
        h: &mut Handles<P>,
        o: &mut Objects<P>,
    ) -> Result<Req, isize> {
        if p >= P || self.busy(p) {
            return Err(err::EBUSY);
        }
        self.want[p] = None;
        // the route
        let id = match (kind, c.ep) {
            (CallKind::Send | CallKind::Call | CallKind::Recv | CallKind::Signal, Some(ep)) => {
                let (conn, receivers) = o.ep_route(ep.object);
                if conn != 0 {
                    conn
                } else if matches!(kind, CallKind::Send | CallKind::Call) && !receivers {
                    return Err(err::EPIPE);
                } else {
                    o.ep_id(ep.object)
                }
            }
            (CallKind::Reply | CallKind::Connect, _) => 0,
            _ => return Err(err::EBADF),
        };
        if matches!(kind, CallKind::Recv | CallKind::Signal) && id & super::CONN_BIT != 0 {
            return Err(err::EPERM); // a connection is the client's end: never received on (it holds no RECV either)
        }
        let rights = Self::check_move(p, c, h)?;
        if kind == CallKind::Connect {
            return self.begin_connect(p, c, h, o);
        }
        let mut x = IDLE;
        let moved = match rights {
            Some(r) => {
                let (orig, slot) = h.lend(p, c.handle as usize).ok_or(err::EBADF)?;
                // a window mapped through the handle goes now: while lent the value is no handle (#626)
                o.shm.handle_gone(p, c.handle);
                x.lent = Some((orig, slot));
                Moved { kind: orig.kind as u8, object: orig.object, rights: r }
            }
            None => Moved::NONE,
        };
        if matches!(kind, CallKind::Call | CallKind::Recv) {
            x.take = h.reserve(p);
        }
        let take = match x.take {
            Some(_) if o.badges_left(p) => Take::Any,
            Some(_) => Take::NoEndpoint,
            None => Take::Nothing,
        };
        let rx = Rx { cap: c.recv_cap, take, poll: c.poll };
        (x.kind, x.recv_ptr, x.desc) = (Some(kind), c.recv_ptr, c.desc);
        self.pend[p] = x;
        self.tag[p] = self.tag[p].wrapping_add(1);
        Ok(match kind {
            CallKind::Send => Req::Send { id, len: c.send_len, moved, call: None },
            CallKind::Call => Req::Send { id, len: c.send_len, moved, call: Some(rx) },
            CallKind::Recv => Req::Recv { id, rx },
            CallKind::Signal => Req::Signal { id, badge: c.badge },
            _ => Req::Reply { token: c.token, len: c.send_len, moved },
        })
    }

    /// The rights the moved handle arrives with (TRANSFER on it, a subset of its rights), or None for no move.
    fn check_move(p: usize, c: &Call, h: &Handles<P>) -> Result<Option<u32>, isize> {
        if c.handle == 0 {
            return Ok(None);
        }
        let o = h.check(p, c.handle as usize, None, rights::TRANSFER)?;
        Ok(Some(rights::derive(o.rights, c.rights, rights::TRANSFER)?))
    }

    fn begin_connect(&mut self, p: usize, c: &Call, h: &mut Handles<P>, o: &mut Objects<P>) -> Result<Req, isize> {
        let notify = c.notify.map(|(n, bit)| (n.object, bit));
        if let Some((n, bit)) = notify
            && !o.bit_free(n, bit)
        {
            return Err(err::EBUSY);
        }
        let take = h.reserve(p).ok_or(err::EMFILE)?;
        let held = match o.conn_hold(p, notify) {
            Ok(i) => i,
            Err(e) => {
                h.unreserve(p, take);
                return Err(e);
            }
        };
        // the last check: a connect refused before it takes no badge
        let badge = match o.connect_badge(p) {
            Ok(b) => b,
            Err(e) => {
                h.unreserve(p, take);
                o.conn_unhold(held);
                return Err(e);
            }
        };
        self.pend[p] =
            Pending { kind: Some(CallKind::Connect), take: Some(take), held: Some(held), notify, badge, ..IDLE };
        self.tag[p] = self.tag[p].wrapping_add(1);
        Ok(Req::Connect { service: c.service, badge })
    }

    /// The router's answer to place `p`'s call. For a live process: what to do (`Applied`). For an orphan: everything
    /// it carried is let go, and None.
    pub fn apply(&mut self, p: usize, a: Answer, h: &mut Handles<P>, o: &mut Objects<P>) -> Option<Applied> {
        let x = core::mem::replace(self.pend.get_mut(p)?, IDLE);
        self.want[p] = None;
        let kind = x.kind?;
        if x.orphan {
            self.let_go(p, kind, &x, &a, h, o);
            return None;
        }
        if kind == CallKind::Connect {
            return Some(self.connected(p, &x, &a, h, o));
        }
        let mut handle = 0;
        // the received handle first: its reference is taken before the sender's original goes (one owner, never 0)
        if a.give.is_some() && !a.returned {
            if let (Some(slot), Some(kind)) = (x.take, Kind::from_u8(a.give.kind)) {
                let badge = if kind == Kind::Endpoint { o.arrival_badge(p) } else { 0 };
                let v = h.fill(p, slot, kind, a.give.rights, a.give.object, badge);
                o.take_ref(Obj { kind, rights: a.give.rights & kind.valid(), object: a.give.object, badge });
                handle = v.max(0) as u32;
            }
        } else if let Some(slot) = x.take {
            h.unreserve(p, slot);
        }
        if let Some((orig, slot)) = x.lent {
            if a.returned {
                h.fill(p, slot, orig.kind, orig.rights, orig.object, orig.badge);
            } else {
                h.unreserve(p, slot);
                o.drop_ref(orig);
            }
        }
        let out = a.out.map(|w| w.words(handle));
        let copy = (a.copy && a.a0 == 0).then(|| (x.recv_ptr, a.out.map_or(0, |w| w.len)));
        Some(Applied { a0: a.a0, out, desc: x.desc, copy })
    }

    fn connected(&mut self, p: usize, x: &Pending, a: &Answer, h: &mut Handles<P>, o: &mut Objects<P>) -> Applied {
        let (Some(take), Some(held)) = (x.take, x.held) else {
            return Applied { a0: err::EINVAL, ..Applied::default() };
        };
        if a.a0 < 0 {
            h.unreserve(p, take);
            o.conn_unhold(held);
            o.return_badge(p, x.badge);
            return Applied { a0: a.a0, ..Applied::default() };
        }
        o.conn_bind(held, p, a.a0 as u32, x.notify);
        let v = h.fill(p, take, Kind::Endpoint, rights::CONNECT, held, x.badge);
        Applied { a0: v, ..Applied::default() }
    }

    /// An orphan's answer: nothing is committed. A lent original is dropped (its process and table are gone); a
    /// handle given to it was never referenced here; a connection the router made is closed again at once.
    fn let_go(&mut self, p: usize, kind: CallKind, x: &Pending, a: &Answer, h: &mut Handles<P>, o: &mut Objects<P>) {
        if let Some((orig, _)) = x.lent {
            o.drop_ref(orig);
        }
        for slot in [x.take, x.lent.map(|l| l.1)].into_iter().flatten() {
            h.unreserve(p, slot);
        }
        if let (CallKind::Connect, Some(held)) = (kind, x.held) {
            if a.a0 >= 0 {
                // bound and dropped: its Disconnect notice tells the router (and the service) at once
                o.conn_bind(held, p, a.a0 as u32, None);
                o.drop_ref(Obj { kind: Kind::Endpoint, rights: rights::CONNECT, object: held, badge: 0 });
            } else {
                o.conn_unhold(held);
                o.return_badge(p, x.badge);
            }
        }
    }

    /// The identity the router attests for place `p`'s current call through handle `ep` (its badge).
    pub fn caller(&self, p: usize, pid: u32, grant: &Grant, ep: Option<Obj>) -> Caller {
        Caller {
            pid,
            caps: grant.caps,
            badge: ep.map_or(0, |e| e.badge),
            tag: self.tag(p),
            services: grant.services,
            system: grant.origin == Origin::System,
        }
    }
}
