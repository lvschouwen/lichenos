//! Kernel objects behind handles (#625): notifications, timers and IPC endpoints, one set of pools per hart, plus the
//! wait record of every process of that hart. Pure logic: the kernel (`kernel/src/objects.rs`) passes the caller's
//! place, its checked handle (`syscall::gate`), the decoded descriptor and the time, and does what `Machine` asks
//! (copy bytes between processes, write out-words, wake a process). The contract is v3/docs/abi.md, "Kernel objects".
//!
//! - Every live handle is one reference on its object; the last one frees it (a timer then drops its reference on
//!   its notification). An endpoint also counts the handles holding RECV: when none is left, queued senders and every
//!   later SEND or CALL answer EPIPE.
//! - A blocked process has exactly one `Wait`, with an optional deadline in TIME_MONO microseconds (`expire`).
//! - IPC is a rendezvous: the bytes go from the sender's memory straight to the receiver's (`Machine::copy`), so no
//!   message is held here. A handle moves atomically (`transfer`): the receiver's entry first, the sender's goes only
//!   once that worked.
//! - A process that ends (`release_proc`) leaves nothing: its wait, its handles, and its callers (EPIPE).
use crate::grant::Received;
use crate::handles::{Handles, Obj};
use crate::shm::Shm;
use lichen_abi::calls::{NOTIFY_BITS, TIMEOUT_FOREVER, TIMEOUT_POLL};
use lichen_abi::err;
use lichen_abi::kobj::IpcDesc;
use lichen_abi::rights::{self, Kind};

/// Pool sizes per hart. A pool that is full answers ENOSPC.
pub const NOTIFY_MAX: usize = 32;
pub const TIMER_MAX: usize = 16;
pub const EP_MAX: usize = 16;
/// "No creator": the object's creator ended, so nobody is charged for it any more.
const NOBODY: u8 = u8::MAX;
/// SEND and CALL on an endpoint nobody can receive on any more (Linux EPIPE).
pub const EPIPE: isize = err::EPIPE;

/// What the kernel does for the objects: the only side effects of this module.
pub trait Machine {
    /// Copy `len` bytes from process `from` at `src` to process `to` at `dst`. Both ranges were checked against their
    /// process's regions at that side's syscall entry (`forward::user_range`, In for the source, Out for the target).
    fn copy(&mut self, from: usize, src: u32, to: usize, dst: u32, len: usize);
    /// Write the out-words at `desc + IpcDesc::IN_SIZE` of process `p` (its descriptor, checked at its entry).
    fn write_out(&mut self, p: usize, desc: u32, out: &[u8; IpcDesc::OUT_SIZE]);
    /// Blocked process `p` runs again with `a0` as its syscall's result.
    fn wake(&mut self, p: usize, a0: isize);
    /// Process `p`'s pid (`kobj::pid`) and effective caps, for the receiver's out-words.
    fn pid(&self, p: usize) -> u32;
    fn caps(&self, p: usize) -> u32;
}

/// What a syscall did for its caller: a result now, or it blocks (its `Wait` is recorded; a later `wake` answers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Done(isize),
    Block,
}

/// The message half of an IPC descriptor (SEND, CALL, REPLY): bytes in the sender's memory and a handle to move.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Msg {
    pub ptr: u32,
    pub len: u32,
    /// The sender's handle to move, 0 for none, and the rights the receiver gets.
    pub handle: u32,
    pub rights: u32,
}

/// A receive buffer in the receiver's memory, and its descriptor (where the out-words go).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Buf {
    pub ptr: u32,
    pub cap: u32,
    pub desc: u32,
}

impl Msg {
    /// The in-words of a decoded descriptor.
    pub fn of(d: &IpcDesc) -> Self {
        Msg { ptr: d.send_ptr, len: d.send_len, handle: d.send_handle, rights: d.send_rights }
    }
}
impl Buf {
    pub fn of(d: &IpcDesc, desc: u32) -> Self {
        Buf { ptr: d.recv_ptr, cap: d.recv_cap, desc }
    }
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
    /// SEND or CALL queued on endpoint `ep` (no receiver yet); `badge` is the sending handle's.
    Send {
        ep: u16,
        seq: u32,
        msg: Msg,
        badge: u32,
        call: Option<Buf>,
    },
    /// IPC_RECV on endpoint `ep`.
    Recv {
        ep: u16,
        seq: u32,
        buf: Buf,
    },
    /// A CALL that `server` received: the reply goes into `buf`; only `token` answers it.
    Reply {
        server: u8,
        token: u32,
        buf: Buf,
    },
}

#[derive(Clone, Copy, Debug)]
struct Waiter {
    wait: Wait,
    /// TIME_MONO microseconds; None waits for ever.
    deadline: Option<u64>,
    /// The generation of this place's next reply token (1..2^24, never 0).
    token_gen: u32,
}
const IDLE: Waiter = Waiter { wait: Wait::None, deadline: None, token_gen: 1 };

#[derive(Clone, Copy, Debug)]
struct Notify {
    refs: u16,
    creator: u8,
    bits: u32,
}
#[derive(Clone, Copy, Debug)]
struct Timer {
    refs: u16,
    creator: u8,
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
    /// Handles holding RECV: with none, nobody can ever take a message.
    recv_refs: u16,
}
const NOTIFY0: Notify = Notify { refs: 0, creator: NOBODY, bits: 0 };
const TIMER0: Timer = Timer { refs: 0, creator: NOBODY, notify: 0, bits: 0, armed: false, deadline: 0, period: 0 };
const EP0: Ep = Ep { refs: 0, creator: NOBODY, recv_refs: 0 };

/// Objects a process created and that still exist: the counter hook #626's quotas read. No quota here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub notify: u8,
    pub timer: u8,
    pub endpoint: u8,
}
const USAGE0: Usage = Usage { notify: 0, timer: 0, endpoint: 0 };

/// One hart's objects and the waits of its `P` processes.
pub struct Objects<const P: usize> {
    notify: [Notify; NOTIFY_MAX],
    timer: [Timer; TIMER_MAX],
    ep: [Ep; EP_MAX],
    waits: [Waiter; P],
    usage: [Usage; P],
    /// Shared-memory objects and windows (#626).
    pub shm: Shm<P>,
    /// Orders queued senders, receivers and notification waiters (oldest first).
    seq: u32,
    /// The last badge handed out (`next_badge`); never reused within a boot.
    badge: u32,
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
    const _PLACES: () = assert!(P <= 255, "a reply token's place is 8 bits, and NOBODY is 255");

    pub const fn new() -> Self {
        Self {
            notify: [NOTIFY0; NOTIFY_MAX],
            timer: [TIMER0; TIMER_MAX],
            ep: [EP0; EP_MAX],
            waits: [IDLE; P],
            usage: [USAGE0; P],
            shm: Shm::new(),
            seq: 0,
            badge: 0,
        }
    }

    /// `new()` written straight into `p`, field by field: the kernel's (about 1.5 KB per hart) is never built on a
    /// stack (as `Handles::init_at`, rev-624d H1).
    ///
    /// # Safety
    /// `p` is valid for writes and aligned, and nothing holds a reference into it. What it held is overwritten.
    pub unsafe fn init_at(p: *mut Self) {
        use core::ptr::addr_of_mut as at;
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
            Shm::init_at(at!((*p).shm));
            at!((*p).seq).write(0);
            at!((*p).badge).write(0);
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
    /// Objects alive per kind (notify, timer, endpoint), for the tests and the leak rows.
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
    fn next_badge(&mut self) -> u32 {
        self.badge = self.badge.wrapping_add(1).max(1);
        self.badge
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
    fn release(&mut self, o: Obj, m: &mut impl Machine) {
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
            Kind::Endpoint => {
                let e = &mut self.ep[i];
                e.refs -= 1;
                if o.rights & rights::RECV != 0 {
                    e.recv_refs -= 1;
                    if e.recv_refs == 0 {
                        self.fail_senders(o.object, m);
                    }
                }
                if self.ep[i].refs == 0 {
                    let c = self.ep[i].creator;
                    self.ep[i] = EP0;
                    self.uncharge(c, |u| &mut u.endpoint);
                }
            }
            Kind::Shm => self.shm.release(o),
            Kind::Legacy => {}
        }
    }

    fn unref_notify(&mut self, i: usize) {
        let n = &mut self.notify[i];
        n.refs -= 1;
        if n.refs == 0 {
            let c = n.creator;
            *n = NOTIFY0;
            self.uncharge(c, |u| &mut u.notify);
        }
    }

    fn uncharge(&mut self, creator: u8, f: impl FnOnce(&mut Usage) -> &mut u8) {
        if let Some(u) = self.usage.get_mut(creator as usize) {
            let n = f(u);
            *n = n.saturating_sub(1);
        }
    }

    /// Endpoint `ep` lost its last receiver: every queued sender wakes with EPIPE.
    fn fail_senders(&mut self, ep: u16, m: &mut impl Machine) {
        for p in 0..P {
            if matches!(self.waits[p].wait, Wait::Send { ep: e, .. } if e == ep) {
                self.unblock(p);
                m.wake(p, EPIPE);
            }
        }
    }

    /// A new object of `kind` at pool index `i` for `owner`, with the creator's handle; ENOSPC when the pool is full,
    /// EMFILE (and nothing made) when the owner is at its handle quota.
    fn make(&mut self, owner: usize, kind: Kind, h: &mut Handles<P>) -> isize {
        let i = match kind {
            Kind::Notify => self.notify.iter().position(|n| n.refs == 0),
            Kind::Timer => self.timer.iter().position(|t| t.refs == 0),
            Kind::Endpoint => self.ep.iter().position(|e| e.refs == 0),
            Kind::Legacy | Kind::Shm => None,
        };
        let Some(i) = i else { return err::ENOSPC };
        let badge = if kind == Kind::Endpoint { self.next_badge() } else { 0 };
        let v = h.create_badged(owner, kind, kind.create(), i as u16, badge);
        if v < 0 {
            return v;
        }
        let c = owner as u8;
        let u = &mut self.usage[owner];
        match kind {
            Kind::Notify => (self.notify[i], u.notify) = (Notify { refs: 1, creator: c, bits: 0 }, u.notify + 1),
            Kind::Timer => (self.timer[i], u.timer) = (Timer { refs: 1, creator: c, ..TIMER0 }, u.timer + 1),
            _ => (self.ep[i], u.endpoint) = (Ep { refs: 1, creator: c, recv_refs: 1 }, u.endpoint + 1),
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
        let badge = if o.kind == Kind::Endpoint { self.next_badge() } else { 0 };
        let v = h.create_badged(owner, o.kind, r, o.object, badge);
        if v > 0 {
            self.acquire(Obj { rights: r, badge, ..o });
        }
        v
    }

    /// HANDLE_CLOSE.
    pub fn close(&mut self, owner: usize, hv: usize, h: &mut Handles<P>, m: &mut impl Machine) -> isize {
        match h.remove(owner, hv) {
            Some(o) => {
                self.shm.handle_gone(owner, hv as u32);
                self.release(o, m);
                0
            }
            None => err::EBADF,
        }
    }

    /// Move `owner`'s handle `msg.handle` to `to` with `msg.rights` (TRANSFER, `rights::derive`): the new handle's
    /// value in `to`, or 0 for no handle. Atomic: on any error nothing moved.
    fn transfer(
        &mut self,
        owner: usize,
        msg: &Msg,
        to: usize,
        h: &mut Handles<P>,
        m: &mut impl Machine,
    ) -> Result<u32, isize> {
        if msg.handle == 0 {
            return Ok(0);
        }
        let o = h.get(owner, msg.handle as usize).ok_or(err::EBADF)?;
        let r = rights::derive(o.rights, msg.rights, rights::TRANSFER)?;
        let badge = if o.kind == Kind::Endpoint { self.next_badge() } else { 0 };
        let v = h.create_badged(to, o.kind, r, o.object, badge);
        if v < 0 {
            return Err(v);
        }
        self.acquire(Obj { rights: r, badge, ..o });
        if let Some(old) = h.remove(owner, msg.handle as usize) {
            self.shm.handle_gone(owner, msg.handle);
            self.release(old, m);
        }
        Ok(v as u32)
    }

    /// The checks a move gets at the sender's syscall entry, so a refusal is the sender's error at once.
    fn check_move(owner: usize, msg: &Msg, h: &Handles<P>) -> Result<(), isize> {
        if msg.handle != 0 {
            let o = h.check(owner, msg.handle as usize, None, rights::TRANSFER)?;
            rights::derive(o.rights, msg.rights, rights::TRANSFER)?;
        }
        Ok(())
    }

    // ---- notifications and timers ----

    pub fn notify_create(&mut self, owner: usize, h: &mut Handles<P>) -> isize {
        self.make(owner, Kind::Notify, h)
    }

    /// NOTIFY_SIGNAL (and a timer's expiry): OR `bits` in, then hand them all to the oldest waiter.
    pub fn signal(&mut self, o: Obj, bits: u32, m: &mut impl Machine) -> isize {
        if bits & !NOTIFY_BITS != 0 {
            return err::EINVAL;
        }
        self.raise(o.object, bits, m);
        0
    }

    fn raise(&mut self, obj: u16, bits: u32, m: &mut impl Machine) {
        let n = &mut self.notify[obj as usize];
        n.bits |= bits;
        if n.bits == 0 {
            return;
        }
        let oldest = self.oldest(|w| matches!(w, Wait::Notify { obj: o, .. } if *o == obj));
        if let Some(p) = oldest {
            let bits = core::mem::take(&mut self.notify[obj as usize].bits);
            self.unblock(p);
            m.wake(p, bits as isize);
        }
    }

    /// EVENT_WAIT: the bits now, ETIMEDOUT for a poll with none, else block until a signal or the deadline.
    pub fn event_wait(&mut self, p: usize, o: Obj, timeout_us: u32, now: u64) -> Step {
        let bits = core::mem::take(&mut self.notify[o.object as usize].bits);
        if bits != 0 {
            return Step::Done(bits as isize);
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

    /// TIMER_SET: absolute TIME_MONO microseconds; a deadline already past fires at once.
    pub fn timer_set(&mut self, o: Obj, deadline: u64, period_us: u32, now: u64, m: &mut impl Machine) -> isize {
        let t = &mut self.timer[o.object as usize];
        (t.armed, t.deadline, t.period) = (true, deadline, period_us);
        if deadline <= now {
            self.fire(o.object as usize, now, m);
        }
        0
    }

    pub fn timer_cancel(&mut self, o: Obj) -> isize {
        self.timer[o.object as usize].armed = false;
        0
    }

    fn fire(&mut self, i: usize, now: u64, m: &mut impl Machine) {
        let t = self.timer[i];
        self.timer[i].armed = t.period != 0;
        self.timer[i].deadline = next_period(t.deadline, t.period, now);
        self.raise(t.notify, t.bits, m);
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
                self.fire(i, now, m);
            }
        }
        for p in 0..P {
            if self.waits[p].deadline.is_some_and(|d| d <= now) {
                let r = if self.unblock(p) == Wait::Sleep { 0 } else { err::ETIMEDOUT };
                m.wake(p, r);
            }
        }
    }

    // ---- IPC ----

    pub fn ep_create(&mut self, owner: usize, h: &mut Handles<P>) -> isize {
        self.make(owner, Kind::Endpoint, h)
    }

    /// IPC_SEND (`call` None) or IPC_CALL (`call` the reply buffer) by `p` on its endpoint handle `ep`.
    #[allow(clippy::too_many_arguments)]
    pub fn send(
        &mut self,
        p: usize,
        ep: Obj,
        msg: Msg,
        call: Option<Buf>,
        timeout_us: u32,
        now: u64,
        h: &mut Handles<P>,
        m: &mut impl Machine,
    ) -> Step {
        if let Err(e) = Self::check_move(p, &msg, h) {
            return Step::Done(e);
        }
        if self.ep[ep.object as usize].recv_refs == 0 {
            return Step::Done(EPIPE);
        }
        // the oldest receiver whose buffer takes the message; a too-small one is answered E2BIG on the way
        while let Some(r) = self.oldest(|w| matches!(w, Wait::Recv { ep: e, .. } if *e == ep.object)) {
            let Wait::Recv { buf, .. } = self.waits[r].wait else { break };
            if msg.len > buf.cap {
                self.unblock(r);
                m.wake(r, err::E2BIG);
                continue;
            }
            let moved = match self.transfer(p, &msg, r, h, m) {
                Ok(v) => v,
                Err(e) => return Step::Done(e), // nothing moved; the receiver keeps waiting
            };
            self.unblock(r);
            let token = call.map_or(0, |_| self.token(p));
            self.deliver(p, &msg, ep.badge, moved, token, r, buf, m);
            m.wake(r, 0);
            return match call {
                Some(reply) => {
                    self.block(p, Wait::Reply { server: r as u8, token, buf: reply }, deadline(now, timeout_us))
                }
                None => Step::Done(0),
            };
        }
        if call.is_some() && timeout_us == TIMEOUT_POLL {
            return Step::Done(err::ETIMEDOUT);
        }
        let seq = self.next_seq();
        let wait = Wait::Send { ep: ep.object, seq, msg, badge: ep.badge, call };
        self.block(p, wait, if call.is_some() { deadline(now, timeout_us) } else { None })
    }

    #[allow(clippy::too_many_arguments)]
    /// IPC_RECV by `p` on its endpoint handle `ep` into `buf`.
    pub fn recv(
        &mut self,
        p: usize,
        ep: Obj,
        buf: Buf,
        timeout_us: u32,
        now: u64,
        h: &mut Handles<P>,
        m: &mut impl Machine,
    ) -> Step {
        while let Some(s) = self.oldest(|w| matches!(w, Wait::Send { ep: e, .. } if *e == ep.object)) {
            let Wait::Send { msg, badge, call, .. } = self.waits[s].wait else { break };
            if msg.len > buf.cap {
                return Step::Done(err::E2BIG); // the message stays queued
            }
            let dl = self.waits[s].deadline;
            self.unblock(s);
            let moved = match self.transfer(s, &msg, p, h, m) {
                Ok(v) => v,
                Err(e) => {
                    m.wake(s, e); // the sender's move failed: its error, and the next sender is tried
                    continue;
                }
            };
            let token = call.map_or(0, |_| self.token(s));
            self.deliver(s, &msg, badge, moved, token, p, buf, m);
            match call {
                Some(reply) => {
                    self.block(s, Wait::Reply { server: p as u8, token, buf: reply }, dl);
                }
                None => m.wake(s, 0),
            }
            return Step::Done(0);
        }
        if timeout_us == TIMEOUT_POLL {
            return Step::Done(err::ETIMEDOUT);
        }
        let seq = self.next_seq();
        self.block(p, Wait::Recv { ep: ep.object, seq, buf }, deadline(now, timeout_us))
    }

    /// IPC_REPLY by `p` with `token` (from its IPC_RECV): EBADF unless the token names a caller that waits for `p`'s
    /// reply with exactly this token. A reply longer than the caller's buffer is the caller's error (E2BIG); the
    /// replier gets 0 and the token is spent.
    pub fn reply(&mut self, p: usize, token: u32, msg: Msg, h: &mut Handles<P>, m: &mut impl Machine) -> isize {
        let c = (token & 0xFF) as usize;
        let buf = match self.waits.get(c).map(|w| w.wait) {
            Some(Wait::Reply { server, token: t, buf }) if server as usize == p && t == token && token != 0 => buf,
            _ => return err::EBADF,
        };
        if let Err(e) = Self::check_move(p, &msg, h) {
            return e;
        }
        if msg.len > buf.cap {
            // the error is the caller's alone (rev-627-abi M2): it wakes with E2BIG, the token is spent, nothing moves
            self.unblock(c);
            m.wake(c, err::E2BIG);
            return 0;
        }
        let moved = match self.transfer(p, &msg, c, h, m) {
            Ok(v) => v,
            Err(e) => return e,
        };
        if msg.len != 0 {
            m.copy(p, msg.ptr, c, buf.ptr, msg.len as usize);
        }
        m.write_out(c, buf.desc, &Received::Reply { len: msg.len, handle: moved, pid: m.pid(p) }.out());
        self.unblock(c);
        m.wake(c, 0);
        0
    }

    /// A fresh reply token for caller `c`: generation << 8 | place, never 0.
    fn token(&mut self, c: usize) -> u32 {
        let w = &mut self.waits[c];
        let t = w.token_gen << 8 | c as u32;
        w.token_gen = if w.token_gen >= (1 << 24) - 1 { 1 } else { w.token_gen + 1 };
        t
    }

    /// The bytes and the out-words of one message from `s` to `r`.
    #[allow(clippy::too_many_arguments)]
    fn deliver(
        &self,
        s: usize,
        msg: &Msg,
        badge: u32,
        moved: u32,
        token: u32,
        r: usize,
        buf: Buf,
        m: &mut impl Machine,
    ) {
        if msg.len != 0 {
            m.copy(s, msg.ptr, r, buf.ptr, msg.len as usize);
        }
        let out =
            Received::Message { len: msg.len, handle: moved, badge, pid: m.pid(s), reply: token, caps: m.caps(s) };
        m.write_out(r, buf.desc, &out.out());
    }

    /// The oldest process whose wait matches.
    fn oldest(&self, f: impl Fn(&Wait) -> bool) -> Option<usize> {
        let base = self.seq;
        (0..P)
            .filter(|&p| f(&self.waits[p].wait))
            // the age since the wait began, wrap-safe: the largest is the oldest
            .max_by_key(|&p| match self.waits[p].wait {
                Wait::Send { seq, .. } | Wait::Recv { seq, .. } | Wait::Notify { seq, .. } => base.wrapping_sub(seq),
                _ => 0,
            })
    }

    // ---- process end ----

    /// Process `p` ended: its wait goes, its callers wake with EPIPE, every handle it held is released (the handle
    /// table's quota with it) and it is charged for nothing any more. Bounded: P waits, PER_APP handles, the pools.
    pub fn release_proc(&mut self, p: usize, h: &mut Handles<P>, m: &mut impl Machine) {
        if p >= P {
            return;
        }
        self.unblock(p);
        for c in 0..P {
            if matches!(self.waits[c].wait, Wait::Reply { server, .. } if server as usize == p) {
                self.unblock(c);
                m.wake(c, EPIPE);
            }
        }
        h.release_owner_with(p, |o| self.release(o, m));
        self.usage[p] = USAGE0;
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
