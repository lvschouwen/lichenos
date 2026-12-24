//! Kernel objects behind handles (#625): notifications, timers and the client side of IPC endpoints and service
//! connections, one set of pools per hart, plus the wait record of every process of that hart. Pure logic: the
//! kernel (`kernel/src/objects.rs`, `kernel/src/ipc.rs`) passes the caller's place, its checked handle
//! (`syscall::gate`) and the time, and does what `Machine` asks. The contract is v3/docs/abi.md, "Kernel objects".
//!
//! - Every live handle is one reference on its object; the last one frees it (a timer then drops its reference on
//!   its notification). An endpoint also counts the handles holding RECV.
//! - IPC itself runs in the router on core 0 (`ipc`, #624 decision 7). An endpoint here is the hart's record of it:
//!   its references, its generation (the router's id is generation << 8 | index), and, for a service connection,
//!   the router's connection id and the notification bit the service signals. What the router must hear of (the
//!   last receiver gone, a connection's last handle gone) is owed as a `Notice` until the kernel delivered it; an
//!   endpoint entry is reused only after that.
//! - A blocked process has exactly one `Wait`, with an optional deadline in TIME_MONO microseconds (`expire`). A
//!   process waiting for the router (`Wait::Remote`) is woken by the router's answer; its deadline only asks for a
//!   cancel (`Machine::cancel`), the answer still comes from the router.
//! - A process that ends (`release_proc`) leaves nothing: its wait and its handles.
use crate::handles::{Handles, Obj};
use crate::shm::Shm;
use lichen_abi::calls::{NOTIFY_BITS, TIMEOUT_FOREVER, TIMEOUT_POLL};
use lichen_abi::err;
use lichen_abi::rights::{self, Kind};

/// Pool sizes per hart. A pool that is full answers ENOSPC.
pub const NOTIFY_MAX: usize = 32;
pub const TIMER_MAX: usize = 16;
/// App endpoints: the first entries of the endpoint table, the ones the router keeps notices and signals for.
pub const ENDPOINT_MAX: usize = 16;
/// Service connections: the rest of the table. An entry never changes from one to the other, so every generation an
/// endpoint entry goes through is an endpoint the router saw close, and its closed mark is always the previous one,
/// however often the generation wraps (#967).
///
/// The system's own need at most 25 (counted 2026-12-24: the services 10, Home 5, Settings 4 and the core app at the shared
/// place 6 at most) and get 32.
pub const CONN_MAX: usize = 48;
/// The endpoint table: endpoints, then connections.
pub const EP_MAX: usize = ENDPOINT_MAX + CONN_MAX;

/// What one process may hold of a pool, and what all apps from the card may hold of it together (#967): the rest is the
/// system's, so an app can always be started and a service always restarted. Past either: ENOSPC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quota {
    pub proc: usize,
    pub apps: usize,
}
/// An app has one notification (its hub); a core app too.
pub const NOTIFY_QUOTA: Quota = Quota { proc: 8, apps: 16 };
/// An app has one timer, or one per page.
pub const TIMER_QUOTA: Quota = Quota { proc: 6, apps: 10 };
/// Only the services have one each today, made by the kernel.
pub const ENDPOINT_QUOTA: Quota = Quota { proc: 4, apps: 8 };
/// Two apps from the card can live at once, and whatever one took, the other has to find enough: MeshCore holds six (gfx,
/// input, lora, fs, system, notices) and for a moment a seventh, when it looks up a password. The SDK reaches ten
/// services, but no app needs them all at once.
pub const CONN_QUOTA: Quota = Quota { proc: 9, apps: 16 };
/// The badges an app from the card may take in one life; past them its own calls answer ENOSPC. The system's own
/// processes have no such limit. Badges are never given again within a boot and all processes take them from one range
/// of 2^32. This part is far more than an app needs (one badge a minute lasts two years), and the range holds at least
/// 2048 of them: 4096, or half when a service takes a badge for every endpoint handle that the app sends it. A new life
/// starts at zero, and only Home starts an app, when a person asks.
pub const APP_BADGES: u32 = 1 << 20;
const _: () = {
    assert!(NOTIFY_QUOTA.apps < NOTIFY_MAX && TIMER_QUOTA.apps < TIMER_MAX);
    assert!(ENDPOINT_QUOTA.apps < ENDPOINT_MAX && CONN_QUOTA.apps < CONN_MAX);
    assert!(CONN_QUOTA.apps - CONN_QUOTA.proc >= 7, "MeshCore beside a greedy app");
};
impl Quota {
    /// May a process that holds `mine` have one more, with `apps` held by apps from the card? The system's own processes
    /// have only the limit per process.
    pub const fn admits(&self, mine: usize, system: bool, apps: usize) -> bool {
        mine < self.proc && (system || apps < self.apps)
    }
}

/// "No creator": the object's creator ended, so nobody is charged for it any more.
const NOBODY: u8 = u8::MAX;
/// SEND and CALL on an endpoint nobody can receive on any more (Linux EPIPE).
pub const EPIPE: isize = err::EPIPE;

/// What the kernel does for the objects: the only side effects of this module.
pub trait Machine {
    /// Blocked process `p` runs again with `a0` as its syscall's result.
    fn wake(&mut self, p: usize, a0: isize);
    /// Process `p`'s call to the router is past its deadline: ask the router to withdraw it (it answers ETIMEDOUT,
    /// or whatever it answered already).
    fn cancel(&mut self, p: usize);
}

/// What a syscall did for its caller: a result now, or it blocks (its `Wait` is recorded; a later `wake` answers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Done(isize),
    Block,
}

/// What the router must hear of, owed until delivered (`peek_notice`, `ack_notice`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    /// App endpoint `id` has no RECV holder any more (`ipc::Router::ep_closed`).
    EpClosed(u32),
    /// Connection `id` has no handle any more (`ipc::Router::disconnect`).
    Disconnect(u32),
    /// App endpoint `id` is bound to a notification (true) or not any more (false): the router signals only the
    /// bound ones (#766 L2). The state is read when the notice is sent, so a bind and an unbind in between coalesce.
    EpBind(u32, bool),
}

/// What a blocked process waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    None,
    /// EVENT_WAIT on notification `obj`.
    Notify {
        obj: u16,
        seq: u32,
    },
    /// SLEEP: only the deadline ends it (with 0).
    Sleep,
    /// An IPC call the router has not answered yet; its deadline asks for a cancel.
    Remote,
}

#[derive(Clone, Copy, Debug)]
struct Waiter {
    wait: Wait,
    /// TIME_MONO microseconds; None waits for ever.
    deadline: Option<u64>,
}
const IDLE: Waiter = Waiter { wait: Wait::None, deadline: None };

#[derive(Clone, Copy, Debug)]
struct Notify {
    refs: u16,
    creator: u8,
    /// Made by an app from the card: it counts against what those may hold together, also after its creator ended.
    app: bool,
    /// What is pending, and `OTHERS`.
    bits: u32,
}
/// In `Notify::bits`, beside the bits an app can use: somebody else than the notification's creator raised some of what
/// is pending (#903). One flag is enough, because a wait takes everything that is pending.
const OTHERS: u32 = 1 << 31;
const _: () = assert!(OTHERS & NOTIFY_BITS == 0);
#[derive(Clone, Copy, Debug)]
struct Timer {
    refs: u16,
    creator: u8,
    app: bool,
    notify: u16,
    bits: u32,
    armed: bool,
    deadline: u64,
    period: u32,
}
#[derive(Clone, Copy, Debug)]
struct Ep {
    refs: u16,
    creator: u8,
    app: bool,
    /// Handles holding RECV: with none, nobody can ever take a message.
    recv_refs: u16,
    /// Moves on at every free, never 0: the router's id is gen << 8 | index.
    gen_no: u16,
    /// The router's connection id for a service connection; 0 for an app endpoint.
    conn: u32,
    /// The notification the service signals (index + 1; 0 for none) and its bit.
    notify: u16,
    bit: u8,
    /// A connect in flight (HELD) reserves its (notification + 1, bit) here: read by `bit_free` only, no reference
    /// is held, so nothing ever releases it (`conn_bind` takes the real one and clears this).
    rsv: (u16, u8),
    /// `OWE_*`: what the router must still hear of (the entry is not reused until it has), or held for a connect.
    owe: u8,
}
const OWE_CLOSED: u8 = 1;
const OWE_DISC: u8 = 2;
/// The router has not heard the endpoint's bound state yet (`Notice::EpBind`).
const OWE_BIND: u8 = 8;
/// Held for an SVC_CONNECT in flight.
const HELD: u8 = 4;
const NOTIFY0: Notify = Notify { refs: 0, creator: NOBODY, app: false, bits: 0 };
const TIMER0: Timer =
    Timer { refs: 0, creator: NOBODY, app: false, notify: 0, bits: 0, armed: false, deadline: 0, period: 0 };
const EP0: Ep = Ep {
    refs: 0,
    creator: NOBODY,
    app: false,
    recv_refs: 0,
    gen_no: 1,
    conn: 0,
    notify: 0,
    bit: 0,
    rsv: (0, 0),
    owe: 0,
};
impl Ep {
    fn free(&self) -> bool {
        self.refs == 0 && self.owe == 0
    }
}

/// Objects a process created and that still exist: what the quotas (`Quota::proc`) are held against.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub notify: u8,
    pub timer: u8,
    pub endpoint: u8,
    pub conn: u8,
}
const USAGE0: Usage = Usage { notify: 0, timer: 0, endpoint: 0, conn: 0 };

/// One hart's objects and the waits of its `P` processes.
pub struct Objects<const P: usize> {
    notify: [Notify; NOTIFY_MAX],
    timer: [Timer; TIMER_MAX],
    ep: [Ep; EP_MAX],
    waits: [Waiter; P],
    usage: [Usage; P],
    /// The processes that are the system's own (`set_system`); any other is held to what apps may have together.
    system: [bool; P],
    /// Shared-memory objects and windows (#626).
    pub shm: Shm<P>,
    /// Orders queued senders, receivers and notification waiters (oldest first).
    seq: u32,
    /// The last badge taken (`free_badge`); a badge a handle had is never given again within a boot.
    badge: u32,
    /// How many of them each place's process took in this life (`APP_BADGES`).
    pub(crate) drawn: [u32; P],
}

impl<const P: usize> Default for Objects<P> {
    fn default() -> Self {
        Self::new()
    }
}

/// `now + timeout_us` as a deadline; None for TIMEOUT_FOREVER.
pub fn deadline(now: u64, timeout_us: u32) -> Option<u64> {
    (timeout_us != TIMEOUT_FOREVER).then(|| now.saturating_add(timeout_us as u64))
}

impl<const P: usize> Objects<P> {
    /// Evaluated in `new` and `init_at` (rev-625b L2): a place is 8 bits, and NOBODY is 255.
    const PLACES_FIT: () = assert!(P <= 255, "a place is 8 bits, and NOBODY is 255");

    pub const fn new() -> Self {
        let () = Self::PLACES_FIT;
        Self {
            notify: [NOTIFY0; NOTIFY_MAX],
            timer: [TIMER0; TIMER_MAX],
            ep: [EP0; EP_MAX],
            waits: [IDLE; P],
            usage: [USAGE0; P],
            system: [false; P],
            shm: Shm::new(),
            seq: 0,
            badge: 0,
            drawn: [0; P],
        }
    }

    /// `new()` written straight into `p`, field by field: the kernel's (about 1.5 KB per hart) is never built on a
    /// stack (as `Handles::init_at`, rev-624d H1).
    ///
    /// # Safety
    /// `p` is valid for writes and aligned, and nothing holds a reference into it. What it held is overwritten.
    pub unsafe fn init_at(p: *mut Self) {
        use core::ptr::addr_of_mut as at;
        let () = Self::PLACES_FIT;
        // SAFETY: every write goes to one field (or one element of an array field) of `*p`, in bounds (caller's
        // contract for `p`).
        unsafe {
            let n = at!((*p).notify).cast::<Notify>();
            (0..NOTIFY_MAX).for_each(|i| n.add(i).write(NOTIFY0));
            let t = at!((*p).timer).cast::<Timer>();
            (0..TIMER_MAX).for_each(|i| t.add(i).write(TIMER0));
            let e = at!((*p).ep).cast::<Ep>();
            (0..EP_MAX).for_each(|i| e.add(i).write(EP0));
            let w = at!((*p).waits).cast::<Waiter>();
            (0..P).for_each(|i| w.add(i).write(IDLE));
            let u = at!((*p).usage).cast::<Usage>();
            (0..P).for_each(|i| u.add(i).write(USAGE0));
            at!((*p).system).write([false; P]);
            Shm::init_at(at!((*p).shm));
            at!((*p).seq).write(0);
            at!((*p).badge).write(0);
            at!((*p).drawn).write([0; P]);
        }
    }

    /// The badge counter, to carry over a reset of the table that holds this (`carry_badges`).
    pub fn badges(&self) -> u32 {
        self.badge
    }
    /// Go on from `last`, so no badge handed out before is handed out again.
    pub fn carry_badges(&mut self, last: u32) {
        self.badge = self.badge.max(last);
    }

    pub fn wait_of(&self, p: usize) -> Wait {
        self.waits.get(p).map_or(Wait::None, |w| w.wait)
    }
    pub fn usage(&self, p: usize) -> Usage {
        self.usage.get(p).copied().unwrap_or_default()
    }
    /// Whether process `p` is the system's own (its grant's origin). Set at load, before the process runs, like its handle
    /// quota; a place nobody set is an app's.
    pub fn set_system(&mut self, p: usize, system: bool) {
        if let Some(s) = self.system.get_mut(p) {
            *s = system;
        }
    }
    /// The references on object `object` of `kind` (tests: every one is a handle or a message in flight).
    pub fn refs(&self, kind: Kind, object: u16) -> u16 {
        let i = object as usize;
        match kind {
            Kind::Notify => self.notify.get(i).map_or(0, |n| n.refs),
            Kind::Timer => self.timer.get(i).map_or(0, |t| t.refs),
            Kind::Endpoint => self.ep.get(i).map_or(0, |e| e.refs),
            Kind::Shm => self.shm.refs(object),
            Kind::Legacy => 0,
        }
    }

    /// Objects alive per kind (notify, timer, endpoints and connections together), for the tests and the leak rows.
    pub fn live(&self) -> (usize, usize, usize) {
        (
            self.notify.iter().filter(|n| n.refs != 0).count(),
            self.timer.iter().filter(|t| t.refs != 0).count(),
            self.ep.iter().filter(|e| e.refs != 0).count(),
        )
    }

    fn next_seq(&mut self) -> u32 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }
    /// The last badge a create, dup or connect may have. The `P` after it are for the handles that receives already in
    /// flight may still bring, at most one per process (`badges_left`, `arrival_badge`).
    const BADGE_LAST: u32 = u32::MAX - P as u32;

    /// The badge a new handle of `kind` for `owner` would have, not taken yet (`take_badge`, once the handle is there): 0
    /// for what carries none, ENOSPC when `owner` has had its part or the range ends, because a badge names one
    /// connection for the whole boot.
    fn free_badge(&self, owner: usize, kind: Kind) -> Result<u32, isize> {
        match kind {
            Kind::Endpoint if !self.badges_left(owner) => Err(err::ENOSPC),
            Kind::Endpoint => Ok(self.badge + 1),
            _ => Ok(0),
        }
    }
    fn take_badge(&mut self, owner: usize, badge: u32) {
        if badge != 0 {
            self.badge = badge;
            self.drawn[owner] = self.drawn[owner].saturating_add(1);
        }
    }
    fn block(&mut self, p: usize, wait: Wait, deadline: Option<u64>) -> Step {
        self.waits[p].wait = wait;
        self.waits[p].deadline = deadline;
        Step::Block
    }
    fn unblock(&mut self, p: usize) -> Wait {
        let w = self.waits[p].wait;
        self.waits[p].wait = Wait::None;
        self.waits[p].deadline = None;
        w
    }

    // ---- references ----

    /// One more handle names `o`.
    fn acquire(&mut self, o: Obj) {
        let i = o.object as usize;
        match o.kind {
            Kind::Notify => self.notify[i].refs += 1,
            Kind::Timer => self.timer[i].refs += 1,
            Kind::Endpoint => {
                self.ep[i].refs += 1;
                self.ep[i].recv_refs += (o.rights & rights::RECV != 0) as u16;
            }
            Kind::Shm => self.shm.acquire(o.object),
            Kind::Legacy => {}
        }
    }

    /// A handle naming `o` is gone: the last one frees the object.
    fn release(&mut self, o: Obj) {
        let i = o.object as usize;
        match o.kind {
            Kind::Notify => self.unref_notify(i),
            Kind::Timer => {
                let t = &mut self.timer[i];
                t.refs -= 1;
                if t.refs == 0 {
                    let (n, c) = (t.notify as usize, t.creator);
                    *t = TIMER0;
                    self.uncharge(c, |u| &mut u.timer);
                    self.unref_notify(n);
                }
            }
            Kind::Endpoint => self.unref_ep(i, o.rights),
            Kind::Shm => self.shm.release(o),
            Kind::Legacy => {}
        }
    }

    /// An endpoint or connection handle with `rights` is gone. The router hears when the last receiver of an app
    /// endpoint goes (EpClosed) and when a connection's last handle goes (Disconnect); the entry is reused only then.
    fn unref_ep(&mut self, i: usize, rights: u32) {
        let e = &mut self.ep[i];
        e.refs -= 1;
        if rights & rights::RECV != 0 {
            e.recv_refs -= 1;
            if e.recv_refs == 0 && e.conn == 0 {
                e.owe |= OWE_CLOSED;
                // nobody can receive any more (EpClosed ends the router's signals), so the bind, its reference on
                // the notification and its bit go now, not with the last SEND handle (rev-766 M1)
                let n = core::mem::take(&mut e.notify);
                if n != 0 {
                    self.unref_notify(n as usize - 1);
                }
            }
        }
        let e = &mut self.ep[i];
        if e.refs != 0 {
            return;
        }
        let (c, n, conn) = (e.creator, e.notify, e.conn != 0);
        if conn {
            e.owe |= OWE_DISC;
        }
        e.creator = NOBODY;
        e.notify = 0;
        self.uncharge(c, |u| if conn { &mut u.conn } else { &mut u.endpoint });
        if n != 0 {
            self.unref_notify(n as usize - 1);
        }
        if self.ep[i].owe == 0 {
            self.free_ep(i);
        }
    }

    fn free_ep(&mut self, i: usize) {
        let gen_no = self.ep[i].gen_no.wrapping_add(1).max(1);
        self.ep[i] = Ep { gen_no, ..EP0 };
    }

    fn unref_notify(&mut self, i: usize) {
        let n = &mut self.notify[i];
        n.refs -= 1;
        if n.refs == 0 {
            let c = n.creator;
            *n = NOTIFY0;
            self.uncharge(c, |u| &mut u.notify);
            // a connect in flight may have reserved a bit of this notification (no reference); the index is reusable now
            // and its new owner must not meet that reservation as EBUSY (rev-766 L6, #778)
            for e in self.ep.iter_mut().filter(|e| e.rsv.0 as usize == i + 1) {
                e.rsv = (0, 0);
            }
        }
    }

    fn uncharge(&mut self, creator: u8, f: impl FnOnce(&mut Usage) -> &mut u8) {
        if let Some(u) = self.usage.get_mut(creator as usize) {
            let n = f(u);
            *n = n.saturating_sub(1);
        }
    }

    /// May `owner` have one more object of `kind` (`conn`: a connection)? Bounded: one pass over the pool.
    fn admits(&self, owner: usize, kind: Kind, conn: bool) -> bool {
        let (Some(u), Some(&system)) = (self.usage.get(owner), self.system.get(owner)) else { return false };
        let (quota, mine, apps) = match kind {
            Kind::Notify => (NOTIFY_QUOTA, u.notify, self.notify.iter().filter(|n| n.refs != 0 && n.app).count()),
            Kind::Timer => (TIMER_QUOTA, u.timer, self.timer.iter().filter(|t| t.refs != 0 && t.app).count()),
            _ => {
                let (quota, mine, range) = if conn {
                    (CONN_QUOTA, u.conn, ENDPOINT_MAX..EP_MAX)
                } else {
                    (ENDPOINT_QUOTA, u.endpoint, 0..ENDPOINT_MAX)
                };
                // an entry whose end the router has not heard yet is still taken
                (quota, mine, self.ep[range].iter().filter(|e| !e.free() && e.app).count())
            }
        };
        quota.admits(mine as usize, system, apps)
    }

    /// A new object of `kind` at pool index `i` for `owner`, with the creator's handle; ENOSPC when the pool or the
    /// owner's share of it is full, EMFILE (and nothing made) when the owner is at its handle quota.
    fn make(&mut self, owner: usize, kind: Kind, h: &mut Handles<P>) -> isize {
        if !self.admits(owner, kind, false) {
            return err::ENOSPC;
        }
        let i = match kind {
            Kind::Notify => self.notify.iter().position(|n| n.refs == 0),
            Kind::Timer => self.timer.iter().position(|t| t.refs == 0),
            Kind::Endpoint => self.ep[..ENDPOINT_MAX].iter().position(Ep::free),
            Kind::Legacy | Kind::Shm => None,
        };
        let Some(i) = i else { return err::ENOSPC };
        let badge = match self.free_badge(owner, kind) {
            Ok(b) => b,
            Err(e) => return e,
        };
        let v = h.create_badged(owner, kind, kind.create(), i as u16, badge);
        if v < 0 {
            return v;
        }
        self.take_badge(owner, badge);
        let (c, app) = (owner as u8, !self.system[owner]);
        let u = &mut self.usage[owner];
        match kind {
            Kind::Notify => (self.notify[i], u.notify) = (Notify { refs: 1, creator: c, app, bits: 0 }, u.notify + 1),
            Kind::Timer => (self.timer[i], u.timer) = (Timer { refs: 1, creator: c, app, ..TIMER0 }, u.timer + 1),
            _ => {
                (self.ep[i], u.endpoint) = (Ep { refs: 1, creator: c, app, recv_refs: 1, ..self.ep[i] }, u.endpoint + 1)
            }
        }
        v
    }

    // ---- handles ----

    /// HANDLE_DUP: `o` is `owner`'s handle (checked for DUP by the gate).
    pub fn dup(&mut self, owner: usize, o: Obj, want: u32, h: &mut Handles<P>) -> isize {
        let r = match rights::derive(o.rights, want, rights::DUP) {
            Ok(r) => r,
            Err(e) => return e,
        };
        // a second handle to a connection is the same connection: the router knows it by the badge of the first
        let conn = o.kind == Kind::Endpoint && o.object as usize >= ENDPOINT_MAX;
        let badge = match self.free_badge(owner, o.kind) {
            _ if conn => o.badge,
            Ok(b) => b,
            Err(e) => return e,
        };
        let v = h.create_badged(owner, o.kind, r, o.object, badge);
        if v > 0 {
            if !conn {
                self.take_badge(owner, badge);
            }
            self.acquire(Obj { rights: r, badge, ..o });
        }
        v
    }

    /// HANDLE_CLOSE.
    pub fn close(&mut self, owner: usize, hv: usize, h: &mut Handles<P>) -> isize {
        match h.remove(owner, hv) {
            Some(o) => {
                self.shm.handle_gone(owner, hv as u32);
                self.release(o);
                0
            }
            None => err::EBADF,
        }
    }

    // ---- notifications and timers ----

    pub fn notify_create(&mut self, owner: usize, h: &mut Handles<P>) -> isize {
        self.make(owner, Kind::Notify, h)
    }

    /// NOTIFY_SIGNAL by process `p`: OR `bits` in, then hand them all to the oldest waiter.
    pub fn signal(&mut self, p: usize, o: Obj, bits: u32, m: &mut impl Machine) -> isize {
        if bits & !NOTIFY_BITS != 0 {
            return err::EINVAL;
        }
        self.raise(o.object, bits, Some(p), m);
        0
    }

    /// `by`: the process whose own call raises the bits; None for a timer that ran out and for the router.
    fn raise(&mut self, obj: u16, bits: u32, by: Option<usize>, m: &mut impl Machine) {
        let n = &mut self.notify[obj as usize];
        if bits != 0 {
            let others = by != Some(n.creator as usize);
            n.bits |= bits | if others { OTHERS } else { 0 };
        }
        if n.bits == 0 {
            return;
        }
        let oldest = self.oldest(|w| matches!(w, Wait::Notify { obj: o, .. } if *o == obj));
        if let Some(p) = oldest {
            let bits = core::mem::take(&mut self.notify[obj as usize].bits);
            self.unblock(p);
            m.wake(p, (bits & !OTHERS) as isize);
        }
    }

    /// Whether what is pending on `o` holds an event that `p` did not raise itself (#903). Asked before `event_wait`
    /// takes it. Own means: raised by the process that made the notification, which is the one that waits on it; on a
    /// notification it got from another process everything counts as that one's.
    pub fn from_others(&self, p: usize, o: Obj) -> bool {
        let n = &self.notify[o.object as usize];
        n.bits & OTHERS != 0 || (n.bits != 0 && n.creator as usize != p)
    }

    /// EVENT_WAIT: the bits now, ETIMEDOUT for a poll with none, else block until a signal or the deadline.
    pub fn event_wait(&mut self, p: usize, o: Obj, timeout_us: u32, now: u64) -> Step {
        let bits = core::mem::take(&mut self.notify[o.object as usize].bits);
        if bits != 0 {
            return Step::Done((bits & !OTHERS) as isize);
        }
        if timeout_us == TIMEOUT_POLL {
            return Step::Done(err::ETIMEDOUT);
        }
        let seq = self.next_seq();
        self.block(p, Wait::Notify { obj: o.object, seq }, deadline(now, timeout_us))
    }

    /// TIMER_CREATE: `notify` is the caller's notification (checked for SIGNAL by the gate).
    pub fn timer_create(&mut self, owner: usize, notify: Obj, bits: u32, h: &mut Handles<P>) -> isize {
        if bits == 0 || bits & !NOTIFY_BITS != 0 {
            return err::EINVAL;
        }
        let v = self.make(owner, Kind::Timer, h);
        if v > 0 {
            let i = h.get(owner, v as usize).map_or(0, |o| o.object as usize);
            (self.timer[i].notify, self.timer[i].bits) = (notify.object, bits);
            self.notify[notify.object as usize].refs += 1;
        }
        v
    }

    /// TIMER_SET by process `p`: absolute TIME_MONO microseconds; a deadline already past fires at once, and that event is
    /// `p`'s own doing (`from_others`).
    pub fn timer_set(
        &mut self,
        p: usize,
        o: Obj,
        deadline: u64,
        period_us: u32,
        now: u64,
        m: &mut impl Machine,
    ) -> isize {
        let t = &mut self.timer[o.object as usize];
        (t.armed, t.deadline, t.period) = (true, deadline, period_us);
        if deadline <= now {
            self.fire(o.object as usize, now, Some(p), m);
        }
        0
    }

    pub fn timer_cancel(&mut self, o: Obj) -> isize {
        self.timer[o.object as usize].armed = false;
        0
    }

    fn fire(&mut self, i: usize, now: u64, by: Option<usize>, m: &mut impl Machine) {
        let t = self.timer[i];
        self.timer[i].armed = t.period != 0;
        self.timer[i].deadline = next_period(t.deadline, t.period, now);
        self.raise(t.notify, t.bits, by, m);
    }

    /// SLEEP.
    pub fn sleep(&mut self, p: usize, us: u32, now: u64) -> Step {
        if us == 0 {
            return Step::Done(0);
        }
        self.block(p, Wait::Sleep, Some(now.saturating_add(us as u64)))
    }

    /// Whether `expire` has anything to do: an armed timer or a wait with a deadline.
    pub fn pending(&self) -> bool {
        self.timer.iter().any(|t| t.refs != 0 && t.armed) || self.waits.iter().any(|w| w.deadline.is_some())
    }

    /// The time moved on to `now`: due timers fire, waits past their deadline end (SLEEP with 0, the rest with
    /// ETIMEDOUT; a CALL awaiting its reply loses its token with its wait).
    pub fn expire(&mut self, now: u64, m: &mut impl Machine) {
        for i in 0..TIMER_MAX {
            if self.timer[i].refs != 0 && self.timer[i].armed && self.timer[i].deadline <= now {
                self.fire(i, now, None, m);
            }
        }
        for p in 0..P {
            if self.waits[p].deadline.is_some_and(|d| d <= now) {
                if self.waits[p].wait == Wait::Remote {
                    // the router answers; the deadline only asks it to withdraw the call, once
                    self.waits[p].deadline = None;
                    m.cancel(p);
                    continue;
                }
                let r = if self.unblock(p) == Wait::Sleep { 0 } else { err::ETIMEDOUT };
                m.wake(p, r);
            }
        }
    }

    /// Process `p` now waits for the router's answer to its IPC call, up to `timeout_us`.
    pub fn wait_remote(&mut self, p: usize, timeout_us: u32, now: u64) {
        self.block(p, Wait::Remote, deadline(now, timeout_us));
    }
    /// The router answered process `p`'s call.
    pub fn remote_done(&mut self, p: usize) {
        if self.waits.get(p).is_some_and(|w| w.wait == Wait::Remote) {
            self.unblock(p);
        }
    }

    // ---- endpoints and connections (the client side of `ipc`) ----

    pub fn ep_create(&mut self, owner: usize, h: &mut Handles<P>) -> isize {
        self.make(owner, Kind::Endpoint, h)
    }

    /// The router's id of endpoint entry `i`: generation << 8 | index.
    pub fn ep_id(&self, i: u16) -> u32 {
        (self.ep[i as usize].gen_no as u32) << 8 | i as u32
    }
    /// Endpoint entry `i`'s connection id (0: an app endpoint) and whether anyone can still receive on it.
    pub fn ep_route(&self, i: u16) -> (u32, bool) {
        let e = &self.ep[i as usize];
        (e.conn, e.recv_refs != 0)
    }

    /// Hold a connection entry for an SVC_CONNECT of `owner` in flight; ENOSPC when none is free or `owner` has its share.
    /// `notify`: the (notification, bit) the connection will use, reserved from now (`bit_free`), no reference yet.
    pub fn conn_hold(&mut self, owner: usize, notify: Option<(u16, u8)>) -> Result<u16, isize> {
        // one connect in flight per process, so nothing else is on its way to `usage`
        if !self.admits(owner, Kind::Endpoint, true) {
            return Err(err::ENOSPC);
        }
        let i = ENDPOINT_MAX + self.ep[ENDPOINT_MAX..].iter().position(Ep::free).ok_or(err::ENOSPC)?;
        (self.ep[i].owe, self.ep[i].creator, self.ep[i].app) = (HELD, owner as u8, !self.system[owner]);
        if let Some((n, bit)) = notify {
            self.ep[i].rsv = (n + 1, bit);
        }
        Ok(i as u16)
    }
    /// The connect failed or its process is gone: give the held entry back.
    pub fn conn_unhold(&mut self, i: u16) {
        if self.ep[i as usize].owe == HELD {
            self.free_ep(i as usize);
        }
    }
    /// SVC_CONNECT's EBUSY check: bit `bit` of notification `notify` names no live connection already.
    pub fn bit_free(&self, notify: u16, bit: u8) -> bool {
        // a connect in flight (HELD) already owns its bit (rev-766 L1)
        !self.ep.iter().any(|e| {
            (e.notify == notify + 1 && e.bit == bit && e.refs != 0) || (e.owe == HELD && e.rsv == (notify + 1, bit))
        })
    }
    /// The router accepted the connect: held entry `i` becomes connection `conn` with one reference (the caller's
    /// handle, `rights::CONNECT`), bound to bit `bit` of `notify` (which it holds a reference on) if there is one.
    pub fn conn_bind(&mut self, i: u16, owner: usize, conn: u32, notify: Option<(u16, u8)>) {
        let e = &mut self.ep[i as usize];
        (e.refs, e.recv_refs, e.conn, e.owe, e.creator, e.rsv) = (1, 0, conn, 0, owner as u8, (0, 0));
        if let Some((n, bit)) = notify {
            (e.notify, e.bit) = (n + 1, bit);
            self.notify[n as usize].refs += 1;
        }
        if let Some(u) = self.usage.get_mut(owner) {
            u.conn += 1;
        }
    }
    /// EP_BIND (#766): app endpoint `ep` (RECV, checked by the gate) signals bit `bit` of `notify` when a message or
    /// notice waits and nobody is receiving, at most once until its next IPC_RECV. `notify` None unbinds. A rebind
    /// replaces the old one (its notification reference goes). The bind holds a reference on the notification like a
    /// connection does, and goes with the endpoint's last handle. The bit is raised once at the bind: a message may
    /// have queued before it, and the app finds out with an IPC_RECV poll (a spurious wake costs one poll).
    /// EBUSY: another endpoint or connection of that notification already uses the bit.
    pub fn ep_bind(&mut self, p: usize, ep: Obj, notify: Option<(Obj, u8)>, m: &mut impl Machine) -> isize {
        let i = ep.object as usize;
        if self.ep[i].conn != 0 {
            return err::EINVAL;
        }
        if let Some((n, bit)) = notify {
            let same = self.ep[i].notify == n.object + 1 && self.ep[i].bit == bit;
            if !same && !self.bit_free(n.object, bit) {
                return err::EBUSY;
            }
            self.notify[n.object as usize].refs += 1;
        }
        let old = core::mem::take(&mut self.ep[i].notify);
        if let Some((n, bit)) = notify {
            (self.ep[i].notify, self.ep[i].bit) = (n.object + 1, bit);
        }
        if old != 0 {
            self.unref_notify(old as usize - 1);
        }
        // the router hears of the bound state (it signals only bound endpoints) and re-checks what waits then
        self.ep[i].owe |= OWE_BIND;
        if let Some((n, bit)) = notify {
            self.raise(n.object, 1 << bit, Some(p), m);
        }
        0
    }

    /// The router signals connection `conn`, or (no CONN bit) endpoint id `conn` (gen << 8 | index): its bound bit,
    /// if it has one.
    pub fn conn_signal(&mut self, conn: u32, m: &mut impl Machine) {
        let found = if conn & crate::ipc::CONN_BIT == 0 {
            let i = (conn & 0xFF) as usize;
            self.ep
                .get(i)
                .filter(|e| e.refs != 0 && e.notify != 0 && e.conn == 0 && (e.gen_no as u32) << 8 | i as u32 == conn)
        } else {
            self.ep.iter().find(|e| e.refs != 0 && e.notify != 0 && e.conn == conn)
        };
        let found = found.map(|e| (0, e));
        if let Some((n, bit)) = found.map(|(_, e)| (e.notify - 1, e.bit)) {
            self.raise(n, 1 << bit, None, m);
        }
    }

    /// The oldest notice the router has not heard yet.
    pub fn peek_notice(&self) -> Option<Notice> {
        self.ep.iter().enumerate().find_map(|(i, e)| {
            if e.owe & OWE_CLOSED != 0 {
                Some(Notice::EpClosed((e.gen_no as u32) << 8 | i as u32))
            } else if e.owe & OWE_DISC != 0 {
                Some(Notice::Disconnect(e.conn))
            } else if e.owe & OWE_BIND != 0 {
                Some(Notice::EpBind((e.gen_no as u32) << 8 | i as u32, e.notify != 0))
            } else {
                None
            }
        })
    }
    /// `n` reached the router: the entry it came from is reusable once it owes nothing more and has no handle.
    pub fn ack_notice(&mut self, n: Notice) {
        for i in 0..EP_MAX {
            let e = &mut self.ep[i];
            match n {
                Notice::EpClosed(id) if e.owe & OWE_CLOSED != 0 && (e.gen_no as u32) << 8 | i as u32 == id => {
                    e.owe &= !OWE_CLOSED
                }
                Notice::Disconnect(c) if e.owe & OWE_DISC != 0 && e.conn == c => e.owe &= !OWE_DISC,
                Notice::EpBind(id, _) if e.owe & OWE_BIND != 0 && (e.gen_no as u32) << 8 | i as u32 == id => {
                    e.owe &= !OWE_BIND
                }
                _ => continue,
            }
            if self.ep[i].owe == 0 && self.ep[i].refs == 0 {
                self.free_ep(i);
            }
            return;
        }
    }

    // ---- moves (`ipc::client`) ----

    /// A handle taken out of a table into a message keeps its reference; one that arrives takes a new one here
    /// (`take_ref`) before the sender's goes (`drop_ref`), so the object never sees 0 in between.
    pub fn take_ref(&mut self, o: Obj) {
        self.acquire(o);
    }
    pub fn drop_ref(&mut self, o: Obj) {
        self.release(o);
    }
    /// The badge of a connection `owner` asks for; ENOSPC when it has had its part or the range ends.
    pub fn connect_badge(&mut self, owner: usize) -> Result<u32, isize> {
        let badge = self.free_badge(owner, Kind::Endpoint)?;
        self.take_badge(owner, badge);
        Ok(badge)
    }
    /// The router refused `owner`'s connect: no connection ever had `badge`, so the next one may, unless a later one is
    /// out. (When `owner` ended meanwhile its count is 0 already.)
    pub fn return_badge(&mut self, owner: usize, badge: u32) {
        if badge != 0 && self.badge == badge {
            self.badge -= 1;
            self.drawn[owner] = self.drawn[owner].saturating_sub(1);
        }
    }
    /// Whether `owner` may take another badge. Its receive is promised an endpoint handle only then; other kinds
    /// need no badge.
    pub fn badges_left(&self, owner: usize) -> bool {
        let app = !self.system.get(owner).copied().unwrap_or(false);
        let part = self.drawn.get(owner).is_some_and(|&n| !app || n < APP_BADGES);
        part && self.badge < Self::BADGE_LAST
    }
    /// The badge of an endpoint handle that arrives in a message. Never past the end: the receive was promised it while
    /// `badges_left`, and each process has one receive in flight at most.
    pub fn arrival_badge(&mut self, owner: usize) -> u32 {
        self.take_badge(owner, self.badge.saturating_add(1));
        self.badge
    }

    /// The oldest process whose wait matches.
    fn oldest(&self, f: impl Fn(&Wait) -> bool) -> Option<usize> {
        let base = self.seq;
        (0..P)
            .filter(|&p| f(&self.waits[p].wait))
            // the age since the wait began, wrap-safe: the largest is the oldest
            .max_by_key(|&p| match self.waits[p].wait {
                Wait::Notify { seq, .. } => base.wrapping_sub(seq),
                _ => 0,
            })
    }

    // ---- process end ----

    /// Process `p` ended: its wait goes, every handle it held is released (the handle table's quota with it) and it
    /// is charged for nothing any more. Its IPC call, if one is in flight, is the kernel's to withdraw (`ipc::client`).
    /// Bounded: P waits, PER_APP handles, the pools.
    pub fn release_proc(&mut self, p: usize, h: &mut Handles<P>) {
        if p >= P {
            return;
        }
        self.unblock(p);
        h.release_owner_with(p, |o| self.release(o));
        self.usage[p] = USAGE0;
        self.system[p] = false;
        self.drawn[p] = 0;
        self.shm.release_proc(p);
        let me = p as u8;
        self.notify.iter_mut().filter(|n| n.creator == me).for_each(|n| n.creator = NOBODY);
        self.timer.iter_mut().filter(|t| t.creator == me).for_each(|t| t.creator = NOBODY);
        self.ep.iter_mut().filter(|e| e.creator == me).for_each(|e| e.creator = NOBODY);
    }
}

/// A timer that fired at `now` with `deadline` and `period`: its next deadline, the first deadline + n * period after
/// `now` (missed periods coalesce into the one signal just given). Unchanged for a one-shot.
pub fn next_period(deadline: u64, period: u32, now: u64) -> u64 {
    if period == 0 {
        return deadline;
    }
    let p = period as u64;
    if now < deadline {
        return deadline.saturating_add(p);
    }
    let n = (now - deadline) / p + 1;
    deadline.saturating_add(n.saturating_mul(p))
}

#[cfg(test)]
mod tests;
