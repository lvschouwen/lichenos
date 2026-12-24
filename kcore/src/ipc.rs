//! The IPC router (#625 group b, #624 decision 7): app endpoints and service connections, hosted by core 0's kernel
//! for the processes of the client hart (core 1 in prod; the router's own hart for qemu-virt and the P4 isolation
//! harness, through a direct port). Pure logic: requests come in with the caller's place and its kernel-attested
//! identity, the message bytes already in that place's bounce buffer; every request gets exactly one answer through
//! `Port::answer`, sooner (now) or later (when a peer arrives, a service replies, or the client cancels). The client
//! side (`objects`, `kernel/src/ipc.rs`) commits what an answer carries.
//!
//! The rules (v3/docs/abi.md "Kernel objects"):
//! - Rendezvous, FIFO per endpoint: a RECV takes the oldest queued sender; a SEND or CALL wakes the oldest receiver.
//! - #752 option A: a message longer than the receiver's buffer, or carrying a handle the receiver has no slot for,
//!   is not taken: the receiver gets E2BIG (out_len = the length needed) or EMFILE, the message stays at the head with
//!   its handle, and nothing behind it overtakes it.
//! - A handle rides in exactly one place at a time: the sender's request, then either the receiver's answer
//!   (delivered) or the sender's answer (`returned`). Never both, never neither.
//! - A delivery answers the receiver before the sender, so the client hart takes the receiver's reference before it
//!   drops the sender's.
//! - Reply tokens are generation << 8 | caller place, bound to the receiving place, single use.
use crate::grant::Received;
use lichen_abi::err;
use lichen_abi::kobj::recv;
use lichen_abi::rights::Kind;

pub mod client;
pub mod echo;
pub mod outbox;
pub mod peers;

/// The largest message: the bounce buffer of a place (`msg::MSG_MAX`).
pub const MSG_MAX: usize = lichen_abi::msg::MSG_MAX;
/// Connections the router holds at once, for every process together (`objects::CONN_MAX`, with the count behind it), those
/// included whose end their service has not read yet. Bitmasks over the slots hold one `u64` bit per slot (`ended` here,
/// `lorasvc` holders, the echo service's signals), and the id carries the slot in one byte. The asserts tie them.
pub const CONN_MAX: usize = crate::objects::CONN_MAX;
const _: () = assert!(CONN_MAX <= u64::BITS as usize, "a u64 mask per connection slot (ended, lorasvc, echo)");
const _: () = assert!(CONN_MAX <= 256, "the connection id and `ConnInfo::conn` carry the slot in one byte");
/// App endpoints the router tracks (core 1's endpoints, `objects::ENDPOINT_MAX`).
pub const EP_MAX: usize = crate::objects::ENDPOINT_MAX;
/// Connection ids have this bit set, endpoint ids never: one id space, never confused.
pub const CONN_BIT: u32 = 1 << 30;

/// A handle riding in a message: taken out of its owner's table, its reference with it. `kind` 0 = none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moved {
    pub kind: u8,
    pub object: u16,
    pub rights: u32,
}
impl Moved {
    pub const NONE: Moved = Moved { kind: 0, object: 0, rights: 0 };
    pub fn is_some(&self) -> bool {
        self.kind != 0
    }
}

/// Who calls, attested by the client hart's kernel, never taken from the app.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caller {
    pub pid: u32,
    pub caps: u32,
    /// The badge of the endpoint or connection handle the call came through.
    pub badge: u32,
    /// The client's number for this call of its place: a cancel names it, so it never hits a later call.
    pub tag: u32,
    /// The services the caller's grant may connect to (bit n = `svc::id` n). The router checks it, authoritative.
    pub services: u32,
    /// The caller's grant has `Origin::System` (`recv::SYSTEM`): from the grant the kernel keeps for its process, never
    /// from where it runs or what it calls itself (#634, ADR-001 5.1).
    pub system: bool,
}

/// Which handle a receive can take with its message; any other gets the receiver EMFILE.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Take {
    /// No free slot in its handle table.
    #[default]
    Nothing,
    /// A slot, and no badge left (`Objects::badges_left`): all but an endpoint handle, the one kind that needs one.
    NoEndpoint,
    Any,
}

/// A receive's room: its buffer's capacity and the handle it can take; `poll`: a timeout of 0, so a call
/// that finds no peer at once is answered ETIMEDOUT instead of waiting (a CALL that was taken then waits for its
/// reply without a deadline).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rx {
    pub cap: u32,
    pub take: Take,
    pub poll: bool,
}
impl Rx {
    /// Whether the receiver has room for the handle `m` (always when there is none).
    fn takes(&self, m: &Moved) -> bool {
        match self.take {
            Take::Any => true,
            Take::NoEndpoint => m.kind != Kind::Endpoint as u8,
            Take::Nothing => !m.is_some(),
        }
    }
}

/// One request. `len` bytes of message are in the caller's bounce buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Req {
    /// IPC_SEND (`call` None) or IPC_CALL on endpoint or connection `id`.
    Send {
        id: u32,
        len: u32,
        moved: Moved,
        call: Option<Rx>,
    },
    Recv {
        id: u32,
        rx: Rx,
    },
    Reply {
        token: u32,
        len: u32,
        moved: Moved,
    },
    /// SVC_CONNECT; `badge` is the connection handle's, given by the client hart.
    Connect {
        service: u16,
        badge: u32,
    },
    /// EP_SIGNAL (#876): the process behind endpoint `id` signals the client whose messages carry `badge`.
    Signal {
        id: u32,
        badge: u32,
    },
}

impl Moved {
    fn pack(&self) -> [u32; 2] {
        [self.kind as u32 | (self.object as u32) << 8, self.rights]
    }
    fn unpack(w: [u32; 2]) -> Moved {
        Moved { kind: w[0] as u8, object: (w[0] >> 8) as u16, rights: w[1] }
    }
}

pub const CALLER_WORDS: usize = 6;

/// A request as plain words, for the bounce buffer that carries it to core 0 (so the static stays zero bytes).
pub const REQ_WORDS: usize = 7;
impl Req {
    pub fn to_words(&self) -> [u32; REQ_WORDS] {
        let rx = |r: &Rx| r.cap;
        let fl = |r: &Rx| r.take as u32 | (r.poll as u32) << 2;
        match *self {
            Req::Send { id, len, moved, call } => {
                let [m0, m1] = moved.pack();
                let (tag, cap, f) = call.map_or((1, 0, 0), |r| (2, rx(&r), fl(&r)));
                [tag, id, len, m0, m1, cap, f]
            }
            Req::Recv { id, rx: r } => [3, id, 0, 0, 0, rx(&r), fl(&r)],
            Req::Reply { token, len, moved } => {
                let [m0, m1] = moved.pack();
                [4, token, len, m0, m1, 0, 0]
            }
            Req::Connect { service, badge } => [5, service as u32, badge, 0, 0, 0, 0],
            Req::Signal { id, badge } => [6, id, badge, 0, 0, 0, 0],
        }
    }
    /// None for words no client wrote (tag 0, a stale or garbled slot).
    pub fn from_words(w: [u32; REQ_WORDS]) -> Option<Req> {
        let moved = Moved::unpack([w[3], w[4]]);
        let take = match w[6] & 3 {
            1 => Take::NoEndpoint,
            2 => Take::Any,
            _ => Take::Nothing,
        };
        let rx = Rx { cap: w[5], take, poll: w[6] & 4 != 0 };
        Some(match w[0] {
            1 => Req::Send { id: w[1], len: w[2], moved, call: None },
            2 => Req::Send { id: w[1], len: w[2], moved, call: Some(rx) },
            3 => Req::Recv { id: w[1], rx },
            4 => Req::Reply { token: w[1], len: w[2], moved },
            5 => Req::Connect { service: u16::try_from(w[1]).ok()?, badge: w[2] },
            6 => Req::Signal { id: w[1], badge: w[2] },
            _ => return None,
        })
    }
}
impl Caller {
    pub fn to_words(&self) -> [u32; CALLER_WORDS] {
        [self.pid, self.caps, self.badge, self.tag, self.services, self.system as u32]
    }
    pub fn from_words(w: [u32; CALLER_WORDS]) -> Caller {
        Caller { pid: w[0], caps: w[1], badge: w[2], tag: w[3], services: w[4], system: w[5] != 0 }
    }
}

/// The out-words of an answer, except out_handle, which the client fills when it commits the handle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Out {
    pub len: u32,
    pub badge: u32,
    pub pid: u32,
    pub reply: u32,
    pub flags: u32,
    pub caps: u32,
}
impl Out {
    /// The seven out-words with `handle` in place, as they are copied out at `IpcDesc::IN_SIZE`.
    pub fn words(&self, handle: u32) -> [u8; lichen_abi::kobj::IpcDesc::OUT_SIZE] {
        let m = |o: &Out| Received::Message {
            len: o.len,
            handle,
            badge: o.badge,
            pid: o.pid,
            reply: o.reply,
            caps: o.caps,
        };
        let mut b = m(self).out();
        b[20..24].copy_from_slice(&self.flags.to_le_bytes());
        b
    }
}

/// The one answer of a request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Answer {
    pub a0: isize,
    /// The out-words to write (a receive, a CALL's reply, an E2BIG's needed length); None writes none.
    pub out: Option<Out>,
    /// A handle for the caller: received (commit into its reserved slot) or, with `returned`, its own lent handle.
    pub give: Moved,
    pub returned: bool,
    /// `out.len` bytes of the caller's bounce buffer go to its receive buffer.
    pub copy: bool,
}
/// An answer as plain words, written by core 0 into the caller's bounce buffer before the reply message.
pub const ANS_WORDS: usize = 11;
impl Answer {
    pub fn to_words(&self) -> [u32; ANS_WORDS] {
        let o = self.out.unwrap_or_default();
        let [g0, g1] = self.give.pack();
        let flags = self.out.is_some() as u32 | (self.returned as u32) << 1 | (self.copy as u32) << 2;
        [self.a0 as i32 as u32, flags, o.len, o.badge, o.pid, o.reply, o.flags, o.caps, g0, g1, 0]
    }
    pub fn from_words(w: [u32; ANS_WORDS]) -> Answer {
        let out = Out { len: w[2], badge: w[3], pid: w[4], reply: w[5], flags: w[6], caps: w[7] };
        Answer {
            a0: w[0] as i32 as isize,
            out: (w[1] & 1 != 0).then_some(out),
            give: Moved::unpack([w[8], w[9]]),
            returned: w[1] & 2 != 0,
            copy: w[1] & 4 != 0,
        }
    }
    pub fn err(a0: isize) -> Self {
        Answer { a0, ..Default::default() }
    }
    fn back(a0: isize, moved: Moved) -> Self {
        Answer { a0, give: moved, returned: moved.is_some(), ..Default::default() }
    }
}

/// The router's side effects.
pub trait Port {
    /// `len` bytes from place `from`'s bounce buffer to place `to`'s.
    fn copy(&mut self, from: usize, to: usize, len: usize);
    /// Place `p`'s bounce buffer (a service reads the request and writes its reply there).
    fn buf(&mut self, p: usize) -> &mut [u8; MSG_MAX];
    /// The one answer to place `p`'s request.
    fn answer(&mut self, p: usize, a: Answer);
    /// Signal connection `conn` of client place `p` (its bound notification bit, decision 9); false: no room now.
    fn signal(&mut self, p: usize, conn: u32) -> bool;
}

/// A connection as a service sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnInfo {
    pub conn: u8,
    pub client: u8,
    pub pid: u32,
    pub badge: u32,
    pub caps: u32,
}

/// What a service does with a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvcOut {
    /// `len` reply bytes are in the caller's bounce buffer; `give` a handle for the caller (its own moved one, or a
    /// service object).
    Reply { len: u32, give: Moved },
    /// The service holds the call and answers it later (`Services::poll`); it keeps any moved handle meanwhile.
    Hold,
    /// An error; a moved handle goes back to the caller.
    Fail(isize),
}

/// What a service reports from `poll`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvcEvent {
    /// A held call of place `p` is answered, as `SvcOut::Reply`.
    Reply { p: usize, len: u32, give: Moved },
    /// Something waits for connection `conn`'s client: signal it.
    Signal { conn: u8 },
}

/// The in-kernel services on core 0.
pub trait Services {
    fn exists(&self, service: u16) -> bool;
    /// A call on a connection (`oneway`: IPC_SEND, no reply expected beyond 0). The request is `buf[..len]`.
    fn call(
        &mut self,
        svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut;
    /// Place `p`'s held call is withdrawn (timeout, process end): the handle it carried, if any.
    fn cancel(&mut self, svc: u16, p: usize) -> Moved;
    /// The connection's last handle is gone (PEER_CLOSED for an in-kernel service).
    fn closed(&mut self, svc: u16, c: &ConnInfo);
    /// A handle of the service's own that a reply gave could not reach the caller (its buffer was too small, it had
    /// no free slot, or the call was a SEND): it is the service's again (#632, #626). The caller's own moved handle
    /// never comes here: it goes back to the caller.
    fn rejected(&mut self, svc: u16, give: Moved);
    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent));
}

/// No in-kernel service (prod until #630's first one): every service id is absent (ENOENT after the mask check).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoServices;
impl Services for NoServices {
    fn exists(&self, _: u16) -> bool {
        false
    }
    fn call(&mut self, _: u16, _: &ConnInfo, _: &mut [u8; MSG_MAX], _: usize, _: Moved, _: bool) -> SvcOut {
        SvcOut::Fail(err::ENOENT)
    }
    fn cancel(&mut self, _: u16, _: usize) -> Moved {
        Moved::NONE
    }
    fn closed(&mut self, _: u16, _: &ConnInfo) {}
    fn rejected(&mut self, _: u16, _: Moved) {}
    fn poll(&mut self, _: &mut dyn FnMut(u16, SvcEvent)) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum W {
    Idle,
    /// Queued on endpoint `id` (no receiver yet).
    Send {
        id: u32,
        len: u32,
        moved: Moved,
        call: Option<Rx>,
        who: Caller,
        /// The connection it came over, for an endpoint a service is bound to.
        via: Option<u8>,
    },
    Recv {
        id: u32,
        rx: Rx,
    },
    /// Its CALL was received by `server`; only `token` answers it.
    Reply {
        server: u8,
        token: u32,
        rx: Rx,
    },
    /// Held by the service of connection `conn`; `own` is the handle the caller moved with the call.
    Held {
        conn: u8,
        rx: Option<Rx>,
        own: Moved,
    },
}

#[derive(Clone, Copy, Debug)]
struct Waiter {
    w: W,
    seq: u32,
    token_gen: u32,
    /// The parked call's tag (`Caller::tag`).
    tag: u32,
    /// The caller's own handle that `cancel` gave back with a held call's answer: a late service reply naming it is
    /// not the service's to take back (#753 L1).
    gone: Moved,
}

#[derive(Clone, Copy, Debug)]
struct Conn {
    used: bool,
    gen_no: u16,
    service: u16,
    client: u8,
    pid: u32,
    badge: u32,
    caps: u32,
    /// The client is the system's own process (`Caller::system`).
    system: bool,
    /// The bound endpoint's process got a message over it: it hears of its end (`Router::ended`).
    heard: bool,
    /// A signal is wanted (`want`) or was sent and not yet pulled (`sent`): one OP_SIGNAL per pull at most.
    want: bool,
    sent: bool,
    /// The service ended (`service_ended`): every call answers EPIPE until the client closes the connection.
    dead: bool,
    /// The kernel-bound endpoint this connection reaches (`bind_service`), 0 for an in-kernel service.
    ep: u32,
}
const CONN0: Conn = Conn {
    used: false,
    gen_no: 0,
    service: 0,
    client: 0,
    pid: 0,
    badge: 0,
    caps: 0,
    system: false,
    heard: false,
    want: false,
    sent: false,
    dead: false,
    ep: 0,
};

/// A service id bound to the endpoint the kernel made for the role's process (ADR-001 5.1). `ep` 0: not bound.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Bind {
    ep: u32,
    /// The place and generation-qualified pid of the process behind it: when it ends the service ends with it.
    place: u8,
    pid: u32,
}

/// Service ids a grant's mask can name (`Caller::services` is a u32).
const SERVICES: usize = 32;

/// An app endpoint's readiness signal (EP_BIND): `want` a message or notice waits with no receiver, `sent` it was
/// signalled and no IPC_RECV has come since (one signal per receive, like a connection's per pull).
#[derive(Clone, Copy, Debug, Default)]
struct EpSig {
    id: u32,
    /// The client hart's EP_BIND state (`ep_bound`): an unbound endpoint never signals (rev-766 L2).
    bound: bool,
    want: bool,
    sent: bool,
}

/// The router for `P` client places.
pub struct Router<const P: usize> {
    waits: [Waiter; P],
    conns: [Conn; CONN_MAX],
    /// Bit i: connection i's client closed it or ended, and the process behind its endpoint has not read that yet. The
    /// slot (its badge and pid) stays taken until it has, so no number of connections can lose a service a notice
    /// (#967); each client pays for the ones it left behind (`room`).
    ended: u64,
    /// Endpoint ids whose last receiver is gone: SEND and CALL answer EPIPE.
    closed: [u32; EP_MAX],
    /// Each endpoint's peers that came without a connection, for PEER_CLOSED (`peers`): an app's endpoint.
    peers: [peers::Peers; EP_MAX],
    seq: u32,
    sig: [EpSig; EP_MAX],
    /// Service handles `poll` had no slot to hand back to `Services::rejected` (never expected: one slot per place).
    lost: u32,
    /// Service id -> the process the kernel started for it (`bind_service`). Only the kernel's own calls write it:
    /// there is no request, notice or syscall that does (#634, ADR-001 invariant 6).
    bound: [Bind; SERVICES],
}

impl<const P: usize> Default for Router<P> {
    fn default() -> Self {
        Self::new()
    }
}

/// An endpoint id: core 1's pool index in the low 8 bits, its generation above (never 0 for a live endpoint).
pub const fn ep_index(id: u32) -> usize {
    (id & 0xFF) as usize
}

// The router is generic, so it is compiled with the kernel crate, which is built for size: the functions every service call
// goes through ask for speed themselves (`#[optimize(speed)]`, #976).
impl<const P: usize> Router<P> {
    /// Evaluated in `new` and `init_at` (an associated const is checked only where it is used, rev-625b L2): a token's
    /// and a connection's client place is 8 bits, and `peers` keeps a place bitmask in a u32.
    const PLACES_FIT: () = assert!(P <= 32, "places fit a token's 8 bits and the peers' u32 bitmask");

    pub const fn new() -> Self {
        let () = Self::PLACES_FIT;
        Self {
            // token_gen 0 reads as 1 (`token`): an all-zero router sits in .bss, not in the loaded image
            waits: [Waiter { w: W::Idle, seq: 0, token_gen: 0, tag: 0, gone: Moved::NONE }; P],
            conns: [CONN0; CONN_MAX],
            ended: 0,
            closed: [0; EP_MAX],
            peers: [peers::Peers::EMPTY; EP_MAX],
            seq: 0,
            sig: [EpSig { id: 0, bound: false, want: false, sent: false }; EP_MAX],
            lost: 0,
            bound: [Bind { ep: 0, place: 0, pid: 0 }; SERVICES],
        }
    }

    /// `new()` written straight into `p`, field by field: the kernel's router is never built on a stack (its trap
    /// path reaches it; rev-624d H1).
    ///
    /// # Safety
    /// `p` is valid for writes and aligned, and nothing holds a reference into it.
    pub unsafe fn init_at(p: *mut Self) {
        use core::ptr::addr_of_mut as at;
        let () = Self::PLACES_FIT;
        // SAFETY: every write goes to one field or one array element of `*p`, in bounds (caller's contract).
        unsafe {
            let w = at!((*p).waits).cast::<Waiter>();
            (0..P).for_each(|i| w.add(i).write(Waiter { w: W::Idle, seq: 0, token_gen: 0, tag: 0, gone: Moved::NONE }));
            let c = at!((*p).conns).cast::<Conn>();
            (0..CONN_MAX).for_each(|i| c.add(i).write(CONN0));
            at!((*p).ended).write(0);
            at!((*p).closed).write([0; EP_MAX]);
            let pe = at!((*p).peers).cast::<peers::Peers>();
            (0..EP_MAX).for_each(|i| pe.add(i).write(peers::Peers::EMPTY));
            at!((*p).seq).write(0);
            let sg = at!((*p).sig).cast::<EpSig>();
            (0..EP_MAX).for_each(|i| sg.add(i).write(EpSig { id: 0, bound: false, want: false, sent: false }));
            at!((*p).lost).write(0);
            at!((*p).bound).write([Bind::default(); SERVICES]);
        }
    }

    /// Whether place `p` has a request the router has not answered yet.
    pub fn parked(&self, p: usize) -> bool {
        self.waits.get(p).is_some_and(|w| w.w != W::Idle)
    }
    /// Service handles that could not be returned (#753 L3); 0 unless the router is broken.
    pub const fn lost_rejects(&self) -> u32 {
        self.lost
    }
    pub fn connections(&self) -> usize {
        self.conns.iter().filter(|c| c.used).count()
    }

    fn park(&mut self, p: usize, w: W) {
        self.seq = self.seq.wrapping_add(1);
        self.waits[p].w = w;
        self.waits[p].seq = self.seq;
        self.waits[p].gone = Moved::NONE;
    }
    #[optimize(speed)]
    fn done(&mut self, p: usize, a: Answer, port: &mut impl Port) {
        self.waits[p].w = W::Idle;
        port.answer(p, a);
    }

    /// Place `p`'s request. Exactly one `Port::answer` for it follows, now or later.
    pub fn request(&mut self, p: usize, who: Caller, req: Req, svc: &mut impl Services, port: &mut impl Port) {
        if p >= P || self.parked(p) {
            // one call in flight per place: the client never sends a second; answer it, carrying its handle back
            let moved = match req {
                Req::Send { moved, .. } | Req::Reply { moved, .. } => moved,
                _ => Moved::NONE,
            };
            if p < P {
                port.answer(p, Answer::back(err::EBUSY, moved));
            }
            return;
        }
        self.waits[p].tag = who.tag;
        match req {
            Req::Send { id, len, moved, call } if id & CONN_BIT != 0 => {
                self.svc_call(p, who, id, len, moved, call, svc, port)
            }
            Req::Send { id, len, moved, call } => self.send(p, who, id, None, len, moved, call, port),
            Req::Recv { id, rx } => self.recv(p, id, rx, port),
            Req::Reply { token, len, moved } => self.reply(p, who, token, len, moved, port),
            Req::Connect { service, badge } => self.connect(p, Caller { badge, ..who }, service, svc, port),
            Req::Signal { id, badge } => self.ep_signal(p, who, id, badge, port),
        }
    }

    // ---- app endpoints ----

    #[allow(clippy::too_many_arguments)]
    fn send(
        &mut self,
        p: usize,
        who: Caller,
        id: u32,
        via: Option<u8>,
        len: u32,
        moved: Moved,
        call: Option<Rx>,
        port: &mut impl Port,
    ) {
        if self.is_closed(id) {
            return port.answer(p, Answer::back(err::EPIPE, moved));
        }
        self.park(p, W::Send { id, len, moved, call, who, via });
        self.match_ep(id, port);
        if call.is_some_and(|r| r.poll) && matches!(self.waits[p].w, W::Send { .. }) {
            self.done(p, Answer::back(err::ETIMEDOUT, moved), port);
        }
    }

    fn recv(&mut self, p: usize, id: u32, rx: Rx, port: &mut impl Port) {
        // the receive is the pull of an EP_BIND signal: the next message may signal again
        if let Some(g) = self.sig.get_mut(ep_index(id)).filter(|g| g.id == id) {
            g.sent = false;
        }
        self.park(p, W::Recv { id, rx });
        self.match_ep(id, port);
        if rx.poll && matches!(self.waits[p].w, W::Recv { .. }) {
            self.done(p, Answer::err(err::ETIMEDOUT), port);
        }
    }

    /// Pair what waits on endpoint `id`, then signal its bound notification bit if something is left with no receiver.
    fn match_ep(&mut self, id: u32, port: &mut impl Port) {
        self.pair(id, port);
        let left = self.noticed(id) || self.oldest(|w| matches!(w, W::Send { id: i, .. } if *i == id)).is_some();
        let waiting = self.oldest(|w| matches!(w, W::Recv { id: i, .. } if *i == id)).is_some();
        if let (true, false, Some(g)) = (left, waiting, self.sig.get_mut(ep_index(id)))
            && g.id == id
            && g.bound
        {
            g.want = true;
            self.flush_signals(port);
        }
    }

    /// The client hart's notice: endpoint `id` is bound (`bound`) or not (EP_BIND). A bound endpoint with something
    /// already waiting signals now: the message came before the router heard of the bind.
    pub fn ep_bound(&mut self, id: u32, bound: bool, port: &mut impl Port) {
        let Some(g) = self.sig.get_mut(ep_index(id)) else { return };
        if g.id != id {
            *g = EpSig { id, ..EpSig::default() };
        }
        (g.bound, g.sent) = (bound, false);
        if bound {
            self.match_ep(id, port);
        } else {
            g.want = false;
        }
    }

    /// Whether endpoint `id` has a notice for its next receive: a connection to it ended, or one of its other peers.
    fn noticed(&self, id: u32) -> bool {
        self.ended_conn(id).is_some() || self.peers.get(ep_index(id)).is_some_and(|t| t.pending(id))
    }

    /// The first ended connection the process behind endpoint `ep` has not heard of. Costs nothing while none waits.
    fn ended_conn(&self, ep: u32) -> Option<usize> {
        let mut left = self.ended;
        while left != 0 {
            let i = left.trailing_zeros() as usize;
            if self.conns[i].ep == ep {
                return Some(i);
            }
            left &= left - 1;
        }
        None
    }

    /// The next notice of endpoint `id`, taken. A connection's slot is free again with it once its last handle is gone.
    fn take_notice(&mut self, id: u32) -> Option<peers::Notice> {
        let Some(i) = self.ended_conn(id) else { return self.peers.get_mut(ep_index(id))?.take(id) };
        self.ended &= !(1 << i);
        Some((self.conns[i].badge, self.conns[i].pid, true, false))
    }

    /// Pair the oldest sender of endpoint `id` with its oldest receiver, as long as both exist and the message fits.
    fn pair(&mut self, id: u32, port: &mut impl Port) {
        loop {
            // PEER_CLOSED notices go before any message
            if self.noticed(id) {
                let Some(r) = self.oldest(|w| matches!(w, W::Recv { id: i, .. } if *i == id)) else { return };
                if let Some((badge, pid, closed, lost)) = self.take_notice(id) {
                    let flags = (closed as u32 * recv::PEER_CLOSED) | (lost as u32 * recv::PEER_LOST);
                    let out = Out { badge, pid, flags, ..Out::default() };
                    self.done(r, Answer { a0: 0, out: Some(out), ..Answer::default() }, port);
                }
                continue;
            }
            let Some(s) = self.oldest(|w| matches!(w, W::Send { id: i, .. } if *i == id)) else { return };
            let Some(r) = self.oldest(|w| matches!(w, W::Recv { id: i, .. } if *i == id)) else { return };
            let (W::Send { len, moved, call, who, via, .. }, W::Recv { rx, .. }) = (self.waits[s].w, self.waits[r].w)
            else {
                return;
            };
            // #752 A: the receiver's error, the message stays queued (and keeps its handle)
            if len > rx.cap {
                let out = Out { len, ..Out::default() };
                self.done(r, Answer { a0: err::E2BIG, out: Some(out), ..Answer::default() }, port);
                continue;
            }
            if !rx.takes(&moved) {
                self.done(r, Answer::err(err::EMFILE), port);
                continue;
            }
            if let Some(c) = via.and_then(|i| self.conns.get_mut(i as usize)) {
                c.heard = true;
            } else if let Some(t) = self.peers.get_mut(ep_index(id)) {
                t.delivered(id, s, who.pid, who.badge);
            }
            self.deliver(s, r, len, moved, call, who, port);
        }
    }

    /// Sender `s`'s message to receiver `r`: the receiver's answer first (it takes the handle), then the sender's.
    #[allow(clippy::too_many_arguments)]
    fn deliver(
        &mut self,
        s: usize,
        r: usize,
        len: u32,
        moved: Moved,
        call: Option<Rx>,
        who: Caller,
        port: &mut impl Port,
    ) {
        if len != 0 {
            port.copy(s, r, len as usize);
        }
        let token = call.map_or(0, |_| self.token(s));
        let flags = if who.system { recv::SYSTEM } else { 0 };
        let out = Out { len, badge: who.badge, pid: who.pid, reply: token, flags, caps: who.caps };
        self.done(r, Answer { a0: 0, out: Some(out), give: moved, returned: false, copy: true }, port);
        match call {
            Some(rx) => {
                self.waits[s].w = W::Reply { server: r as u8, token, rx };
            }
            None => self.done(s, Answer::err(0), port),
        }
    }

    fn token(&mut self, c: usize) -> u32 {
        let w = &mut self.waits[c];
        let gen_no = w.token_gen.max(1);
        w.token_gen = if gen_no >= (1 << 24) - 1 { 1 } else { gen_no + 1 };
        gen_no << 8 | c as u32
    }

    /// IPC_REPLY by `p`: EBADF unless `token` names a caller waiting for `p`'s reply with exactly it. A reply the
    /// caller has no room for is the caller's error (E2BIG with the length, or EMFILE); the token is spent either way
    /// and a handle in the reply goes back to `p`.
    fn reply(&mut self, p: usize, who: Caller, token: u32, len: u32, moved: Moved, port: &mut impl Port) {
        let c = (token & 0xFF) as usize;
        let rx = match self.waits.get(c).map(|w| w.w) {
            Some(W::Reply { server, token: t, rx }) if server as usize == p && t == token && token != 0 => rx,
            _ => return port.answer(p, Answer::back(err::EBADF, moved)),
        };
        let back = if len > rx.cap {
            let out = Out { len, ..Out::default() };
            self.done(c, Answer { a0: err::E2BIG, out: Some(out), ..Answer::default() }, port);
            moved
        } else if !rx.takes(&moved) {
            self.done(c, Answer::err(err::EMFILE), port);
            moved
        } else {
            if len != 0 {
                port.copy(p, c, len as usize);
            }
            let out = Out { len, pid: who.pid, ..Out::default() };
            self.done(c, Answer { a0: 0, out: Some(out), give: moved, returned: false, copy: true }, port);
            Moved::NONE
        };
        port.answer(p, Answer::back(0, back));
    }

    /// The oldest place whose wait matches.
    fn oldest(&self, f: impl Fn(&W) -> bool) -> Option<usize> {
        let base = self.seq;
        (0..P).filter(|&p| f(&self.waits[p].w)).max_by_key(|&p| base.wrapping_sub(self.waits[p].seq))
    }

    // ---- services ----

    /// SVC_CONNECT. The grant's services mask first (EPERM), so a process does not even learn which services exist
    /// beyond the ones it may use; then the service (ENOENT: the kernel-bound endpoint if the kernel bound one and
    /// it still lives, else an in-kernel service), then a free connection (ENOSPC, also past the client's share).
    fn connect(&mut self, p: usize, who: Caller, service: u16, svc: &mut impl Services, port: &mut impl Port) {
        if service >= 32 || who.services & 1 << service == 0 {
            return port.answer(p, Answer::err(err::EPERM));
        }
        // A bound id is answered by its endpoint or by nothing: it never falls back to an in-kernel service of the
        // same id, and no app endpoint is ever consulted (invariant 6).
        let ep = self.bound[service as usize].ep;
        let live = if ep != 0 { !self.is_closed(ep) } else { svc.exists(service) };
        if !live {
            return port.answer(p, Answer::err(err::ENOENT));
        }
        let Some(i) = self.room(&who) else { return port.answer(p, Answer::err(err::ENOSPC)) };
        let gen_no = self.conns[i].gen_no.wrapping_add(1).max(1);
        self.conns[i] = Conn {
            used: true,
            gen_no,
            service,
            client: p as u8,
            pid: who.pid,
            badge: who.badge,
            caps: who.caps,
            system: who.system,
            heard: false,
            want: false,
            sent: false,
            dead: false,
            ep,
        };
        port.answer(p, Answer::err((CONN_BIT | (gen_no as u32) << 8 | i as u32) as isize));
    }

    /// Whether connection slot `i` is taken: open, or closed and its service has not heard of it.
    fn taken(&self, i: usize) -> bool {
        self.conns[i].used || self.ended & 1 << i != 0
    }

    /// A free connection slot for `who`, within its share (`objects::CONN_QUOTA`): the client hart counts the handles, this
    /// counts what they left behind as well.
    fn room(&self, who: &Caller) -> Option<usize> {
        let (mut mine, mut apps, mut free) = (0, 0, None);
        for (i, c) in self.conns.iter().enumerate() {
            if self.taken(i) {
                mine += (c.pid == who.pid) as usize;
                apps += !c.system as usize;
            } else if free.is_none() {
                free = Some(i);
            }
        }
        free.filter(|_| crate::objects::CONN_QUOTA.admits(mine, who.system, apps))
    }

    fn is_closed(&self, ep: u32) -> bool {
        self.closed.get(ep_index(ep)).is_some_and(|&c| c == ep)
    }

    /// Bind service id `service` to endpoint `ep`, whose receiver is the process `pid` the kernel just started at
    /// place `place` for that role (ADR-001 5.1). Kernel code only: no request, notice or syscall reaches this, so no
    /// process can claim a service id. False (nothing bound) for an id past the mask, an id already bound (it must
    /// end first, `service_ended`), no endpoint, or a place outside the router.
    pub fn bind_service(&mut self, service: u16, ep: u32, place: usize, pid: u32) -> bool {
        match self.bound.get_mut(service as usize) {
            Some(b) if b.ep == 0 && ep != 0 && place < P => {
                *b = Bind { ep, place: place as u8, pid };
                true
            }
            _ => false,
        }
    }

    /// Take `service`'s binding away because the start behind it failed before the process ever ran (rev-634i2 L2):
    /// the same end as `service_ended`, so queued senders get EPIPE, connections die, and a later start can bind anew.
    /// Only the binding to endpoint `ep` (the id carries its generation): a stale failure never unbinds a newer start.
    /// False: it was not bound to `ep`.
    pub fn unbind_service(&mut self, service: u16, ep: u32, svc: &mut impl Services, port: &mut impl Port) -> bool {
        if self.bound.get(service as usize).is_none_or(|b| b.ep == 0 || b.ep != ep) {
            return false;
        }
        self.service_ended(service, svc, port);
        true
    }

    /// `bind_service`, replacing a binding of `service` to another endpoint: that life ended (the kernel's supervisor says
    /// so), its clients get EPIPE (`unbind_service`), then the new endpoint is bound. Binding the same endpoint again
    /// changes nothing and is refused like any second bind.
    pub fn bind_replacing(
        &mut self,
        service: u16,
        ep: u32,
        place: usize,
        pid: u32,
        svc: &mut impl Services,
        port: &mut impl Port,
    ) -> bool {
        if let Some(old) = self.bound_ep(service).filter(|&o| o != ep) {
            self.unbind_service(service, old, svc, port);
        }
        self.bind_service(service, ep, place, pid)
    }

    /// The endpoint `service` is bound to.
    pub fn bound_ep(&self, service: u16) -> Option<u32> {
        self.bound.get(service as usize).map(|b| b.ep).filter(|&e| e != 0)
    }

    /// The (place, pid) of the process `service` is bound to.
    pub fn bound_to(&self, service: u16) -> Option<(usize, u32)> {
        let b = self.bound.get(service as usize).filter(|b| b.ep != 0)?;
        Some((b.place as usize, b.pid))
    }

    /// The connection a live id names.
    fn conn_of(&self, id: u32) -> Option<usize> {
        let i = (id & 0xFF) as usize;
        let c = self.conns.get(i)?;
        (id & CONN_BIT != 0 && c.used && (id >> 8) & 0xFFFF == c.gen_no as u32).then_some(i)
    }

    fn info(&self, i: usize, who: Caller) -> ConnInfo {
        let c = &self.conns[i];
        ConnInfo { conn: i as u8, client: c.client, pid: c.pid, badge: c.badge, caps: who.caps }
    }

    #[allow(clippy::too_many_arguments)]
    fn svc_call(
        &mut self,
        p: usize,
        who: Caller,
        id: u32,
        len: u32,
        moved: Moved,
        call: Option<Rx>,
        svc: &mut impl Services,
        port: &mut impl Port,
    ) {
        let Some(i) = self.conn_of(id).filter(|&i| self.conns[i].client as usize == p) else {
            return port.answer(p, Answer::back(err::EBADF, moved));
        };
        if self.conns[i].dead {
            return port.answer(p, Answer::back(err::EPIPE, moved));
        }
        // a call is the pull: the next signal may go out
        self.conns[i].sent = false;
        if self.conns[i].ep != 0 {
            // the kernel-bound endpoint: queued and delivered like any app endpoint's message (badge, PEER_CLOSED)
            let who = Caller { badge: self.conns[i].badge, ..who };
            return self.send(p, who, self.conns[i].ep, Some(i as u8), len, moved, call, port);
        }
        let info = self.info(i, who);
        let out = svc.call(self.conns[i].service, &info, port.buf(p), len as usize, moved, call.is_none());
        match out {
            SvcOut::Hold => self.park(p, W::Held { conn: i as u8, rx: call, own: moved }),
            SvcOut::Fail(e) => port.answer(p, Answer::back(e, moved)),
            SvcOut::Reply { len, give } => {
                if let Some(g) = self.svc_reply(p, call, len, give, moved, port) {
                    svc.rejected(self.conns[i].service, g);
                }
            }
        }
        self.poll(svc, port);
    }

    /// A service's reply to place `p` (now, or a held call later).
    /// A service's reply to place `p` (now, or a held call later); `own` is the handle the caller moved with the call.
    /// A reply the caller can take is delivered with its handle. One it cannot (a SEND, a buffer too small, no free
    /// slot): the caller's own handle goes back to it, a handle of the service's is returned here for
    /// `Services::rejected`.
    #[optimize(speed)]
    fn svc_reply(
        &mut self,
        p: usize,
        call: Option<Rx>,
        len: u32,
        give: Moved,
        own: Moved,
        port: &mut impl Port,
    ) -> Option<Moved> {
        let a0 = match call {
            None => 0,
            Some(rx) if len > rx.cap => err::E2BIG,
            Some(rx) if !rx.takes(&give) => err::EMFILE,
            Some(_) => {
                let a = Answer { a0: 0, out: Some(Out { len, ..Out::default() }), give, returned: false, copy: true };
                self.done(p, a, port);
                return None;
            }
        };
        let out = (a0 == err::E2BIG).then_some(Out { len, ..Out::default() });
        // the caller's own handle comes back to it; one the service consumed (gave nothing back) stays the service's
        let back = if give.is_some() && give == own { own } else { Moved::NONE };
        self.done(p, Answer { a0, out, ..Answer::back(0, back) }, port);
        (give.is_some() && give != own).then_some(give)
    }

    /// The services' deferred replies and signals, and signals that found no room before.
    #[optimize(speed)]
    pub fn poll(&mut self, svc: &mut impl Services, port: &mut impl Port) {
        // one slot per place: a service can answer each held call once per poll
        let mut rejected = [None; P];
        let mut n = 0;
        svc.poll(&mut |s, e| match e {
            SvcEvent::Reply { p, len, give } => {
                // only the service that holds the call answers it; a call cancelled meanwhile is no longer Held, and
                // the handle the service gave is still the service's (not the caller's own, which cancel returned)
                let g = match self.waits.get(p).map(|w| (w.w, w.gone)) {
                    Some((W::Held { conn, rx, own }, _)) if self.conns[conn as usize].service == s => {
                        self.svc_reply(p, rx, len, give, own, port)
                    }
                    Some((_, gone)) => (give.is_some() && give != gone).then_some(give),
                    None => give.is_some().then_some(give),
                };
                if let Some(g) = g {
                    match rejected.get_mut(n) {
                        Some(slot) => {
                            *slot = Some((s, g));
                            n += 1;
                        }
                        None => {
                            debug_assert!(false, "more rejected service handles than places");
                            self.lost += 1;
                        }
                    }
                }
            }
            SvcEvent::Signal { conn } => {
                if let Some(c) = self.conns.get_mut(conn as usize).filter(|c| c.used) {
                    c.want = true;
                }
            }
        });
        for (s, g) in rejected.iter().flatten() {
            svc.rejected(*s, *g);
        }
        self.flush_signals(port);
    }

    /// Whether a signal still waits for room (`flush_signals`): the caller keeps polling the router while so.
    #[optimize(speed)]
    pub fn signals_pending(&self) -> bool {
        self.conns.iter().any(|c| c.used && c.want && !c.sent) || self.sig.iter().any(|g| g.want && !g.sent)
    }

    #[optimize(speed)]
    fn flush_signals(&mut self, port: &mut impl Port) {
        // an endpoint's readiness (EP_BIND): its id is signalled like a connection's (the client hart finds the bind)
        for g in self.sig.iter_mut().filter(|g| g.want && !g.sent) {
            if port.signal(0, g.id) {
                (g.want, g.sent) = (false, true);
            }
        }
        for (i, conn) in self.conns.iter_mut().enumerate().take(CONN_MAX) {
            let c = *conn;
            if c.used
                && c.want
                && !c.sent
                && port.signal(c.client as usize, CONN_BIT | (c.gen_no as u32) << 8 | i as u32)
            {
                (conn.want, conn.sent) = (false, true);
            }
        }
    }

    /// EP_SIGNAL (#876), always answered now. EPERM unless `p` runs the very process the kernel bound `id` to a service
    /// for: a receive handle alone is not enough, it can be passed on. ENOENT unless `badge` is a connection to `id` the
    /// process got a message over and whose end it has not been told (`heard`), so it names no client it does not know
    /// already. Otherwise 0, whatever becomes of the signal: the answer does not say whether the client bound a bit or
    /// has a signal waiting. That the client gets one signal at most until its next call is `flush_signals`'.
    fn ep_signal(&mut self, p: usize, who: Caller, id: u32, badge: u32, port: &mut impl Port) {
        let bound = |b: &Bind| b.ep != 0 && b.ep == id && b.place as usize == p && b.pid == who.pid;
        let a0 = if !self.bound.iter().any(bound) {
            err::EPERM
        } else if let Some(c) = self.conns.iter_mut().find(|c| c.used && c.heard && c.ep == id && c.badge == badge) {
            c.want = true;
            self.flush_signals(port);
            0
        } else {
            err::ENOENT
        };
        port.answer(p, Answer::err(a0));
    }

    // ---- notices from the client hart ----

    /// Place `p`'s call `tag` is withdrawn (`why`: ETIMEDOUT for a timeout, EPIPE when its process ended): answered now
    /// with `why` and the handle it carried, unless it was answered already (or `tag` is an earlier call's). A service holding it drops it first.
    pub fn cancel(&mut self, p: usize, tag: u32, why: isize, svc: &mut impl Services, port: &mut impl Port) {
        let Some(w) = self.waits.get(p).filter(|w| w.tag == tag).map(|w| w.w) else { return };
        let moved = match w {
            W::Idle => return,
            W::Send { moved, .. } => moved,
            W::Held { conn, .. } => {
                // the service drops the call and returns the caller's handle; it answers nothing for `p` after this
                let moved = svc.cancel(self.conns[conn as usize].service, p);
                self.waits[p].gone = moved;
                moved
            }
            W::Recv { .. } | W::Reply { .. } => Moved::NONE,
        };
        self.done(p, Answer::back(why, moved), port);
    }

    /// Place `p`'s process ended: its own call is withdrawn (EPIPE, whatever its tag), and every caller whose call it
    /// had received and not answered wakes with EPIPE (its token dies with it), so no new process in the place can
    /// answer an old call.
    pub fn ended(&mut self, p: usize, svc: &mut impl Services, port: &mut impl Port) {
        if p >= P {
            return;
        }
        if self.parked(p) {
            self.cancel(p, self.waits[p].tag, err::EPIPE, svc, port);
        }
        for c in 0..P {
            if matches!(self.waits[c].w, W::Reply { server, .. } if server as usize == p) {
                self.done(c, Answer::err(err::EPIPE), port);
            }
        }
        // a service bound to this place's process ends with it
        for service in 0..SERVICES as u16 {
            if self.bound[service as usize].ep != 0 && self.bound[service as usize].place as usize == p {
                self.service_ended(service, svc, port);
            }
        }
        // PEER_CLOSED for every service that heard from it and every endpoint it sent on; a receiver already waiting gets
        // its notice now
        for i in 0..CONN_MAX {
            let c = &mut self.conns[i];
            if c.used && c.client as usize == p && core::mem::take(&mut c.heard) {
                self.ended |= 1 << i;
            }
        }
        for service in 0..SERVICES {
            let ep = self.bound[service].ep;
            if ep != 0 && self.ended_conn(ep).is_some() {
                self.match_ep(ep, port);
            }
        }
        self.peers.iter_mut().for_each(|t| t.ended(p));
        // (an endpoint nobody waits on signals its bound bit, EP_BIND)
        for i in 0..EP_MAX {
            let id = self.peers[i].id();
            if id != 0 && self.peers[i].pending(id) {
                self.match_ep(id, port);
            }
        }
    }

    /// Whether some place waits for place `p`'s reply (tests: none after `ended(p)`).
    pub fn waits_on(&self, p: usize) -> bool {
        self.waits.iter().any(|w| matches!(w.w, W::Reply { server, .. } if server as usize == p))
    }

    /// Endpoint `id` lost its last receiver: its queued senders get EPIPE (their handles back), and so does every
    /// later SEND or CALL on it.
    pub fn ep_closed(&mut self, id: u32, port: &mut impl Port) {
        if let Some(c) = self.closed.get_mut(ep_index(id)) {
            *c = id;
        }
        // rev-634i2 L1: a service bound to this endpoint is gone with it, whether or not its process lives: the closed
        // mark is one id per index and a reused index would overwrite it, so the binding itself must go
        for service in 0..SERVICES as u16 {
            if self.bound[service as usize].ep == id {
                self.bound[service as usize] = Bind::default();
                for c in self.conns.iter_mut().filter(|c| c.used && c.service == service && c.ep == id) {
                    (c.dead, c.want, c.sent) = (true, true, false);
                }
            }
        }
        // nobody reads its notices any more
        while let Some(i) = self.ended_conn(id) {
            self.ended &= !(1 << i);
        }
        self.conns.iter_mut().filter(|c| c.ep == id).for_each(|c| c.heard = false);
        if let Some(t) = self.peers.get_mut(ep_index(id)) {
            t.clear(id);
        }
        if let Some(g) = self.sig.get_mut(ep_index(id)) {
            *g = EpSig::default();
        }
        for p in 0..P {
            if let W::Send { id: i, moved, .. } = self.waits[p].w
                && i == id
            {
                self.done(p, Answer::back(err::EPIPE, moved), port);
            }
        }
    }

    /// Service `service` ended (a user-mode service's process died or restarts): its held calls answer EPIPE with the
    /// callers' handles back, every connection to it is dead (each client's next call answers EPIPE; the client
    /// closes it and connects again), and each connection's bound bit is signalled so a client that waits learns of
    /// it without a call.
    pub fn service_ended(&mut self, service: u16, svc: &mut impl Services, port: &mut impl Port) {
        for p in 0..P {
            if let W::Held { conn, .. } = self.waits[p].w
                && self.conns[conn as usize].service == service
            {
                self.cancel(p, self.waits[p].tag, err::EPIPE, svc, port);
            }
        }
        for c in self.conns.iter_mut().filter(|c| c.used && c.service == service) {
            (c.dead, c.want, c.sent) = (true, true, false);
        }
        // a kernel-bound service is unbound with its process (its connections were marked dead above): its queued senders get EPIPE, a new start binds anew
        if let Some(b) = self.bound.get_mut(service as usize).filter(|b| b.ep != 0) {
            let ep = core::mem::take(b).ep;
            self.ep_closed(ep, port);
        }
        self.flush_signals(port);
    }

    /// Connection `id`'s last handle is gone: the service hears of it (`Services::closed`) and the id dies. A kernel-
    /// bound server hears it as PEER_CLOSED for the client's badge (rev-634i2 L5), unless the same client still holds
    /// another connection under that badge.
    pub fn disconnect(&mut self, id: u32, svc: &mut impl Services, port: &mut impl Port) {
        if let Some(i) = self.conn_of(id) {
            let c = self.conns[i];
            let info = ConnInfo { conn: i as u8, client: c.client, pid: c.pid, badge: c.badge, caps: c.caps };
            if !c.dead && c.ep == 0 {
                svc.closed(c.service, &info);
            }
            // the slot keeps who it was: a notice that waits, now or since the client ended, names it
            self.conns[i] = Conn { used: false, heard: false, want: false, sent: false, ..c };
            if c.heard {
                let again =
                    |o: &&mut Conn| o.used && !o.dead && o.ep == c.ep && o.client == c.client && o.badge == c.badge;
                match self.conns.iter_mut().find(again) {
                    Some(o) => o.heard = true,
                    None => {
                        self.ended |= 1 << i;
                        self.match_ep(c.ep, port);
                    }
                }
            }
        }
    }

    /// A new stage (check builds): every parked call is answered EPIPE first (handles back), then all state goes; the
    /// token generations go on.
    pub fn reset(&mut self, svc: &mut impl Services, port: &mut impl Port) {
        for p in 0..P {
            self.cancel(p, self.waits[p].tag, err::EPIPE, svc, port);
        }
        for i in 0..CONN_MAX {
            if self.conns[i].used {
                self.disconnect(CONN_BIT | (self.conns[i].gen_no as u32) << 8 | i as u32, svc, port);
            }
        }
        self.ended = 0;
        self.closed = [0; EP_MAX];
        self.sig = [EpSig::default(); EP_MAX];
        self.bound = [Bind::default(); SERVICES];
    }
}

#[cfg(test)]
mod tests;
