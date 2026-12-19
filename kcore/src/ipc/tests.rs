//! Host tests of the IPC router and its client side (#625 group b): both halves driven through two simulated FIFOs
//! (the mailbox: requests and notices to the router, answers and signals back), so every interleaving of delivery,
//! cancel and process end the kernel can see is a test input.
extern crate std;
use super::client::{Call, CallKind, Client};
use super::echo::Echo;
use super::*;
use crate::handles::{Handles, Obj, PER_APP};
use crate::objects::{Machine, Notice, Objects};
use lichen_abi::err;
use lichen_abi::rights::{self, Kind, DUP, RECV, SEND, SIGNAL, TRANSFER, WAIT};
use lichen_abi::svc::{echo::op, id};
use proptest::prelude::*;
use std::collections::VecDeque;
use std::vec;
use std::vec::Vec;

const P: usize = 4;

enum ToRouter {
    Req(usize, Caller, Req),
    Cancel(usize, u32, isize),
    Ended(usize),
    Notice(Notice),
}
enum ToClient {
    Answer(usize, Answer),
    Signal(u32),
}

/// The router's port: bounce buffers and the queue back to the client hart.
struct Wire {
    bounce: [[u8; MSG_MAX]; P],
    back: VecDeque<ToClient>,
    /// Answers per place, to check "exactly one answer per request".
    answers: [u32; P],
    /// The queue to the client hart refuses this many answers (rev-625b M1); refused ones wait in order.
    refuse: u32,
    out: outbox::Outbox<(usize, Answer), P>,
}
impl Wire {
    fn new() -> Self {
        Wire {
            bounce: [[0; MSG_MAX]; P],
            back: VecDeque::new(),
            answers: [0; P],
            refuse: 0,
            out: outbox::Outbox::new(),
        }
    }
    /// The kernel's poll: refused answers again, oldest first.
    fn flush(&mut self) {
        let (back, refuse) = (&mut self.back, &mut self.refuse);
        self.out.flush(|(p, a)| Self::offer(back, refuse, p, a));
    }
    fn offer(back: &mut VecDeque<ToClient>, refuse: &mut u32, p: usize, a: Answer) -> bool {
        if *refuse > 0 {
            *refuse -= 1;
            return false;
        }
        back.push_back(ToClient::Answer(p, a));
        true
    }
}
impl Port for Wire {
    fn copy(&mut self, from: usize, to: usize, len: usize) {
        let b = self.bounce[from];
        self.bounce[to][..len].copy_from_slice(&b[..len]);
    }
    fn buf(&mut self, p: usize) -> &mut [u8; MSG_MAX] {
        &mut self.bounce[p]
    }
    fn answer(&mut self, p: usize, a: Answer) {
        self.answers[p] += 1;
        let (back, refuse) = (&mut self.back, &mut self.refuse);
        assert!(self.out.send((p, a), |(p, a)| Self::offer(back, refuse, p, a)), "one answer per place: never full");
    }
    fn signal(&mut self, _p: usize, conn: u32) -> bool {
        self.back.push_back(ToClient::Signal(conn));
        true
    }
}

/// The client hart's machine: wakes and cancel requests from the objects.
#[derive(Default)]
struct Mach {
    woke: Vec<(usize, isize)>,
    cancels: Vec<usize>,
}
impl Machine for Mach {
    fn wake(&mut self, p: usize, a0: isize) {
        self.woke.push((p, a0));
    }
    fn cancel(&mut self, p: usize) {
        self.cancels.push(p);
    }
}

struct Sim {
    h: Handles<P>,
    o: Objects<P>,
    c: Client<P>,
    m: Mach,
    r: Router<P>,
    svc: Echo,
    wire: Wire,
    to_router: VecDeque<ToRouter>,
    /// What the last answer gave each live place.
    got: [Option<client::Applied>; P],
    requests: [u32; P],
    /// What each place's receive buffer got (the copy the kernel would do).
    rx: [Vec<u8>; P],
    alive: [bool; P],
    /// Each place's grant services mask (every place may reach ECHO unless a test says otherwise).
    services: [u32; P],
    /// What happened, so a test can show its interleavings reached every exit.
    stats: Stats,
}

#[derive(Clone, Copy, Debug, Default)]
struct Stats {
    delivered: u32,
    returned: u32,
    orphaned: u32,
    timed_out: u32,
    too_big: u32,
}

impl Sim {
    fn new() -> Self {
        let mut h = Handles::new();
        (0..P).for_each(|p| h.set_limit(p, PER_APP));
        Sim {
            h,
            o: Objects::new(),
            c: Client::new(),
            m: Mach::default(),
            r: Router::new(),
            svc: Echo::new(),
            wire: Wire::new(),
            to_router: VecDeque::new(),
            got: [None; P],
            requests: [0; P],
            rx: Default::default(),
            alive: [true; P],
            services: [1 << id::ECHO; P],
            stats: Stats::default(),
        }
    }
    fn obj(&self, p: usize, v: isize) -> Obj {
        assert!(v > 0, "not a handle: {v}");
        self.h.get(p, v as usize).unwrap()
    }
    /// The kernel's bootstrap: `from`'s handle `v` moves into `to`'s table (a stage's start arguments).
    fn give(&mut self, from: usize, v: isize, to: usize) -> isize {
        let (o, slot) = self.h.lend(from, v as usize).unwrap();
        self.h.unreserve(from, slot);
        let r = self.h.reserve(to).unwrap();
        self.h.fill(to, r, o.kind, o.rights, o.object, o.badge)
    }
    /// An endpoint of `server` and a SEND (+TRANSFER) handle to it in `client`.
    fn pair(&mut self, server: usize, client: usize) -> (isize, isize) {
        let e = self.o.ep_create(server, &mut self.h);
        let d = self.o.dup(server, self.obj(server, e), SEND | DUP | TRANSFER, &mut self.h);
        (e, self.give(server, d, client))
    }
    fn syscall(&mut self, p: usize, kind: CallKind, call: Call, payload: &[u8]) -> Result<(), isize> {
        let req = self.c.begin(p, kind, &call, &mut self.h, &mut self.o)?;
        self.wire.bounce[p][..payload.len()].copy_from_slice(payload);
        self.requests[p] += 1;
        let grant = crate::grant::Grant {
            origin: lichen_abi::manifest::Origin::Sd,
            caps: 0x10 + p as u32,
            services: self.services[p],
            ..crate::grant::Grant::builtin()
        };
        let who = self.c.caller(p, 0x100 + p as u32, &grant, call.ep);
        self.to_router.push_back(ToRouter::Req(p, who, req));
        Ok(())
    }
    fn call_on(&mut self, p: usize, ep: isize, payload: &[u8], cap: u32, moved: (u32, u32)) -> Result<(), isize> {
        let ep = Some(self.obj(p, ep));
        let c = Call {
            ep,
            send_len: payload.len() as u32,
            handle: moved.0,
            rights: moved.1,
            recv_cap: cap,
            recv_ptr: 0x200,
            desc: 0x300,
            ..Call::default()
        };
        self.syscall(p, CallKind::Call, c, payload)
    }
    fn send_on(&mut self, p: usize, ep: isize, payload: &[u8], moved: (u32, u32)) -> Result<(), isize> {
        let ep = Some(self.obj(p, ep));
        let c = Call {
            ep,
            send_len: payload.len() as u32,
            handle: moved.0,
            rights: moved.1,
            desc: 0x300,
            ..Call::default()
        };
        self.syscall(p, CallKind::Send, c, payload)
    }
    fn recv_on(&mut self, p: usize, ep: isize, cap: u32) -> Result<(), isize> {
        let c = Call { ep: Some(self.obj(p, ep)), recv_cap: cap, recv_ptr: 0x100, desc: 0x300, ..Call::default() };
        self.syscall(p, CallKind::Recv, c, &[])
    }
    fn reply(&mut self, p: usize, token: u32, payload: &[u8], moved: (u32, u32)) -> Result<(), isize> {
        let c = Call { send_len: payload.len() as u32, token, handle: moved.0, rights: moved.1, ..Call::default() };
        self.syscall(p, CallKind::Reply, c, payload)
    }
    fn connect(&mut self, p: usize, service: u16, notify: Option<(isize, u8)>) -> Result<(), isize> {
        let notify = notify.map(|(n, bit)| (self.obj(p, n), bit));
        self.syscall(p, CallKind::Connect, Call { service, notify, ..Call::default() }, &[])
    }
    fn kill(&mut self, p: usize) {
        self.alive[p] = false;
        self.c.orphan(p);
        self.o.release_proc(p, &mut self.h);
        self.notices();
    }
    fn timeout(&mut self, p: usize) {
        self.c.want_cancel(p);
        self.notices();
    }
    /// Everything the client hart owes the router reaches it (and what it answers is delivered).
    fn settle_notices(&mut self) {
        self.notices();
        self.settle();
    }
    fn notices(&mut self) {
        while let Some((p, tag, why)) = self.c.next_cancel() {
            self.to_router.push_back(ToRouter::Cancel(p, tag, why));
            self.c.sent(p);
        }
        while let Some(p) = self.c.next_gone() {
            self.to_router.push_back(ToRouter::Ended(p));
            self.c.gone_sent(p);
        }
        while let Some(n) = self.o.peek_notice() {
            self.to_router.push_back(ToRouter::Notice(n));
            self.o.ack_notice(n);
        }
    }
    /// One message to the router.
    fn router_step(&mut self) -> bool {
        let Some(m) = self.to_router.pop_front() else { return false };
        match m {
            ToRouter::Req(p, who, req) => self.r.request(p, who, req, &mut self.svc, &mut self.wire),
            ToRouter::Cancel(p, tag, why) => self.r.cancel(p, tag, why, &mut self.svc, &mut self.wire),
            ToRouter::Ended(p) => self.r.ended(p, &mut self.svc, &mut self.wire),
            ToRouter::Notice(Notice::EpClosed(id)) => self.r.ep_closed(id, &mut self.wire),
            ToRouter::Notice(Notice::Disconnect(id)) => self.r.disconnect(id, &mut self.svc, &mut self.wire),
            ToRouter::Notice(Notice::EpBind(id, bound)) => self.r.ep_bound(id, bound, &mut self.wire),
        }
        true
    }
    /// One message to the client hart.
    fn client_step(&mut self) -> bool {
        let Some(m) = self.wire.back.pop_front() else { return false };
        match m {
            ToClient::Answer(p, a) => {
                let st = &mut self.stats;
                st.delivered += (a.give.is_some() && !a.returned) as u32;
                st.returned += a.returned as u32;
                st.timed_out += (a.a0 == err::ETIMEDOUT) as u32;
                st.too_big += (a.a0 == err::E2BIG) as u32;
                let applied = self.c.apply(p, a, &mut self.h, &mut self.o);
                self.stats.orphaned += applied.is_none() as u32;
                if let Some(x) = applied {
                    if let Some((_, len)) = x.copy {
                        self.rx[p] = self.wire.bounce[p][..len as usize].to_vec();
                    }
                }
                self.got[p] = applied;
                self.notices();
            }
            ToClient::Signal(conn) => self.o.conn_signal(conn, &mut self.m),
        }
        true
    }
    /// Everything delivered both ways.
    fn settle(&mut self) {
        loop {
            self.wire.flush();
            if !(self.router_step() || self.client_step()) {
                break;
            }
        }
    }
    fn a0(&mut self, p: usize) -> Option<isize> {
        self.got[p].map(|x| x.a0)
    }
    fn out(&self, p: usize) -> [u32; 7] {
        let b = self.got[p].unwrap().out.unwrap();
        core::array::from_fn(|i| u32::from_le_bytes(b[i * 4..i * 4 + 4].try_into().unwrap()))
    }
    /// Every object's references are exactly its handles in every table plus the handles lent to calls in flight.
    fn refs_add_up(&self) -> Result<(), std::string::String> {
        let mut want: std::collections::HashMap<(u8, u16), u16> = Default::default();
        for p in 0..P {
            for o in self.h.entries(p).chain(self.c.lent(p)) {
                if matches!(o.kind, Kind::Notify | Kind::Timer | Kind::Endpoint | Kind::Shm) {
                    *want.entry((o.kind as u8, o.object)).or_default() += 1;
                }
            }
        }
        for k in [Kind::Notify, Kind::Endpoint, Kind::Shm] {
            for i in 0..32u16 {
                let (have, need) = (self.o.refs(k, i), want.get(&(k as u8, i)).copied().unwrap_or(0));
                // a timer holds one reference on its notification, a connection one on its bound notification
                if k != Kind::Notify && have != need || k == Kind::Notify && have < need {
                    return Err(std::format!("{k:?} {i}: {have} references, {need} holders"));
                }
            }
        }
        Ok(())
    }
}

#[test]
fn app_call_and_reply() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    s.recv_on(0, server, 64).unwrap();
    s.call_on(1, client, b"ping", 32, (0, 0)).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(0));
    assert_eq!(&s.rx[0], b"ping");
    let [len, handle, badge, pid, token, flags, caps] = s.out(0);
    assert_eq!((len, handle, badge, pid, flags, caps), (4, 0, s.obj(1, client).badge, 0x101, 0, 0x11));
    assert_ne!(token, 0);
    assert!(s.c.busy(1), "the caller waits for the reply");
    // only the server, only with the token
    s.reply(2, token, b"x", (0, 0)).unwrap();
    s.settle();
    assert_eq!(s.a0(2), Some(err::EBADF));
    s.reply(0, token, b"pong!", (0, 0)).unwrap();
    s.settle();
    assert_eq!((s.a0(0), s.a0(1)), (Some(0), Some(0)));
    assert_eq!(&s.rx[1], b"pong!");
    s.reply(0, token, b"again", (0, 0)).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(err::EBADF), "single use");
    assert_eq!(s.requests, s.wire.answers);
}

/// #752 option A: a too-small RECV gets E2BIG and the length; the message stays at the head, FIFO kept.
#[test]
fn recv_too_small_keeps_the_head() {
    let mut s = Sim::new();
    let (server, c1) = s.pair(0, 1);
    let d = s.o.dup(1, s.obj(1, c1), SEND, &mut s.h);
    let c2 = s.give(1, d, 2);
    s.send_on(1, c1, &[7; 40], (0, 0)).unwrap();
    s.settle();
    s.send_on(2, c2, b"small", (0, 0)).unwrap();
    s.settle();
    s.recv_on(0, server, 16).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(err::E2BIG));
    assert_eq!(s.out(0)[0], 40, "out_len names the length needed");
    assert!(s.c.busy(1) && s.c.busy(2), "both senders still queued");
    s.recv_on(0, server, 40).unwrap();
    s.settle();
    assert_eq!((s.a0(0), s.rx[0].len()), (Some(0), 40), "the same head message, not the small one behind it");
    assert_eq!(s.a0(1), Some(0));
    s.recv_on(0, server, 16).unwrap();
    s.settle();
    assert_eq!((s.a0(0), &s.rx[0][..]), (Some(0), &b"small"[..]));
}

/// #626: shared memory moving through IPC. A handle lent to a message takes its window with it (and the creator's
/// REVOKE handle is refused a move); the receiver gets the reduced rights when it is delivered; a refused move returns
/// the handle to the sender without its window; and a sender that ends before delivery leaves no reference behind.
mod shm_moves {
    use super::*;
    use crate::shm::{Backing, Pool};
    use lichen_abi::calls::prot;
    use lichen_abi::rights::{MAP, READ, REVOKE};

    struct Mem(Pool);
    impl Backing for Mem {
        fn alloc(&mut self, len: u32) -> Option<(u32, u32)> {
            self.0.alloc(len).map(|a| (a, a))
        }
        fn free(&mut self, t: u32, _base: u32, len: u32) -> bool {
            self.0.free(t, len);
            true
        }
    }
    /// Process 1 (the client) holds a mapped, movable dup `d` of an object it created; process 0 serves.
    fn world() -> (Sim, isize, isize, isize, isize) {
        let mut s = Sim::new();
        let (server, client) = s.pair(0, 1);
        let mut mem = Mem(Pool::new(0x4FF4_0000, 4).unwrap());
        let v = s.o.shm.create(1, 4096, 1 << 20, &mut mem, &mut s.h);
        assert!(v > 0);
        let d = s.o.dup(1, s.obj(1, v), READ | MAP | TRANSFER, &mut s.h);
        assert!(s.o.shm.map(1, s.obj(1, d), d as u32, prot::READ) > 0);
        assert!(s.o.shm.windows_of(1)[0].is_some());
        let _ = s.o.shm.take_dirty();
        (s, server, client, v, d)
    }

    #[test]
    fn delivered_with_fewer_rights_and_no_window_at_the_sender() {
        let (mut s, server, client, v, d) = world();
        // the creator's REVOKE handle never moves
        assert_eq!(s.send_on(1, client, b"x", (v as u32, READ | MAP)), Err(err::EPERM));
        s.send_on(1, client, b"x", (d as u32, READ)).unwrap();
        assert!(s.h.get(1, d as usize).is_none(), "lent to the message");
        assert_eq!(s.o.shm.windows_of(1), [None; 4], "its window went with it");
        assert_ne!(s.o.shm.take_dirty() & 0b10, 0, "the kernel reloads place 1's view");
        s.refs_add_up().unwrap();
        s.recv_on(0, server, 8).unwrap();
        s.settle();
        let hv = s.out(0)[1];
        let r = s.h.get(0, hv as usize).expect("a handle arrived");
        assert_eq!((r.kind, r.rights), (Kind::Shm, READ), "reduced, and never REVOKE");
        assert_eq!(r.rights & REVOKE, 0);
        s.refs_add_up().unwrap();
        assert_eq!(s.o.shm.refs(r.object), 2, "the creator's and the receiver's");
    }

    #[test]
    fn refused_returns_the_handle_without_its_window() {
        let (mut s, server, client, _v, d) = world();
        s.send_on(1, client, b"x", (d as u32, READ)).unwrap();
        s.settle();
        s.h.set_limit(0, s.h.count(0)); // the receiver has no slot
        s.recv_on(0, server, 8).unwrap();
        s.settle();
        assert_eq!(s.a0(0), Some(err::EMFILE));
        assert!(s.c.lent(1).is_some(), "still the sender's, in its message");
        s.refs_add_up().unwrap();
        s.h.set_limit(0, PER_APP);
        s.kill(1); // the sender gives up: nothing is delivered
        s.settle();
        s.refs_add_up().unwrap();
    }

    #[test]
    fn a_sender_that_ended_before_delivery_leaves_no_reference() {
        let (mut s, _server, client, v, d) = world();
        let obj = s.obj(1, v).object;
        s.send_on(1, client, b"x", (d as u32, READ)).unwrap();
        s.kill(1);
        s.settle();
        s.refs_add_up().unwrap();
        s.o.release_proc(1, &mut s.h);
        s.settle();
        assert_eq!(s.o.shm.refs(obj), 0, "the creator ended too: the object is dead, not leaked");
        s.refs_add_up().unwrap();
    }
}

/// A receiver with no slot for the handle a message carries: EMFILE for it, the message and its handle stay.
#[test]
fn no_slot_keeps_message_and_handle() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    let n = s.o.notify_create(1, &mut s.h);
    s.send_on(1, client, b"h", (n as u32, WAIT)).unwrap();
    s.settle();
    assert!(s.h.get(1, n as usize).is_none(), "lent to the message");
    s.h.set_limit(0, s.h.count(0));
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(err::EMFILE));
    assert!(s.c.lent(1).is_some(), "still the sender's, in its message");
    s.refs_add_up().unwrap();
    s.h.set_limit(0, PER_APP);
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(0));
    let got = s.out(0)[1];
    assert_eq!(s.h.get(0, got as usize).map(|o| (o.kind, o.rights)), Some((Kind::Notify, WAIT)));
    assert_eq!(s.a0(1), Some(0));
    assert_eq!(s.c.lent(1), None);
    s.refs_add_up().unwrap();
    assert_eq!(s.o.live().0, 1, "one notification, its reference moved");
}

/// A reply too long for the caller is the caller's E2BIG with the length; the replier gets 0 and its handle back.
#[test]
fn a_long_reply_is_the_callers_error() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    s.call_on(1, client, b"q", 4, (0, 0)).unwrap();
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    let token = s.out(0)[4];
    s.a0(0);
    let n = s.o.notify_create(0, &mut s.h);
    s.reply(0, token, &[1; 9], (n as u32, SIGNAL)).unwrap();
    s.settle();
    assert_eq!(s.a0(1), Some(err::E2BIG));
    assert_eq!(s.out(1)[0], 9);
    assert_eq!(s.a0(0), Some(0));
    assert_eq!(s.h.get(0, n as usize).map(|o| o.kind), Some(Kind::Notify), "the same value, back in its slot");
    assert_eq!(s.h.count(0), 2);
    s.refs_add_up().unwrap();
    s.reply(0, token, b"ok", (0, 0)).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(err::EBADF), "the token is spent");
}

#[test]
fn the_last_receiver_gone_is_epipe() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    let n = s.o.notify_create(1, &mut s.h);
    s.send_on(1, client, b"a", (n as u32, WAIT)).unwrap();
    s.settle();
    s.o.close(0, server as usize, &mut s.h);
    s.notices();
    s.settle();
    assert_eq!(s.a0(1), Some(err::EPIPE));
    assert_eq!(s.h.count(1), 2, "the handle came back");
    assert!(s.h.get(1, n as usize).is_some(), "as the very value the app holds");
    assert_eq!(s.send_on(1, client, b"b", (0, 0)), Err(err::EPIPE), "refused before it leaves");
    s.refs_add_up().unwrap();
}

/// The five exits of a handle moved to a service, each ending with it in exactly one table or released.
#[test]
fn moves_to_a_service_every_exit() {
    let mut s = Sim::new();
    s.connect(1, id::ECHO, None).unwrap();
    s.settle();
    let conn = s.a0(1).unwrap();
    assert!(conn > 0);
    assert_eq!(s.obj(1, conn).rights, rights::CONNECT);
    let n = s.o.notify_create(1, &mut s.h);
    // consumed: ECHO gives it back as a received handle
    s.call_on(1, conn, &[op::ECHO, 1, 2], 16, (n as u32, WAIT | TRANSFER)).unwrap();
    s.settle();
    assert_eq!(s.a0(1), Some(0));
    let back = s.out(1)[1] as isize;
    assert_eq!(s.obj(1, back).rights, WAIT | TRANSFER);
    s.refs_add_up().unwrap();
    // refused: REFUSE returns it into its own slot
    s.call_on(1, conn, &[op::REFUSE], 16, (back as u32, WAIT)).unwrap();
    s.settle();
    assert_eq!(s.a0(1), Some(err::EINVAL));
    assert_eq!(s.h.entries(1).filter(|o| o.kind == Kind::Notify).count(), 1, "the one notify handle, back in its slot");
    s.refs_add_up().unwrap();
    // timeout with the reply late: held, cancelled, the handle comes back
    let h2 = s.h.entries(1).find(|o| o.kind == Kind::Notify && o.rights & TRANSFER != 0).map(|_| ()).is_some();
    assert!(h2);
    let v = first(&s, 1, Kind::Notify, TRANSFER);
    s.call_on(1, conn, &[op::HOLD], 16, (v as u32, WAIT)).unwrap();
    s.settle();
    assert!(s.c.busy(1));
    s.timeout(1);
    s.settle();
    assert_eq!(s.a0(1), Some(err::ETIMEDOUT));
    s.refs_add_up().unwrap();
    // caller killed while parked: the lent original is released, the place busy until the answer
    let v = first(&s, 1, Kind::Notify, TRANSFER);
    s.call_on(1, conn, &[op::HOLD], 16, (v as u32, WAIT)).unwrap();
    s.settle();
    s.kill(1);
    assert!(s.c.busy(1), "not reusable before the router answered");
    s.settle();
    assert!(!s.c.busy(1));
    assert_eq!(s.o.live(), (0, 0, 0), "nothing left of the dead caller");
    assert_eq!((s.svc.cancelled, s.svc.closed), (2, 1), "cancelled before the disconnect");
    assert_eq!(s.r.connections(), 0);
    assert_eq!(s.requests, s.wire.answers);
}

fn first(s: &Sim, p: usize, k: Kind, need: u32) -> isize {
    for i in 0..PER_APP {
        for g in 1..8 {
            let v = g << 8 | i;
            if s.h.get(p, v).is_some_and(|o| o.kind == k && o.rights & need == need) {
                return v as isize;
            }
        }
    }
    panic!("no such handle");
}

/// A server that ends: a caller whose call it had received wakes EPIPE; the server's own receive is withdrawn; its
/// place stays busy until the router heard.
#[test]
fn a_server_that_ends_wakes_its_callers() {
    let mut s = Sim::new();
    let (server, c1) = s.pair(0, 1);
    let d = s.o.dup(1, s.obj(1, c1), SEND, &mut s.h);
    let c2 = s.give(1, d, 2);
    s.call_on(1, c1, b"a", 8, (0, 0)).unwrap();
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(0));
    s.call_on(2, c2, b"b", 8, (0, 0)).unwrap();
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert!(s.r.waits_on(0), "both calls received, neither answered");
    s.c.orphan(0);
    assert!(s.c.busy(0), "busy until the router heard");
    s.kill(0);
    s.settle();
    assert_eq!((s.a0(1), s.a0(2)), (Some(err::EPIPE), Some(err::EPIPE)));
    assert!(!s.r.waits_on(0) && !s.c.busy(0));
    // killed while parked in RECV: only its own receive goes, answered and let go
    let (server, client) = s.pair(3, 1);
    s.recv_on(3, server, 8).unwrap();
    s.settle();
    s.kill(3);
    s.settle();
    assert!(!s.c.busy(3) && !s.r.parked(3));
    assert_eq!(s.send_on(1, client, b"x", (0, 0)), Err(err::EPIPE), "nobody receives on it any more");
    assert_eq!(s.requests, s.wire.answers);
}

/// Decision 9: a service signals the bound bit once until the client pulls; SVC_CONNECT refuses a taken bit.
#[test]
fn signal_then_pull() {
    let mut s = Sim::new();
    let n = s.o.notify_create(1, &mut s.h);
    s.connect(1, id::ECHO, Some((n, 5))).unwrap();
    s.settle();
    let conn = s.a0(1).unwrap();
    assert_eq!(s.connect(1, id::ECHO, Some((n, 5))), Err(err::EBUSY));
    s.call_on(1, conn, &[op::SIGNAL], 8, (0, 0)).unwrap();
    s.settle();
    s.r.poll(&mut s.svc, &mut s.wire);
    s.settle();
    assert_eq!(s.o.event_wait(1, s.obj(1, n), 0, 0), crate::objects::Step::Done(1 << 5));
    assert_eq!(s.connect(1, 99, None).map(|_| ()), Ok(()));
    s.settle();
    assert_eq!(s.a0(1), Some(err::EPERM), "no bit for 99 (none can exist): refused before the lookup");
}

/// A held call, then RELEASE from another connection answers it as ECHO (a deferred reply).
#[test]
fn a_held_call_is_answered_later() {
    let mut s = Sim::new();
    s.connect(1, id::ECHO, None).unwrap();
    s.connect(2, id::ECHO, None).unwrap();
    s.settle();
    let (c1, c2) = (s.a0(1).unwrap(), s.a0(2).unwrap());
    s.call_on(1, c1, &[op::HOLD, 9], 8, (0, 0)).unwrap();
    s.settle();
    assert!(s.c.busy(1));
    s.call_on(2, c2, &[op::RELEASE], 8, (0, 0)).unwrap();
    s.settle();
    assert_eq!((s.a0(1), &s.rx[1][..]), (Some(0), &[op::HOLD, 9][..]));
    assert_eq!(s.a0(2), Some(0));
}

#[derive(Clone, Debug)]
enum Op {
    Call(usize, u8, bool),
    Recv(usize),
    Reply(usize),
    Svc(usize, u8, bool),
    Timeout(usize),
    Kill(usize),
    Router,
    Client,
    Close(usize),
    /// A new process takes an ended place, once it is not busy any more.
    Reload(usize),
}

fn op() -> impl Strategy<Value = Op> {
    let p = 0..P;
    prop_oneof![
        (p.clone(), 0u8..48, any::<bool>()).prop_map(|(a, b, c)| Op::Call(a, b, c)),
        p.clone().prop_map(Op::Recv),
        p.clone().prop_map(Op::Reply),
        (p.clone(), 0u8..6, any::<bool>()).prop_map(|(a, b, c)| Op::Svc(a, b, c)),
        p.clone().prop_map(Op::Timeout),
        p.clone().prop_map(Op::Kill),
        Just(Op::Router),
        Just(Op::Router),
        Just(Op::Client),
        Just(Op::Client),
        p.clone().prop_map(Op::Close),
        p.prop_map(Op::Reload),
    ]
}

/// Place 0 serves endpoint E; places 1..P hold SEND handles to it and echo connections, and notifications to move.
fn world() -> (Sim, isize, [isize; P], [isize; P]) {
    let mut s = Sim::new();
    let (e, _) = {
        let e = s.o.ep_create(0, &mut s.h);
        (e, 0)
    };
    let mut sends = [0; P];
    let mut conns = [0; P];
    for (p, send) in sends.iter_mut().enumerate().skip(1) {
        let d = s.o.dup(0, s.obj(0, e), SEND | TRANSFER, &mut s.h);
        *send = s.give(0, d, p);
        s.o.notify_create(p, &mut s.h);
        s.connect(p, id::ECHO, None).unwrap();
    }
    s.settle();
    for (p, c) in conns.iter_mut().enumerate().skip(1) {
        *c = s.a0(p).unwrap();
    }
    (s, e, sends, conns)
}

fn a_notify(s: &Sim, p: usize) -> u32 {
    for i in 0..PER_APP {
        for g in 1..64 {
            let v = g << 8 | i;
            if s.h.get(p, v).is_some_and(|o| o.kind == Kind::Notify && o.rights & TRANSFER != 0) {
                return v as u32;
            }
        }
    }
    0
}

/// Any interleaving of calls, receives, replies, service calls, timeouts, kills and mailbox deliveries: every request
/// gets exactly one answer, a handle is never in two tables or lost (references add up at every step), and once
/// everything ended and drained, nothing is left anywhere.
fn run(ops: Vec<Op>) -> Result<Stats, TestCaseError> {
    let (mut s, e, sends, conns) = world();
    let mut token = 0u32;
    for o in ops {
        match o {
            Op::Call(p, len, mv) if p != 0 && s.alive[p] && !s.c.busy(p) && s.h.get(p, sends[p] as usize).is_some() => {
                let h = if mv { (a_notify(&s, p), WAIT) } else { (0, 0) };
                let h = if h.0 == 0 { (0, 0) } else { h };
                let _ = s.call_on(p, sends[p], &std::vec![len; len as usize], 24, h);
            }
            Op::Recv(0) if s.alive[0] && !s.c.busy(0) && s.h.get(0, e as usize).is_some() => {
                let _ = s.recv_on(0, e, 32);
            }
            Op::Reply(0) if s.alive[0] && !s.c.busy(0) && token != 0 => {
                let _ = s.reply(0, token, b"re", (0, 0));
                token = 0;
            }
            Op::Svc(p, op, mv) if p != 0 && s.alive[p] && !s.c.busy(p) && s.h.get(p, conns[p] as usize).is_some() => {
                let h = if mv { (a_notify(&s, p), WAIT | TRANSFER) } else { (0, 0) };
                let h = if h.0 == 0 { (0, 0) } else { h };
                let _ = s.call_on(p, conns[p], &[op], 16, h);
            }
            Op::Timeout(p) if s.alive[p] => s.timeout(p),
            Op::Kill(p) if s.alive[p] => s.kill(p),
            Op::Router => {
                s.router_step();
            }
            Op::Client => {
                s.client_step();
                if let Some(x) = s.got[0] {
                    if let Some(out) = x.out {
                        let t = u32::from_le_bytes(out[16..20].try_into().unwrap());
                        if x.a0 == 0 && t != 0 {
                            token = t;
                        }
                    }
                }
            }
            Op::Reload(p) if !s.alive[p] && !s.c.busy(p) => {
                // its old handles are gone; a late answer or notice for the old process must never count for it
                s.alive[p] = true;
                s.h.set_limit(p, PER_APP);
            }
            Op::Close(p) if p != 0 && s.alive[p] && !s.c.busy(p) => {
                s.o.close(p, conns[p] as usize, &mut s.h);
                s.notices();
            }
            _ => {}
        }
        prop_assert!(s.refs_add_up().is_ok(), "{:?}", s.refs_add_up());
        for p in 0..P {
            prop_assert!(s.wire.answers[p] <= s.requests[p], "place {} answered more than asked", p);
        }
    }
    // the server ends first: no caller may still wait for its reply
    if s.alive[0] {
        s.kill(0);
    }
    s.settle();
    prop_assert!(!s.r.waits_on(0), "a caller still waits for a dead server");
    for p in 0..P {
        if s.alive[p] {
            s.kill(p);
        }
    }
    s.settle();
    prop_assert_eq!(s.requests, s.wire.answers, "every request answered exactly once");
    prop_assert_eq!(s.o.live(), (0, 0, 0), "nothing left");
    prop_assert_eq!(s.o.peek_notice(), None);
    prop_assert_eq!(s.r.connections(), 0);
    for p in 0..P {
        prop_assert!(!s.c.busy(p) && !s.r.parked(p));
        prop_assert_eq!(s.h.count(p), 0);
    }
    Ok(s.stats)
}

proptest! {
    #[test]
    fn two_fifos_never_lose_or_duplicate(ops in prop::collection::vec(op(), 1..150)) {
        run(ops)?;
    }
}

/// The interleavings the property explores reach every exit of a move, and the #752 and timeout paths.
#[test]
fn the_property_reaches_every_exit() {
    use proptest::strategy::ValueTree;
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let strat = prop::collection::vec(op(), 100..150);
    let mut total = Stats::default();
    for _ in 0..300 {
        let st = run(strat.new_tree(&mut runner).unwrap().current()).unwrap();
        total.delivered += st.delivered;
        total.returned += st.returned;
        total.orphaned += st.orphaned;
        total.timed_out += st.timed_out;
        total.too_big += st.too_big;
    }
    let t = total;
    assert!(t.delivered > 0 && t.returned > 0 && t.orphaned > 0 && t.timed_out > 0 && t.too_big > 0, "{t:?}");
}

#[test]
fn init_at_is_new() {
    let mut s = Sim::new();
    let (server, _) = s.pair(0, 1);
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert!(s.r.parked(0));
    // SAFETY: `s.r` is a valid, exclusive Router.
    unsafe { Router::init_at(&mut s.r) };
    assert!(!s.r.parked(0) && s.r.connections() == 0);
}

/// The bounce buffer's word forms of a request, a caller and an answer read back as they were written.
#[test]
fn words_round_trip() {
    let mv = Moved { kind: 2, object: 0x1234, rights: rights::WAIT | rights::TRANSFER };
    let rx = Rx { cap: 200, take: true, poll: true };
    for r in [
        Req::Send { id: 0x0305, len: 9, moved: mv, call: None },
        Req::Send { id: CONN_BIT | 0x105, len: 256, moved: Moved::NONE, call: Some(rx) },
        Req::Recv { id: 0x0102, rx: Rx { poll: false, ..rx } },
        Req::Reply { token: 0x0702, len: 0, moved: mv },
        Req::Connect { service: id::ECHO, badge: 77 },
    ] {
        assert_eq!(Req::from_words(r.to_words()), Some(r));
    }
    assert_eq!(Req::from_words([0; REQ_WORDS]), None, "a slot nobody wrote");
    assert_eq!(Req::from_words([5, 1 << 16, 0, 0, 0, 0, 0]), None);
    let who = Caller { pid: 0x301, caps: 3, badge: 5, tag: 9, services: 1 << 6, system: true };
    assert_eq!(Caller::from_words(who.to_words()), who);
    let out = Out { len: 4, badge: 1, pid: 2, reply: 3, flags: 4, caps: 5 };
    for a in [
        Answer { a0: err::E2BIG, out: Some(out), give: mv, returned: true, copy: false },
        Answer { a0: 0, out: None, give: Moved::NONE, returned: false, copy: true },
        Answer::err(0x4000_0105),
    ] {
        assert_eq!(Answer::from_words(a.to_words()), a);
    }
}

/// A timeout of 0 never waits for a peer, and a cancel for an earlier call never hits a later one.
#[test]
fn polls_and_stale_cancels() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    let c = Call { ep: Some(s.obj(0, server)), recv_cap: 8, desc: 0x300, poll: true, ..Call::default() };
    s.syscall(0, CallKind::Recv, c, &[]).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(err::ETIMEDOUT));
    // a cancel for receive 1, delivered only after receive 1 was answered and receive 2 was made, leaves 2 alone
    s.recv_on(0, server, 8).unwrap();
    s.c.want_cancel(0);
    let (p, tag, why) = s.c.next_cancel().unwrap();
    s.c.sent(p);
    s.send_on(1, client, b"x", (0, 0)).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(0));
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    s.r.cancel(p, tag, why, &mut s.svc, &mut s.wire);
    s.settle();
    assert!(s.c.busy(0), "the second receive still waits");
    s.timeout(0);
    s.settle();
    assert_eq!(s.a0(0), Some(err::ETIMEDOUT));
}

/// The router checks the grant's services mask itself (not only the client hart): no bit is EPERM, whatever exists;
/// a bit for an absent service is ENOENT; a builtin grant's empty mask cannot reach ECHO; a stage's grant can.
#[test]
fn connect_checks_the_services_mask() {
    let mut s = Sim::new();
    s.services = [0, 1 << id::ECHO, 1 << 7 | 1 << id::FS, 0];
    s.connect(0, id::ECHO, None).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(err::EPERM), "builtin: empty mask");
    s.connect(3, 31, None).unwrap();
    s.settle();
    assert_eq!(s.a0(3), Some(err::EPERM), "no bit: EPERM, so nothing leaks about what exists");
    s.connect(2, 7, None).unwrap();
    s.settle();
    assert_eq!(s.a0(2), Some(err::ENOENT), "a bit for a service that does not exist");
    s.connect(2, id::FS, None).unwrap();
    s.settle();
    assert_eq!(s.a0(2), Some(err::ENOENT), "fs is not served here yet");
    s.connect(1, id::ECHO, None).unwrap();
    s.settle();
    assert!(s.a0(1).is_some_and(|c| c > 0), "a stage's grant with the bit reaches it");
    assert_eq!(s.o.live().2, 1, "the refused connects left nothing behind");
}

/// A place whose process ended and that takes a new one: the late answer of the old call and the old Ended notice
/// never reach the new process (`in_flight` routes answers; the place is busy until both were handled).
#[test]
fn a_reused_place_gets_nothing_of_the_old_one() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    s.call_on(1, client, b"old", 8, (0, 0)).unwrap();
    s.router_step();
    s.c.orphan(1);
    s.o.release_proc(1, &mut s.h);
    assert!(s.c.busy(1) && s.c.in_flight(1), "not reusable: a call in flight");
    s.notices();
    s.settle();
    assert!(!s.c.busy(1) && !s.c.in_flight(1));
    // reuse: a new process in place 1, idle; the server's receive gets nothing from the old one
    s.alive[1] = true;
    s.h.set_limit(1, PER_APP);
    let c = Call { ep: Some(s.obj(0, server)), recv_cap: 8, desc: 0x300, poll: true, ..Call::default() };
    s.syscall(0, CallKind::Recv, c, &[]).unwrap();
    s.settle();
    assert_eq!(s.a0(0), Some(err::ETIMEDOUT), "the dead client's call was withdrawn, not delivered later");
    assert!(!s.c.in_flight(1), "no answer was routed to the new process");
}

/// Invariant: exactly one answer per request, whatever the interleaving (the property's closing check, here over a
/// fixed set of 100 sequences so it is a named test of its own).
#[test]
fn invariant_exactly_one_answer_per_request() {
    use proptest::strategy::ValueTree;
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let strat = prop::collection::vec(op(), 50..150);
    for _ in 0..100 {
        run(strat.new_tree(&mut runner).unwrap().current()).unwrap();
    }
}

/// Invariant: a receive reserves its handle slot at the call, so committing a received handle never fails; without a
/// free slot it still takes messages without a handle.
#[test]
fn invariant_receive_slot_reserved_at_the_call() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    let before = s.h.count(0);
    s.recv_on(0, server, 8).unwrap();
    assert_eq!(s.h.count(0), before + 1, "the slot is held from the call on");
    let n = s.o.notify_create(1, &mut s.h);
    s.send_on(1, client, b"h", (n as u32, WAIT)).unwrap();
    s.settle();
    assert_eq!(s.h.count(0), before + 1, "and the handle went into it");
    // full table: a message without a handle still comes, the slot is not needed
    s.h.set_limit(0, s.h.count(0));
    s.recv_on(0, server, 8).unwrap();
    s.send_on(1, client, b"x", (0, 0)).unwrap();
    s.settle();
    assert_eq!((s.a0(0), &s.rx[0][..]), (Some(0), &b"x"[..]));
}

/// Invariant: handles stay in their hart's tables. A moved handle is in no table while it travels (only in its call's
/// lent record), then in exactly one: the receiver's when delivered, the sender's when refused.
#[test]
fn invariant_a_moved_handle_is_in_one_table() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    let n = s.o.notify_create(1, &mut s.h);
    let object = s.obj(1, n).object;
    let holders = |s: &Sim| {
        (0..P).map(|p| s.h.entries(p).filter(|o| o.kind == Kind::Notify && o.object == object).count()).sum::<usize>()
    };
    s.send_on(1, client, b"h", (n as u32, WAIT)).unwrap();
    s.settle();
    assert_eq!((holders(&s), s.c.lent(1).map(|o| o.object)), (0, Some(object)), "travelling: in no table");
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(holders(&s), 1);
    assert_eq!(s.h.entries(0).filter(|o| o.kind == Kind::Notify).count(), 1, "the receiver's");
    s.refs_add_up().unwrap();
}

/// A service that gives a handle of its own (`OWN`) with every reply and records what came back to it.
#[derive(Default)]
struct Giver {
    rejected: std::vec::Vec<Moved>,
}
const OWN: Moved = Moved { kind: Kind::Notify as u8, object: 9, rights: WAIT };
impl Services for Giver {
    fn exists(&self, s: u16) -> bool {
        s == id::ECHO
    }
    fn call(&mut self, _: u16, _: &ConnInfo, _: &mut [u8; MSG_MAX], len: usize, _: Moved, _: bool) -> SvcOut {
        SvcOut::Reply { len: len as u32, give: OWN }
    }
    fn cancel(&mut self, _: u16, _: usize) -> Moved {
        Moved::NONE
    }
    fn closed(&mut self, _: u16, _: &ConnInfo) {}
    fn rejected(&mut self, _: u16, give: Moved) {
        self.rejected.push(give);
    }
    fn poll(&mut self, _: &mut dyn FnMut(u16, SvcEvent)) {}
}

/// #632/#626: a handle of the service's own that the caller cannot take (a SEND, a reply too long, no free slot) goes
/// back to the service (`Services::rejected`), never into the caller's lent slot; the caller's own handle goes back
/// to the caller.
#[test]
fn a_service_handle_the_caller_cannot_take_is_rejected() {
    let mut r: Router<P> = Router::new();
    let mut svc = Giver::default();
    let mut w = Wire::new();
    let who = Caller { pid: 0x101, services: 1 << id::ECHO, ..Caller::default() };
    r.request(1, who, Req::Connect { service: id::ECHO, badge: 1 }, &mut svc, &mut w);
    let Some(ToClient::Answer(_, a)) = w.back.pop_front() else { panic!("no answer") };
    let conn = a.a0 as u32;
    let mine = Moved { kind: Kind::Notify as u8, object: 3, rights: WAIT };
    let cases = [
        (None, 0),                                                     // a SEND
        (Some(Rx { cap: 2, take: true, poll: false }), err::E2BIG),    // too long
        (Some(Rx { cap: 64, take: false, poll: false }), err::EMFILE), // no slot
    ];
    for (call, want) in cases {
        r.request(1, who, Req::Send { id: conn, len: 8, moved: mine, call }, &mut svc, &mut w);
        let Some(ToClient::Answer(_, a)) = w.back.pop_front() else { panic!("no answer") };
        assert_eq!(a.a0, want);
        assert!(!a.returned && !a.give.is_some(), "the service kept the caller's handle; nothing into its lent slot");
    }
    assert_eq!(svc.rejected, [OWN; 3], "each refused service handle went back to the service");
    // and one the caller can take is delivered
    r.request(
        1,
        who,
        Req::Send { id: conn, len: 8, moved: Moved::NONE, call: Some(Rx { cap: 64, take: true, poll: false }) },
        &mut svc,
        &mut w,
    );
    let Some(ToClient::Answer(_, a)) = w.back.pop_front() else { panic!("no answer") };
    assert_eq!((a.a0, a.give, a.returned), (0, OWN, false));
    assert_eq!(svc.rejected.len(), 3);
}

/// A service that holds every call and answers it later with a handle of its own (`OWN`).
#[derive(Default)]
struct Holder {
    rejected: std::vec::Vec<Moved>,
    /// (service, place) of each reply the next poll emits, each with `OWN`.
    replies: std::vec::Vec<(u16, usize)>,
    /// What `cancel` hands back as the caller's own handle.
    cancel_gives: Moved,
    /// Connections the router told this service were closed.
    closed: std::vec::Vec<u8>,
}
impl Services for Holder {
    fn exists(&self, s: u16) -> bool {
        s == id::ECHO || s == id::FS
    }
    fn call(&mut self, _: u16, _: &ConnInfo, _: &mut [u8; MSG_MAX], _: usize, _: Moved, _: bool) -> SvcOut {
        SvcOut::Hold
    }
    fn cancel(&mut self, _: u16, _: usize) -> Moved {
        self.cancel_gives
    }
    fn closed(&mut self, _: u16, c: &ConnInfo) {
        self.closed.push(c.conn);
    }
    fn rejected(&mut self, _: u16, give: Moved) {
        self.rejected.push(give);
    }
    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
        for (s, p) in self.replies.drain(..) {
            each(s, SvcEvent::Reply { p, len: 0, give: OWN });
        }
    }
}

/// #753 L6: a held call is cancelled, then the service answers it with a handle of its own: the router no longer
/// holds the call, so the handle goes back to the service instead of being dropped. Every place may have one.
#[test]
fn a_reply_to_a_cancelled_call_returns_the_service_handle() {
    let mut r: Router<P> = Router::new();
    let mut svc = Holder::default();
    let mut w = Wire::new();
    let who = Caller { pid: 0x101, services: 1 << id::ECHO, ..Caller::default() };
    r.request(1, who, Req::Connect { service: id::ECHO, badge: 1 }, &mut svc, &mut w);
    let Some(ToClient::Answer(_, a)) = w.back.pop_front() else { panic!("no answer") };
    let conn = a.a0 as u32;
    let call = Some(Rx { cap: 64, take: true, poll: false });
    r.request(1, who, Req::Send { id: conn, len: 1, moved: Moved::NONE, call }, &mut svc, &mut w);
    let tag = r.waits[1].tag;
    r.cancel(1, tag, err::ETIMEDOUT, &mut svc, &mut w);
    svc.replies.push((id::ECHO, 1));
    r.poll(&mut svc, &mut w);
    assert_eq!(svc.rejected, [OWN], "the cancelled call's reply handle went back to the service");
    // a reply to a place that never held a call is the same
    svc.replies.push((id::ECHO, P - 1));
    r.poll(&mut svc, &mut w);
    assert_eq!(svc.rejected, [OWN; 2]);
}

/// #753 L2: only the service that holds a call may answer it. Another service's answer to place `p` is refused
/// (its handle goes back to it) and the call stays held. #753 L1: after a cancel, a late reply naming the handle
/// that cancel returned to the caller is not routed back to the service as its own.
#[test]
fn only_the_holding_service_answers_a_call() {
    let mut r: Router<P> = Router::new();
    let mut svc = Holder::default();
    let mut w = Wire::new();
    let who = Caller { pid: 0x101, services: 1 << id::ECHO | 1 << id::FS, ..Caller::default() };
    let connect = |service, r: &mut Router<P>, svc: &mut Holder, w: &mut Wire| {
        r.request(1, who, Req::Connect { service, badge: 1 }, svc, w);
        let Some(ToClient::Answer(_, a)) = w.back.pop_front() else { panic!("no answer") };
        a.a0 as u32
    };
    let echo = connect(id::ECHO, &mut r, &mut svc, &mut w);
    let _fs = connect(id::FS, &mut r, &mut svc, &mut w);
    let call = Some(Rx { cap: 64, take: true, poll: false });
    r.request(1, who, Req::Send { id: echo, len: 1, moved: Moved::NONE, call }, &mut svc, &mut w);
    svc.replies.push((id::FS, 1));
    r.poll(&mut svc, &mut w);
    assert_eq!(svc.rejected, [OWN], "the other service's handle went back to it");
    assert!(r.parked(1) && w.back.is_empty(), "the call is still held, unanswered");
    svc.replies.push((id::ECHO, 1));
    r.poll(&mut svc, &mut w);
    assert!(!r.parked(1), "the holder's answer lands");
    // L1: the caller's own handle came back with the cancel; the late reply that names it is dropped quietly
    svc.rejected.clear();
    svc.cancel_gives = OWN; // the late reply names the same handle (a service that echoes it)
    r.request(1, who, Req::Send { id: echo, len: 1, moved: OWN, call }, &mut svc, &mut w);
    let tag = r.waits[1].tag;
    r.cancel(1, tag, err::ETIMEDOUT, &mut svc, &mut w);
    svc.replies.push((id::ECHO, 1));
    r.poll(&mut svc, &mut w);
    assert!(svc.rejected.is_empty(), "the caller's own handle is not the service's");
}

/// #753 L3: more refused handles than places is a router bug; debug builds stop on it.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "more rejected service handles")]
fn too_many_rejected_handles_stop_a_debug_build() {
    let mut r: Router<P> = Router::new();
    let mut svc = Holder::default();
    let mut w = Wire::new();
    svc.replies = (0..=P).map(|_| (id::ECHO, 0)).collect();
    r.poll(&mut svc, &mut w);
}

/// rev-625b M1: the queue to the client hart refuses the receiver's answer of a delivery that moves a handle; the
/// sender's answer must not overtake it, or the client would drop the handle's last reference (the sender's
/// original) before the receiver took its own, freeing the object in between. In order, the references never reach 0.
#[test]
fn a_refused_answer_is_never_overtaken() {
    let mut s = Sim::new();
    let (server, client) = s.pair(0, 1);
    let n = s.o.notify_create(1, &mut s.h);
    let object = s.obj(1, n).object;
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    s.wire.refuse = 2; // the receiver's answer, the first of the delivery, refused twice: when given and when the
                       // sender's answer comes and tries to flush it first
    s.send_on(1, client, b"h", (n as u32, WAIT)).unwrap();
    while s.router_step() {}
    assert_eq!(s.wire.back.len(), 0, "the sender's answer waits behind the refused one");
    loop {
        s.wire.flush();
        if !s.client_step() {
            break;
        }
        assert!(s.o.refs(Kind::Notify, object) >= 1, "the moved notification was freed in between");
    }
    assert_eq!((s.a0(0), s.a0(1)), (Some(0), Some(0)));
    assert_eq!(s.o.refs(Kind::Notify, object), 1, "one reference: the receiver's handle");
    s.refs_add_up().unwrap();
}

#[test]
fn unused_imports_stay_honest() {
    let _ = (RECV, SIGNAL, Moved::NONE, Rx::default());
}

mod peers;

/// #766 EP_BIND: a bound endpoint raises its notification bit when a message waits and nobody receives, once until
/// the next receive (the same coalescing as a connection), and raises it at the bind (a message may be queued).
#[test]
fn a_bound_endpoint_signals_once_per_receive() {
    let mut s = Sim::new();
    let (server, c1) = s.pair(0, 1);
    let d = s.o.dup(1, s.obj(1, c1), SEND, &mut s.h);
    let c2 = s.give(1, d, 2);
    let n = s.o.notify_create(0, &mut s.h);
    let (no, eo) = (s.obj(0, n), s.obj(0, server));
    let bits = |s: &mut Sim| s.o.event_wait(0, no, lichen_abi::calls::TIMEOUT_POLL, 0);
    assert_eq!(s.o.ep_bind(eo, Some((no, 3)), &mut s.m), 0);
    s.settle_notices();
    assert_eq!(bits(&mut s), crate::objects::Step::Done(1 << 3), "raised at the bind");
    s.send_on(1, c1, b"one", (0, 0)).unwrap();
    s.settle();
    assert_eq!(bits(&mut s), crate::objects::Step::Done(1 << 3), "a message waits with no receiver");
    s.send_on(2, c2, b"two", (0, 0)).unwrap();
    s.settle();
    assert_eq!(bits(&mut s), crate::objects::Step::Done(err::ETIMEDOUT), "no second signal before the next receive");
    // the receive takes the oldest; the other still waits, so the bit comes again
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(&s.rx[0], b"one");
    assert_eq!(bits(&mut s), crate::objects::Step::Done(1 << 3));
    s.recv_on(0, server, 8).unwrap();
    s.settle();
    assert_eq!(&s.rx[0], b"two");
    assert_eq!(bits(&mut s), crate::objects::Step::Done(err::ETIMEDOUT), "nothing left, nothing signalled");
    // a receiver already waiting takes the message without a signal
    s.recv_on(0, server, 8).unwrap();
    s.send_on(1, c1, b"three", (0, 0)).unwrap();
    s.settle();
    assert_eq!(bits(&mut s), crate::objects::Step::Done(err::ETIMEDOUT));
}

/// #766 EP_BIND: an unbound endpoint's signal goes nowhere, a bind replaces the old one, closing the endpoint ends it.
#[test]
fn ep_bind_rebinds_unbinds_and_dies_with_the_endpoint() {
    let mut s = Sim::new();
    let (server, c1) = s.pair(0, 1);
    let n = s.o.notify_create(0, &mut s.h);
    let (no, eo) = (s.obj(0, n), s.obj(0, server));
    s.send_on(1, c1, b"x", (0, 0)).unwrap();
    s.settle();
    assert_eq!(
        s.o.event_wait(0, no, lichen_abi::calls::TIMEOUT_POLL, 0),
        crate::objects::Step::Done(err::ETIMEDOUT),
        "unbound"
    );
    assert_eq!(s.o.ep_bind(eo, Some((no, 2)), &mut s.m), 0);
    assert_eq!(s.o.ep_bind(eo, Some((no, 5)), &mut s.m), 0, "a rebind replaces");
    assert_eq!(s.o.refs(Kind::Notify, no.object), 2, "handle and one bind, not two");
    assert_eq!(s.o.ep_bind(eo, None, &mut s.m), 0);
    assert_eq!(s.o.refs(Kind::Notify, no.object), 1);
    assert_eq!(s.o.ep_bind(eo, Some((no, 5)), &mut s.m), 0);
    let other = s.o.ep_create(0, &mut s.h);
    assert_eq!(s.o.ep_bind(s.obj(0, other), Some((no, 5)), &mut s.m), err::EBUSY, "one bit, one source");
    s.o.close(0, server as usize, &mut s.h);
    // rev-766 M1: the last RECV handle ends the bind, though a sender's handle keeps the entry
    assert_eq!(s.o.refs(Kind::Notify, no.object), 1, "the bind goes with the last receiver, not the last sender");
    let again = s.o.ep_create(0, &mut s.h);
    assert_eq!(s.o.ep_bind(s.obj(0, again), Some((no, 5)), &mut s.m), 0, "the bit is free again");
}

/// #766 gap 2: when a service ends, its connections are dead: held calls answer EPIPE with the handle back, the
/// client's bound bit is signalled, and its next call answers EPIPE; closing the dead connection does not tell the
/// service (it is gone).
#[test]
fn a_service_that_ends_signals_its_clients_and_answers_epipe() {
    let mut r: Router<P> = Router::new();
    let mut svc = Holder::default();
    let mut w = Wire::new();
    let who = Caller { pid: 0x101, services: 1 << id::ECHO | 1 << id::FS, ..Caller::default() };
    let conn = |service, r: &mut Router<P>, svc: &mut Holder, w: &mut Wire| {
        r.request(1, who, Req::Connect { service, badge: 1 }, svc, w);
        let Some(ToClient::Answer(_, a)) = w.back.pop_front() else { panic!("no answer") };
        a.a0 as u32
    };
    let (echo, fs) = (conn(id::ECHO, &mut r, &mut svc, &mut w), conn(id::FS, &mut r, &mut svc, &mut w));
    let call = Some(Rx { cap: 64, take: true, poll: false });
    let mine = Moved { kind: Kind::Notify as u8, object: 3, rights: WAIT };
    r.request(1, who, Req::Send { id: echo, len: 1, moved: mine, call }, &mut svc, &mut w);
    assert!(r.parked(1));
    svc.cancel_gives = mine;
    r.service_ended(id::ECHO, &mut svc, &mut w);
    let Some(ToClient::Answer(1, a)) = w.back.pop_front() else { panic!("the held call is answered") };
    assert_eq!((a.a0, a.give, a.returned), (err::EPIPE, mine, true));
    let sigs: Vec<u32> =
        w.back.iter().filter_map(|m| if let ToClient::Signal(c) = m { Some(*c) } else { None }).collect();
    assert_eq!(sigs, [echo], "only the ended service's connection, its client's bit");
    w.back.clear();
    r.request(1, who, Req::Send { id: echo, len: 1, moved: mine, call }, &mut svc, &mut w);
    let Some(ToClient::Answer(1, a)) = w.back.pop_front() else { panic!("no answer") };
    assert_eq!((a.a0, a.give, a.returned), (err::EPIPE, mine, true), "the next call, handle back");
    // the other service is untouched, and a dead connection closes without a word to the service
    r.request(1, who, Req::Send { id: fs, len: 1, moved: Moved::NONE, call }, &mut svc, &mut w);
    assert!(r.parked(1), "held by the live service");
    r.disconnect(echo, &mut svc, &mut w);
    assert!(svc.closed.is_empty());
}

/// rev-766 L2: an endpoint the client hart has not said is bound never signals; hearing of the bind signals what
/// already waits (the message came before the notice), and an unbind stops it.
#[test]
fn only_a_bound_endpoint_signals() {
    let mut r: Router<P> = Router::new();
    let mut svc = NoServices;
    let mut w = Wire::new();
    let who = Caller { pid: 0x101, ..Caller::default() };
    let id = 0x105;
    let signals = |w: &Wire| w.back.iter().filter(|m| matches!(m, ToClient::Signal(_))).count();
    r.request(1, who, Req::Send { id, len: 1, moved: Moved::NONE, call: None }, &mut svc, &mut w);
    assert_eq!(signals(&w), 0, "unbound: no signal, no mail");
    r.ep_bound(id, true, &mut w);
    assert_eq!(signals(&w), 1, "the bind finds the waiting message");
    r.ep_bound(id, false, &mut w);
    r.ep_bound(id, true, &mut w);
    assert_eq!(signals(&w), 2, "a fresh bind signals what still waits");
    r.ep_bound(id, false, &mut w);
    r.request(2, who, Req::Send { id, len: 1, moved: Moved::NONE, call: None }, &mut svc, &mut w);
    assert_eq!(signals(&w), 2, "unbound again");
}

/// rev-766 L5: a peer that ends with nobody receiving leaves a notice; a bound endpoint signals it, and the
/// receive that follows gets PEER_CLOSED.
#[test]
fn a_peer_that_ends_signals_a_bound_endpoint() {
    let mut r: Router<P> = Router::new();
    let mut svc = NoServices;
    let mut w = Wire::new();
    let who = Caller { pid: 0x101, badge: 7, ..Caller::default() };
    let id = 0x105;
    let rx = Rx { cap: 64, take: true, poll: false };
    r.ep_bound(id, true, &mut w);
    r.request(0, Caller::default(), Req::Recv { id, rx }, &mut svc, &mut w);
    r.request(1, who, Req::Send { id, len: 0, moved: Moved::NONE, call: None }, &mut svc, &mut w);
    w.back.clear();
    r.ended(1, &mut svc, &mut w);
    let sigs: Vec<u32> =
        w.back.iter().filter_map(|m| if let ToClient::Signal(c) = m { Some(*c) } else { None }).collect();
    assert_eq!(sigs, [id], "no receiver waits: the bound bit tells the server");
    w.back.clear();
    r.request(0, Caller::default(), Req::Recv { id, rx: Rx { poll: true, ..rx } }, &mut svc, &mut w);
    let Some(ToClient::Answer(0, a)) = w.back.pop_front() else { panic!("no answer") };
    assert_eq!(a.out.map(|o| o.flags), Some(recv::PEER_CLOSED));
}

// ---- #634 increment 2a: kernel-bound services and the origin flag ----

fn answers(w: &mut Wire) -> Vec<(usize, Answer)> {
    w.back
        .drain(..)
        .filter_map(|m| match m {
            ToClient::Answer(p, a) => Some((p, a)),
            ToClient::Signal(_) => None,
        })
        .collect()
}

/// A router with `FS` bound to endpoint `EP` of the process (pid 0x100) at place 0, as the kernel does when it starts
/// the role's process; place 1 holds a client whose grant names FS.
const EP: u32 = 0x0102;
fn bound_world() -> (Router<P>, Wire) {
    let mut r: Router<P> = Router::new();
    assert!(r.bind_service(id::FS, EP, 0, 0x100));
    (r, Wire::new())
}
fn client(system: bool) -> Caller {
    Caller { pid: 0x201, caps: 0, badge: 7, services: 1 << id::FS, system, ..Caller::default() }
}
fn connect_fs(r: &mut Router<P>, w: &mut Wire, who: Caller) -> u32 {
    r.request(1, who, Req::Connect { service: id::FS, badge: 7 }, &mut NoServices, w);
    let a = answers(w).pop().expect("answered").1;
    assert!(a.a0 as u32 & CONN_BIT != 0, "connected: {}", a.a0);
    a.a0 as u32
}
const CALL: Option<Rx> = Some(Rx { cap: 64, take: false, poll: false });
const RX: Rx = Rx { cap: 64, take: false, poll: false };

/// ADR-001 5.1: SVC_CONNECT on a bound id reaches the kernel-made endpoint, with the existing queueing.
#[test]
fn a_connect_to_a_bound_id_reaches_the_endpoint_queued_and_delivered() {
    let (mut r, mut w) = bound_world();
    let conn = connect_fs(&mut r, &mut w, client(false));
    // the call comes before the server receives: it waits in the endpoint's queue
    w.bounce[1][..3].copy_from_slice(b"hey");
    r.request(
        1,
        client(false),
        Req::Send { id: conn, len: 3, moved: Moved::NONE, call: CALL },
        &mut NoServices,
        &mut w,
    );
    assert!(answers(&mut w).is_empty() && r.parked(1));
    r.request(0, Caller { pid: 0x100, ..Caller::default() }, Req::Recv { id: EP, rx: RX }, &mut NoServices, &mut w);
    let (p, a) = answers(&mut w).pop().expect("the receive is answered");
    let o = a.out.expect("a message");
    assert_eq!((p, a.a0, o.len, o.badge, o.pid), (0, 0, 3, 7, 0x201));
    assert_eq!(&w.bounce[0][..3], b"hey");
    assert_ne!(o.reply, 0, "a CALL carries its reply token");
    assert_eq!(o.flags & recv::SYSTEM, 0, "not a system caller");
    // the server's reply answers the client
    w.bounce[0][..2].copy_from_slice(b"ok");
    r.request(0, Caller::default(), Req::Reply { token: o.reply, len: 2, moved: Moved::NONE }, &mut NoServices, &mut w);
    let got = answers(&mut w);
    assert!(got.iter().any(|(p, a)| *p == 1 && a.a0 == 0 && a.out.is_some_and(|o| o.len == 2)));
    assert_eq!(&w.bounce[1][..2], b"ok");
}

/// ADR-001 5.1 and invariant 6: no request, notice or syscall binds a service id, so an app endpoint, however it is
/// served, never answers SVC_CONNECT(FS): the id is absent (ENOENT) until the kernel binds it.
#[test]
fn an_app_endpoint_never_answers_a_service_connect() {
    let mut r: Router<P> = Router::new();
    let mut w = Wire::new();
    // an app serves endpoint EP at place 2 and waits
    r.request(2, Caller { pid: 0x300, ..Caller::default() }, Req::Recv { id: EP, rx: RX }, &mut NoServices, &mut w);
    r.request(1, client(false), Req::Connect { service: id::FS, badge: 7 }, &mut NoServices, &mut w);
    let (p, a) = answers(&mut w).pop().unwrap();
    assert_eq!((p, a.a0), (1, err::ENOENT), "the id is unbound: no endpoint is consulted");
    assert!(r.parked(2), "the app's receive saw nothing");
    // a caller without the grant bit is refused before anything is looked up
    let nobody = Caller { services: 0, ..client(false) };
    r.request(1, nobody, Req::Connect { service: id::FS, badge: 7 }, &mut NoServices, &mut w);
    assert_eq!(answers(&mut w).pop().unwrap().1.a0, err::EPERM);
    // only the kernel's own call binds, once per id, with an endpoint and a place of the router
    assert!(!r.bind_service(id::FS, 0, 0, 0x100), "no endpoint");
    assert!(!r.bind_service(32, EP, 0, 0x100), "no such service id");
    assert!(!r.bind_service(id::FS, EP, P, 0x100), "no such place");
    assert!(r.bind_service(id::FS, EP, 0, 0x100));
    assert!(!r.bind_service(id::FS, 0x0103, 2, 0x300), "an id already bound is never taken over");
    assert_eq!(r.bound_to(id::FS), Some((0, 0x100)));
}

/// The origin flag (ADR-001 5.1, invariant 2): `recv::SYSTEM` rides on a message exactly when the caller's grant says
/// `Origin::System`, whatever place the process runs at or name it carries.
#[test]
fn the_system_flag_follows_the_grant() {
    let (mut r, mut w) = bound_world();
    for system in [true, false] {
        let who = client(system);
        let conn = connect_fs(&mut r, &mut w, who);
        r.request(0, Caller::default(), Req::Recv { id: EP, rx: RX }, &mut NoServices, &mut w);
        r.request(1, who, Req::Send { id: conn, len: 0, moved: Moved::NONE, call: None }, &mut NoServices, &mut w);
        let o = answers(&mut w).into_iter().find_map(|(p, a)| (p == 0).then_some(a.out?)).expect("delivered");
        assert_eq!(o.flags & recv::SYSTEM != 0, system);
        r.disconnect(conn, &mut NoServices, &mut w);
    }
}

/// The flag comes from the kernel's grant for the process: an SD app that copies a system app's name and manifest
/// still has `Origin::Sd`, the SD ceiling, and no flag (ADR-001 invariant 2).
#[test]
fn a_copied_manifest_from_sd_never_attests_system() {
    use crate::grant::Grant;
    use lichen_abi::manifest::{cap, Manifest, Origin};
    let m = Manifest {
        abi: lichen_abi::ABI_VERSION,
        caps: cap::ALL,
        services: 1 << id::FS,
        heap_max: 1 << 16,
        shm_max: 0,
        handles: 4,
        cpu_permille: 100,
        name: "fs",
        version: "1",
    };
    let s = Sim::new();
    let sd = s.c.caller(1, 0x201, &Grant::of(&m, Origin::Sd), None);
    let sys = s.c.caller(1, 0x201, &Grant::of(&m, Origin::System), None);
    assert!(!sd.system && sys.system);
    assert_eq!(sd.caps & !cap::SD_CEILING, 0, "the SD ceiling holds with the copied manifest");
}

/// PEER_CLOSED reaches a kernel-bound server like any app endpoint's: the client's end shows up in its next receive.
#[test]
fn a_bound_server_hears_of_a_client_that_ended() {
    let (mut r, mut w) = bound_world();
    let conn = connect_fs(&mut r, &mut w, client(true));
    r.request(0, Caller::default(), Req::Recv { id: EP, rx: RX }, &mut NoServices, &mut w);
    r.request(1, client(true), Req::Send { id: conn, len: 0, moved: Moved::NONE, call: None }, &mut NoServices, &mut w);
    answers(&mut w);
    r.ended(1, &mut NoServices, &mut w);
    r.request(0, Caller::default(), Req::Recv { id: EP, rx: RX }, &mut NoServices, &mut w);
    let o = answers(&mut w).into_iter().find_map(|(p, a)| (p == 0).then_some(a.out?)).expect("a notice");
    assert_eq!((o.flags & recv::PEER_CLOSED, o.badge, o.pid), (recv::PEER_CLOSED, 7, 0x201));
}

/// The bound process ends: its queued callers get EPIPE, its connections are dead, the id is absent until the kernel
/// binds the next process (a new generation), and the old connection never reaches it.
#[test]
fn a_bound_service_ends_with_its_process_and_rebinds() {
    let (mut r, mut w) = bound_world();
    let conn = connect_fs(&mut r, &mut w, client(true));
    r.request(1, client(true), Req::Send { id: conn, len: 0, moved: Moved::NONE, call: CALL }, &mut NoServices, &mut w);
    assert!(r.parked(1));
    r.ended(0, &mut NoServices, &mut w);
    assert_eq!(answers(&mut w).into_iter().find(|(p, _)| *p == 1).map(|(_, a)| a.a0), Some(err::EPIPE));
    assert_eq!(r.bound_to(id::FS), None);
    r.request(1, client(true), Req::Send { id: conn, len: 0, moved: Moved::NONE, call: CALL }, &mut NoServices, &mut w);
    assert_eq!(answers(&mut w).pop().unwrap().1.a0, err::EPIPE, "the old connection is dead");
    r.request(1, client(true), Req::Connect { service: id::FS, badge: 8 }, &mut NoServices, &mut w);
    assert_eq!(answers(&mut w).pop().unwrap().1.a0, err::ENOENT);
    // the kernel starts the next process with a fresh endpoint (generation 2)
    assert!(r.bind_service(id::FS, 0x0202, 0, 0x200));
    r.disconnect(conn, &mut NoServices, &mut w);
    let conn = connect_fs(&mut r, &mut w, client(true));
    r.request(0, Caller::default(), Req::Recv { id: 0x0202, rx: RX }, &mut NoServices, &mut w);
    r.request(1, client(true), Req::Send { id: conn, len: 0, moved: Moved::NONE, call: None }, &mut NoServices, &mut w);
    assert!(answers(&mut w).iter().any(|(p, a)| *p == 0 && a.out.is_some()), "the new generation is served");
}

/// rev-634i2 L1: the bound endpoint closes while its process lives (its last receive handle goes) and its index is
/// reused: the binding is gone, so a connect is ENOENT and an old connection EPIPE, never a call parked for good.
#[test]
fn a_bound_endpoint_that_closes_unbinds_its_service() {
    let (mut r, mut w) = bound_world();
    let conn = connect_fs(&mut r, &mut w, client(true));
    r.ep_closed(EP, &mut w);
    assert_eq!(r.bound_to(id::FS), None);
    // the index is reused by another endpoint (generation 2) that closes too: it overwrites the closed mark
    r.ep_closed(0x0202, &mut w);
    r.request(1, client(true), Req::Connect { service: id::FS, badge: 8 }, &mut NoServices, &mut w);
    assert_eq!(answers(&mut w).pop().unwrap().1.a0, err::ENOENT);
    r.request(1, client(true), Req::Send { id: conn, len: 0, moved: Moved::NONE, call: CALL }, &mut NoServices, &mut w);
    assert_eq!(answers(&mut w).pop().unwrap().1.a0, err::EPIPE);
    assert!(!r.parked(1));
}

/// rev-634i2 L5: a live client closing its connection to a bound server is a PEER_CLOSED for that server (fs frees the
/// connection's state), once, and only for a client the server heard from; another live connection of the same client
/// and badge keeps the peer open.
#[test]
fn a_client_closing_a_bound_connection_gives_the_server_peer_closed() {
    let (mut r, mut w) = bound_world();
    let (a, b) = (connect_fs(&mut r, &mut w, client(false)), connect_fs(&mut r, &mut w, client(false)));
    r.request(1, client(false), Req::Send { id: a, len: 0, moved: Moved::NONE, call: None }, &mut NoServices, &mut w);
    r.request(0, Caller::default(), Req::Recv { id: EP, rx: RX }, &mut NoServices, &mut w);
    assert!(answers(&mut w).iter().any(|(p, x)| *p == 0 && x.out.is_some_and(|o| o.pid == 0x201)));
    // the same client and badge still holds `b`: closing `a` tells the server nothing
    r.disconnect(a, &mut NoServices, &mut w);
    r.request(0, Caller::default(), Req::Recv { id: EP, rx: RX }, &mut NoServices, &mut w);
    assert!(answers(&mut w).is_empty() && r.parked(0), "no notice while another connection lives");
    // the last one closes: the waiting receive gets the notice
    r.disconnect(b, &mut NoServices, &mut w);
    let o = answers(&mut w).into_iter().find_map(|(p, x)| (p == 0).then_some(x.out?)).expect("PEER_CLOSED");
    assert_eq!((o.flags & recv::PEER_CLOSED, o.badge, o.pid), (recv::PEER_CLOSED, 7, 0x201));
    // a client the server never heard from closes silently
    let c = connect_fs(&mut r, &mut w, client(false));
    r.request(0, Caller::default(), Req::Recv { id: EP, rx: RX }, &mut NoServices, &mut w);
    r.disconnect(c, &mut NoServices, &mut w);
    assert!(answers(&mut w).is_empty() && r.parked(0));
}

/// rev-634i2 L2: a start that fails after its service was bound unbinds it: a client's queued call gets EPIPE, a connect
/// is ENOENT again, and the next start binds anew. An unbound id is a no-op.
#[test]
fn a_failed_start_unbinds_its_service() {
    let (mut r, mut w) = bound_world();
    let conn = connect_fs(&mut r, &mut w, client(false));
    r.request(
        1,
        client(false),
        Req::Send { id: conn, len: 0, moved: Moved::NONE, call: CALL },
        &mut NoServices,
        &mut w,
    );
    assert!(r.parked(1), "queued at the endpoint of the process that never ran");
    assert!(r.unbind_service(id::FS, EP, &mut NoServices, &mut w));
    assert_eq!(answers(&mut w).into_iter().find(|(p, _)| *p == 1).map(|(_, a)| a.a0), Some(err::EPIPE));
    assert_eq!(r.bound_to(id::FS), None);
    r.request(1, client(false), Req::Connect { service: id::FS, badge: 7 }, &mut NoServices, &mut w);
    assert_eq!(answers(&mut w).pop().unwrap().1.a0, err::ENOENT);
    assert!(!r.unbind_service(id::FS, EP, &mut NoServices, &mut w), "nothing bound");
    assert!(r.bind_service(id::FS, 0x0202, 0, 0x200), "a later start binds anew");
    // a stale failure (the old endpoint) leaves the newer binding alone
    assert!(!r.unbind_service(id::FS, EP, &mut NoServices, &mut w));
    assert!(!r.unbind_service(id::FS, 0, &mut NoServices, &mut w));
    assert_eq!(r.bound_to(id::FS), Some((0, 0x200)));
    assert!(r.unbind_service(id::FS, 0x0202, &mut NoServices, &mut w));
}

/// rev-634i2 L5, the lost branch: a client the full peer ring never tracked closes: the server's next notice is
/// PEER_LOST alone, and a client it never heard from stays silent.
#[test]
fn closing_an_untracked_peer_reports_lost_notices() {
    use super::peers::{Peers, PEER_RING};
    let mut t = Peers::EMPTY;
    let id = 0x0102;
    for place in 0..PEER_RING {
        t.delivered(id, place, 0x100 + place as u32, 1);
    }
    t.delivered(id, 20, 0x300, 9); // the ring is full: untracked
    t.closed_by(id, 21, 9); // never sent: nothing
    assert!(!t.pending(id));
    t.closed_by(id, 20, 9);
    assert!(t.pending(id), "PEER_LOST");
    assert_eq!(t.take(id), Some((0, 0, false, true)));
    assert!(!t.pending(id), "read once");
    t.closed_by(id + 0x100, 3, 1); // another generation of the endpoint: ignored
    assert!(!t.pending(id));
    t.closed_by(id, 3, 1);
    assert_eq!(t.take(id), Some((1, 0x103, true, false)), "a tracked peer: its own notice");
}

/// An end that overtook its start reply, then the restart: the stale endpoint is replaced by the live one, and an
/// unbind naming the old endpoint leaves the new binding alone.
#[test]
fn a_restart_replaces_a_stale_binding_and_a_stale_unbind_is_a_no_op() {
    let (mut r, mut w) = bound_world();
    assert_eq!(r.bound_ep(id::FS), Some(EP));
    assert_eq!(r.bound_ep(id::ECHO), None);
    assert!(r.unbind_service(id::FS, EP, &mut NoServices, &mut w));
    assert!(r.bind_service(id::FS, 0x0202, 1, 0x200));
    assert!(!r.unbind_service(id::FS, EP, &mut NoServices, &mut w), "the old endpoint's unbind");
    assert_eq!(r.bound_ep(id::FS), Some(0x0202));
}

/// `bind_replacing`: a start's endpoint replaces a stale binding (its queued callers get EPIPE, old connections die), an
/// unbound id just binds, and binding the live endpoint again is refused.
#[test]
fn bind_replacing_swaps_a_stale_binding_and_ends_its_clients() {
    let (mut r, mut w) = bound_world();
    let conn = connect_fs(&mut r, &mut w, client(false));
    r.request(
        1,
        client(false),
        Req::Send { id: conn, len: 0, moved: Moved::NONE, call: CALL },
        &mut NoServices,
        &mut w,
    );
    assert!(r.parked(1), "queued at the old endpoint");
    assert!(r.bind_replacing(id::FS, 0x0202, 1, 0x200, &mut NoServices, &mut w));
    assert_eq!(answers(&mut w).into_iter().find(|(p, _)| *p == 1).map(|(_, a)| a.a0), Some(err::EPIPE));
    assert_eq!((r.bound_ep(id::FS), r.bound_to(id::FS)), (Some(0x0202), Some((1, 0x200))));
    r.request(
        1,
        client(false),
        Req::Send { id: conn, len: 0, moved: Moved::NONE, call: CALL },
        &mut NoServices,
        &mut w,
    );
    assert_eq!(answers(&mut w).pop().unwrap().1.a0, err::EPIPE, "the old connection is dead");
    assert!(!r.bind_replacing(id::FS, 0x0202, 1, 0x200, &mut NoServices, &mut w), "the live endpoint again");
    assert_eq!(r.bound_ep(id::FS), Some(0x0202));
    // an unbound id binds without ending anything
    assert!(r.bind_replacing(id::ECHO, 0x0303, 2, 0x300, &mut NoServices, &mut w));
    assert_eq!(r.bound_ep(id::ECHO), Some(0x0303));
}

const _: () = assert!(CONN_MAX >= 32, "a graphical radio app (six) beside the core apps and services must fit, #639");

/// The router's connection slots (#639): `CONN_MAX` are admitted, the next is ENOSPC, and a closed one comes back.
#[test]
fn the_last_connection_slot_is_admitted_and_the_next_is_refused() {
    let mut r: Router<P> = Router::new();
    let mut svc = Holder::default();
    let mut w = Wire::new();
    let who = Caller { pid: 0x101, services: 1 << id::ECHO, ..Caller::default() };
    let conn = |r: &mut Router<P>, svc: &mut Holder, w: &mut Wire, badge: u32| {
        r.request(1, who, Req::Connect { service: id::ECHO, badge }, svc, w);
        let Some(ToClient::Answer(_, a)) = w.back.pop_front() else { panic!("no answer") };
        a.a0
    };
    let ids: Vec<isize> = (0..CONN_MAX as u32).map(|b| conn(&mut r, &mut svc, &mut w, b + 1)).collect();
    assert!(ids.iter().all(|&i| i > 0), "all {CONN_MAX} are admitted: {ids:?}");
    assert_eq!(r.connections(), CONN_MAX);
    assert_eq!(conn(&mut r, &mut svc, &mut w, 99), err::ENOSPC, "connection {} is refused", CONN_MAX + 1);
    r.disconnect(ids[5] as u32, &mut svc, &mut w);
    assert!(conn(&mut r, &mut svc, &mut w, 100) > 0, "a closed slot comes back");
}

/// A process's connections go with it: when it is killed every slot it held is free again (nothing leaks).
#[test]
fn a_killed_process_frees_its_connection_slots() {
    let mut s = Sim::new();
    for _ in 0..6 {
        s.connect(1, id::ECHO, None).unwrap();
        s.settle();
    }
    assert_eq!(s.r.connections(), 6);
    s.kill(1);
    s.settle();
    assert_eq!(s.r.connections(), 0, "the six connections went with the process");
}
