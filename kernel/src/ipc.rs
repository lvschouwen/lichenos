//! IPC and service connections in the kernel (#625 group b): the client side on the hart that runs the processes, the
//! router (`lichen_kcore::ipc`) on core 0, and the two ways between them (#624 decision 7):
//! - **mailbox** (core 1's processes, prod and the core 1 stages): the request rides in the caller's bounce buffer
//!   and an OP_SYS message, core 0 answers into the same buffer and replies (`forward::drain` applies it); notices
//!   (cancels, closed endpoints, disconnects) go as OP_IPCN, service signals come back as OP_SIGNAL;
//! - **direct** (qemu-virt and the P4 isolation harness, whose processes run on core 0, the router's own hart): the
//!   router is called in the trap and its answers are applied right after.
//!
//! Either way every request gets exactly one answer, and a place stays busy until it came (`Client::busy`).
//!
//! The bounce buffer of a place (one per place, kernel bss) carries the message bytes, the request and the answer.
//! Its owner moves with the request: the client hart while the place has no call in flight, core 0 from the request
//! to its answer (the same rule as #619's forwarded WRITE, which uses the same buffer).
use crate::global::Global;
use crate::sched::{Kernel, State, MAX_PROCS};
use lichen_abi::calls::{self, TIMEOUT_FOREVER, TIMEOUT_POLL};
use lichen_abi::kobj::IpcDesc;
use lichen_abi::{err, sys};
use lichen_kcore::forward::{user_buf, user_range, Dir};
use lichen_kcore::handles::Obj;
use lichen_kcore::ipc::client::{Call, CallKind};
#[cfg(any(not(feature = "esp32p4"), feature = "check"))]
use lichen_kcore::ipc::echo::Echo;
use lichen_kcore::ipc::{Answer, Caller, Port, Req, Router, ANS_WORDS, CALLER_WORDS, MSG_MAX, REQ_WORDS};
use lichen_kcore::objects::Notice;

const _: () = assert!(MSG_MAX == lichen_abi::WRITE_MAX, "one bounce buffer serves WRITE and IPC");

/// One place's bounce buffer. All plain words, so the table is zero bytes and stays in .bss. `len`, `ans` and `seq`
/// serve the mailbox way only (qemu-virt has none).
#[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
pub struct Bounce {
    /// The caller's name for core 0's console prefix (#619 WRITE); an Option so the table stays zero bytes.
    pub name: Option<&'static str>,
    pub len: usize,
    pub buf: [u8; MSG_MAX],
    /// The request (`Req::to_words`) and who made it (`Caller::to_words`), written before it leaves.
    pub req: [u32; REQ_WORDS],
    pub who: [u32; CALLER_WORDS],
    /// The answer (`Answer::to_words`), written by the router's side before the reply.
    pub ans: [u32; ANS_WORDS],
    /// core 0: the sequence number of the place's request, for a deferred answer.
    pub seq: u32,
}

static BOUNCE: [Global<Bounce>; MAX_PROCS] = [const {
    Global::new(Bounce {
        name: None,
        len: 0,
        buf: [0; MSG_MAX],
        req: [0; REQ_WORDS],
        who: [0; CALLER_WORDS],
        ans: [0; ANS_WORDS],
        seq: 0,
    })
}; MAX_PROCS];

/// Place `i`'s bounce buffer.
///
/// # Safety
/// The caller owns it now (module doc): the client hart while place `i` has no call in flight, the router's hart from
/// the request to its answer.
pub unsafe fn bounce(i: usize) -> &'static mut Bounce {
    unsafe { BOUNCE[i].get() }
}

/// The router and the in-kernel services. Core 0 only: from its service loop (`services`, never in a trap) for core
/// 1's requests, and from its own traps (the direct way) only while it runs processes itself, when no core 1 stage
/// runs (the isolation harness, qemu-virt).
struct Hub {
    router: Router<MAX_PROCS>,
    svc: Svc,
}

/// The in-kernel services: the echo test service in check builds and on qemu-virt; prod carries no test service (its
/// router answers SVC_CONNECT(ECHO) as for any absent service) but the input service (#633), whose first client starts
/// the keyboard (`prod::input`), and the system service (#757, `prod::system`), nested in
/// `lichen_kcore::svcpair::Pair` (more nest beside them). The check images do not hold them: check-a has no room, and
/// kcore's tests drive them.
#[cfg(any(not(feature = "esp32p4"), feature = "check"))]
type Svc = Echo;
#[cfg(all(feature = "esp32p4", not(feature = "check")))]
type Svc = lichen_kcore::svcpair::Pair<
    lichen_kcore::inputipc::InputIpc<lichen_kcore::keymap::Badge, INPUT_CLIENTS>,
    lichen_kcore::svcpair::Pair<
        crate::prod::system::SystemHub,
        lichen_kcore::svcpair::Pair<
            crate::prod::dispsvc::Display,
            lichen_kcore::svcpair::Pair<crate::prod::blk::ColdBlk, crate::prod::appsecrets::SecretHub>,
        >,
    >,
>;
/// Processes that may use the input service at once.
#[cfg(all(feature = "esp32p4", not(feature = "check")))]
pub const INPUT_CLIENTS: usize = 8;
#[cfg(any(not(feature = "esp32p4"), feature = "check"))]
fn new_svc() -> Svc {
    Echo::new()
}
#[cfg(all(feature = "esp32p4", not(feature = "check")))]
fn new_svc() -> Svc {
    lichen_kcore::svcpair::Pair::new(
        lichen_kcore::inputipc::InputIpc::new(lichen_kcore::keymap::Badge),
        lichen_kcore::svcpair::Pair::new(
            crate::prod::system::SYSTEM_HUB,
            lichen_kcore::svcpair::Pair::new(
                crate::prod::dispsvc::new_display(),
                lichen_kcore::svcpair::Pair::new(crate::prod::blk::new(), crate::prod::appsecrets::SecretHub),
            ),
        ),
    )
}
/// Uninitialised in .bss (the router's const form is not all zero bytes, it would take 1.2 KB of the loaded image):
/// written at its first use.
static HUB: Global<core::mem::MaybeUninit<Hub>> = Global::new(core::mem::MaybeUninit::uninit());
static HUB_READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// # Safety
/// Core 0 only, and no other reference from `hub` live (each entry takes it once).
unsafe fn hub() -> &'static mut Hub {
    unsafe {
        let h = HUB.get();
        if !HUB_READY.load(core::sync::atomic::Ordering::Relaxed) {
            let p = h.as_mut_ptr();
            // SAFETY: the MaybeUninit's storage is valid for writes and nothing refers into it yet; field by field, so the
            // 1.2 KB router is never built on a stack (core 1's trap path can reach this, by the call graph at least).
            Router::init_at(core::ptr::addr_of_mut!((*p).router));
            core::ptr::addr_of_mut!((*p).svc).write(new_svc());
            HUB_READY.store(true, core::sync::atomic::Ordering::Relaxed);
        }
        // SAFETY: written above, or at an earlier first use.
        h.assume_init_mut()
    }
}

/// prod: only core 1 runs processes, so the mailbox way is the only one and the direct way is not built in.
#[cfg(feature = "esp32p4")]
const MAILBOX_ONLY: bool = cfg!(not(feature = "check"));

// ---- the client side (the hart that runs the processes) ----

/// What an IPC syscall did: an error now, or the caller waits for the router's answer (which may already have been
/// applied, on the direct way).
pub enum Done {
    Now(isize),
    Parked,
}

/// EP_CREATE, IPC_SEND/CALL/RECV/REPLY, SVC_CONNECT, EP_SIGNAL for process `cur`; None for any other call.
#[inline(never)]
#[optimize(speed)]
pub fn syscall(k: &mut Kernel, cur: usize, nr: usize, a: [usize; 6], obj: Option<Obj>) -> Option<Done> {
    let kind = match nr {
        sys::EP_CREATE => return Some(Done::Now(k.objects.ep_create(cur, &mut k.handles))),
        sys::IPC_SEND => CallKind::Send,
        sys::IPC_CALL => CallKind::Call,
        sys::IPC_RECV => CallKind::Recv,
        sys::IPC_REPLY => CallKind::Reply,
        sys::SVC_CONNECT => CallKind::Connect,
        sys::EP_SIGNAL => CallKind::Signal,
        _ => return None,
    };
    Some(match start(k, cur, kind, a, obj) {
        Ok(()) => Done::Parked,
        Err(e) => Done::Now(e),
    })
}

/// Decode and check, begin the call (moves and reservations), stage the bytes, send it.
fn start(k: &mut Kernel, cur: usize, kind: CallKind, a: [usize; 6], obj: Option<Obj>) -> Result<(), isize> {
    let (call, timeout) = decode(k, cur, kind, a, obj)?;
    if k.calls.busy(cur) {
        return Err(err::EAGAIN); // its bounce buffer is still lent (cannot happen: a caller with a call in flight is blocked)
    }
    let req = k.ipc.begin(cur, kind, &call, &mut k.handles, &mut k.objects)?;
    // a handle lent to this call takes its window with it (#626)
    crate::shm::sync(k);
    // `sync` may have ended `cur` (a view that could not take its windows back, rev-626r L2): the request still goes, so
    // the router answers it and the orphan's answer is let go, but an Ended process is never set Blocked
    let ended = !k.procs[cur].state.alive();
    let p = &k.procs[cur];
    let who = k.ipc.caller(cur, p.pid, &p.grant, call.ep);
    // SAFETY: `cur` has no call in flight (checked above, `begin` refuses a second), so this hart owns its buffer.
    let b = unsafe { bounce(cur) };
    if call.send_len != 0 {
        // SAFETY: the send range was checked against the caller's own regions in `decode` (In), len <= MSG_MAX.
        unsafe {
            core::ptr::copy_nonoverlapping(
                call.send_ptr as usize as *const u8,
                b.buf.as_mut_ptr(),
                call.send_len as usize,
            )
        };
    }
    (b.req, b.who, b.name) = (req.to_words(), who.to_words(), Some(k.procs[cur].name));
    // a poll never waits for a deadline: the router answers it at once
    let timeout = if call.poll { TIMEOUT_FOREVER } else { timeout };
    if !ended {
        k.objects.wait_remote(cur, timeout, crate::objects::now_us());
        k.procs[cur].state = State::Blocked;
    }
    submit(k, cur, req, who);
    Ok(())
}

/// The syscall's registers and descriptor as a checked `Call`, with its timeout.
fn decode(k: &Kernel, cur: usize, kind: CallKind, a: [usize; 6], obj: Option<Obj>) -> Result<(Call, u32), isize> {
    if kind == CallKind::Connect {
        return connect_args(k, cur, a, obj);
    }
    if kind == CallKind::Signal {
        // no descriptor and no wait: the router answers it at once
        return Ok((Call { ep: obj, badge: a[1] as u32, ..Call::default() }, TIMEOUT_FOREVER));
    }
    let at = if kind == CallKind::Reply { a[0] } else { a[1] };
    let d = desc_in(k, cur, at)?;
    let (s, heap) = (&k.procs[cur].slot, k.procs[cur].heap.block());
    let sends = kind != CallKind::Recv;
    let receives = matches!(kind, CallKind::Call | CallKind::Recv);
    if (sends && !user_buf(s, heap, d.send_ptr as usize, d.send_len as usize, Dir::In))
        || (receives && !user_buf(s, heap, d.recv_ptr as usize, d.recv_cap as usize, Dir::Out))
    {
        return Err(err::EFAULT);
    }
    if !sends && d.send_handle != 0 {
        return Err(err::EINVAL); // a receive moves nothing
    }
    let timeout = if receives { a[2] as u32 } else { TIMEOUT_FOREVER };
    let recv_cap = if receives { d.recv_cap } else { 0 };
    let call = Call {
        ep: obj,
        send_len: if sends { d.send_len } else { 0 },
        send_ptr: d.send_ptr,
        handle: d.send_handle,
        rights: d.send_rights,
        recv_ptr: d.recv_ptr,
        recv_cap,
        desc: at as u32,
        token: d.reply,
        poll: receives && timeout == TIMEOUT_POLL,
        ..Call::default()
    };
    Ok((call, timeout))
}

/// SVC_CONNECT(service, notify, bit): the argument rule, then the grant's services mask (deny by default: a process
/// without the service's bit is refused EPERM, before anything is asked of the router).
fn connect_args(k: &Kernel, cur: usize, a: [usize; 6], obj: Option<Obj>) -> Result<(Call, u32), isize> {
    calls::svc_connect_args(a[1] as u32, a[2] as u32)?;
    let service = u16::try_from(a[0]).map_err(|_| err::EINVAL)?;
    if service >= 32 || k.procs[cur].grant.services & 1 << service == 0 {
        return Err(err::EPERM);
    }
    let notify = obj.map(|n| (n, a[2] as u8));
    Ok((Call { service, notify, ..Call::default() }, TIMEOUT_FOREVER))
}

/// The caller's descriptor at `at`, copied in and decoded; it must lie in the caller's writable data (the out-words
/// go back there).
fn desc_in(k: &Kernel, cur: usize, at: usize) -> Result<IpcDesc, isize> {
    if !user_range(&k.procs[cur].slot, k.procs[cur].heap.block(), at, IpcDesc::SIZE, Dir::Out) {
        return Err(err::EFAULT);
    }
    let mut b = [0u8; IpcDesc::SIZE];
    // SAFETY: [at, at + SIZE) lies inside the caller's own data region (checked above), mapped RAM, non-empty.
    unsafe { core::ptr::copy_nonoverlapping(at as *const u8, b.as_mut_ptr(), b.len()) };
    IpcDesc::decode_in(&b).map_err(|e| e.errno())
}

/// Send place `cur`'s request the way this hart reaches the router.
fn submit(k: &mut Kernel, cur: usize, req: Req, who: Caller) {
    #[cfg(feature = "esp32p4")]
    if MAILBOX_ONLY || <crate::sched::Sup as crate::sched::Supervise>::forwards(k) {
        return crate::forward::ipc(k, cur);
    }
    direct(k, |hub, port| hub.router.request(cur, who, req, &mut hub.svc, port));
}

/// The router's answer to place `p` arrived (`live`: the call's process still runs; else it ended and the answer is
/// let go): commit what it carries, copy the reply and the out-words, wake the caller.
#[inline(never)]
#[optimize(speed)]
pub fn answered(k: &mut Kernel, p: usize, a: Answer) {
    let Some(x) = k.ipc.apply(p, a, &mut k.handles, &mut k.objects) else { return };
    if let Some((ptr, len)) = x.copy.filter(|c| c.1 != 0) {
        // SAFETY: the router never gives more than the receive capacity, and [ptr, ptr + cap) was checked against the
        // caller's data (Out) at its call; the process is alive and its slot unchanged. The bounce buffer is this
        // hart's again (the answer came). len <= MSG_MAX.
        unsafe {
            let b = bounce(p);
            core::ptr::copy_nonoverlapping(b.buf.as_ptr(), ptr as usize as *mut u8, (len as usize).min(MSG_MAX));
        }
    }
    if let Some(out) = x.out {
        // SAFETY: the descriptor [desc, desc + SIZE) was checked against the caller's data (Out) at its call.
        unsafe {
            core::ptr::copy_nonoverlapping(out.as_ptr(), (x.desc as usize + IpcDesc::IN_SIZE) as *mut u8, out.len())
        };
    }
    k.objects.remote_done(p);
    let q = &mut k.procs[p];
    if q.state == State::Blocked {
        q.ctx.regs[10] = x.a0 as usize;
        q.state = State::Ready;
    }
}

/// After every trap on the client hart (and in core 1's idle wait): send the cancels and notices that are owed, as
/// far as the way to the router has room. On the direct way they are handled at once.
#[optimize(speed)]
pub fn flush(k: &mut Kernel) {
    #[cfg(feature = "esp32p4")]
    if MAILBOX_ONLY || <crate::sched::Sup as crate::sched::Supervise>::forwards(k) {
        return crate::forward::ipc_notices(k);
    }
    loop {
        if let Some((p, tag, why)) = k.ipc.next_cancel() {
            k.ipc.sent(p);
            direct(k, |hub, port| hub.router.cancel(p, tag, why, &mut hub.svc, port));
        } else if let Some(p) = k.ipc.next_gone() {
            k.ipc.gone_sent(p);
            direct(k, |hub, port| hub.router.ended(p, &mut hub.svc, port));
        } else if let Some(n) = k.objects.peek_notice() {
            k.objects.ack_notice(n);
            direct(k, |hub, port| notice(hub, n, port));
        } else {
            // the direct way has no service loop: a deferred reply or signal is collected here, not at the next call (#753 L5)
            // (only with a connection: as `serve::poll`, a trap on a badge with no service stays as cheap as before)
            direct(k, |hub, port| {
                if hub.router.connections() != 0 || hub.router.signals_pending() {
                    hub.router.poll(&mut hub.svc, port);
                }
            });
            return;
        }
    }
}

fn notice(hub: &mut Hub, n: Notice, port: &mut impl Port) {
    match n {
        Notice::EpClosed(id) => hub.router.ep_closed(id, port),
        Notice::Disconnect(id) => hub.router.disconnect(id, &mut hub.svc, port),
        Notice::EpBind(id, bound) => hub.router.ep_bound(id, bound, port),
    }
}

/// A stage's bootstrap (#625): an endpoint of process `server` (its handle holds every endpoint right) and a SEND
/// handle to it in process `client`, the way a spawner hands a child its first handle. Both handle values, or None.
#[cfg(any(not(feature = "esp32p4"), all(feature = "check", not(feature = "check-a"))))]
pub fn pair(k: &mut Kernel, server: usize, client: usize) -> Option<(usize, usize)> {
    use lichen_abi::rights::{Kind, SEND};
    let e = k.objects.ep_create(server, &mut k.handles);
    let eo = k.handles.get(server, usize::try_from(e).ok()?)?;
    let d = k.objects.dup(server, eo, SEND, &mut k.handles);
    // the dup moves into the client's table: its reference goes with it
    let (o, slot) = k.handles.lend(server, usize::try_from(d).ok()?)?;
    k.handles.unreserve(server, slot);
    let r = k.handles.reserve(client)?;
    let c = k.handles.fill(client, r, Kind::Endpoint, o.rights, o.object, o.badge);
    Some((e as usize, usize::try_from(c).ok()?))
}

/// A connection's bit is signalled (decision 9).
pub fn signalled(k: &mut Kernel, conn: u32) {
    let mut m = crate::objects::Mach { procs: &mut k.procs, cancels: 0 };
    k.objects.conn_signal(conn, &mut m);
}

// ---- the direct way: the router on this hart ----

/// What the router asked for during one direct step, applied after it returned (never re-entering the router). The
/// answers wait in their places' bounce buffers (as on the mailbox way), only their order is kept here: a delivery's
/// receiver before its sender, so the receiver takes its reference before the sender's goes.
struct Direct {
    order: [u8; 2 * MAX_PROCS],
    signals: [u32; 4],
    n: usize,
    s: usize,
}

impl Port for Direct {
    fn copy(&mut self, from: usize, to: usize, len: usize) {
        copy(from, to, len);
    }
    fn buf(&mut self, p: usize) -> &mut [u8; MSG_MAX] {
        // SAFETY: place p's call is with the router (module doc), so the router's side owns its buffer now.
        unsafe { &mut bounce(p).buf }
    }
    fn answer(&mut self, p: usize, a: Answer) {
        // SAFETY: place p's call is with the router until this answer is applied (`direct`).
        unsafe { bounce(p) }.ans = a.to_words();
        if let Some(slot) = self.order.get_mut(self.n) {
            *slot = p as u8;
            self.n += 1;
        }
    }
    fn signal(&mut self, _p: usize, conn: u32) -> bool {
        match self.signals.get_mut(self.s) {
            Some(s) => {
                *s = conn;
                self.s += 1;
                true
            }
            None => false,
        }
    }
}

/// One router step on this hart, then its answers and signals applied, then whatever that owed, until all is quiet.
#[inline(never)]
fn direct(k: &mut Kernel, step: impl FnOnce(&mut Hub, &mut Direct)) {
    #[cfg(feature = "esp32p4")]
    if crate::smp::hartid() != 0 {
        crate::kprintln!("ipc: the direct way on a hart that is not the router's: halting");
        crate::platform::exit(4);
    }
    let mut d = Direct { order: [0; 2 * MAX_PROCS], signals: [0; 4], n: 0, s: 0 };
    // SAFETY: core 0, inside its own trap; the router's other user (core 0's service loop) does not run meanwhile.
    step(unsafe { hub() }, &mut d);
    for &p in &d.order[..d.n] {
        // SAFETY: the router answered place p in this step; the buffer is the client side's again.
        let a = Answer::from_words(unsafe { bounce(p as usize) }.ans);
        answered(k, p as usize, a);
    }
    for &c in &d.signals[..d.s] {
        signalled(k, c);
    }
}

/// `len` bytes from place `from`'s buffer to place `to`'s (the router's copy; both calls are with the router).
fn copy(from: usize, to: usize, len: usize) {
    if from == to || len == 0 {
        return;
    }
    // SAFETY: both places' calls are with the router, which owns both buffers now; two places never share one.
    unsafe {
        let src = bounce(from).buf.as_ptr();
        core::ptr::copy_nonoverlapping(src, bounce(to).buf.as_mut_ptr(), len.min(MSG_MAX));
    }
}

// ---- core 0: requests from core 1 (the mailbox way) ----

#[cfg(feature = "esp32p4")]
pub mod serve {
    //! Core 0's side of the mailbox way: `services` hands it core 1's OP_SYS IPC requests and OP_IPCN notices.
    use super::*;
    use crate::smp::{Link, Msg, OP_SIGNAL, OP_SYS, REPLY};
    use lichen_kcore::ipc::outbox::Outbox;

    /// Answers the full queue refused, sent again at the next poll, in the order the router gave them: once one
    /// waits, every later one waits behind it (rev-625b M1: a sender's answer overtaking its receiver's could drop a
    /// moved handle's last reference before the receiver took its own). Never dropped: one may carry a handle.
    static RETRY: Global<Outbox<Msg, MAX_PROCS>> = Global::new(Outbox::new());

    struct Mail<'a> {
        l: &'a mut Link,
    }
    impl Port for Mail<'_> {
        fn copy(&mut self, from: usize, to: usize, len: usize) {
            super::copy(from, to, len);
        }
        fn buf(&mut self, p: usize) -> &mut [u8; MSG_MAX] {
            // SAFETY: place p's call is with the router (core 0) until its answer.
            unsafe { &mut bounce(p).buf }
        }
        #[optimize(speed)]
        fn answer(&mut self, p: usize, a: Answer) {
            // SAFETY: as `buf`: the answer is written before the reply message hands the buffer back.
            let b = unsafe { bounce(p) };
            b.ans = a.to_words();
            let m = Msg { op: OP_SYS | REPLY, seq: b.seq, a: [p as u32, a.a0 as i32 as u32, 1, 0, 0, 0] };
            // SAFETY: core 0's service loop; the reference ends here.
            let retry = unsafe { RETRY.get() };
            let l = &mut *self.l;
            if !retry.send(m, |m| l.answer(m)) {
                // cannot happen: one answer per place in flight, MAX_PROCS slots
                crate::kprintln!("ipc: answer queue full: halting");
                crate::platform::exit(4);
            }
        }
        fn signal(&mut self, p: usize, conn: u32) -> bool {
            let m = Msg { op: OP_SIGNAL, seq: 0, a: [p as u32, conn, 0, 0, 0, 0] };
            self.l.send(m, crate::platform::hw::clint::mtime())
        }
    }

    /// Core 1's IPC request (OP_SYS with an IPC number; a[0] = place).
    #[optimize(speed)]
    pub fn request(l: &mut Link, m: Msg) {
        let p = m.a[0] as usize;
        if p >= MAX_PROCS {
            return;
        }
        // SAFETY: core 1 pushed `m` after writing the request into place p's buffer; it is core 0's until the answer.
        let b = unsafe { bounce(p) };
        b.seq = m.seq;
        let (who, req) = (Caller::from_words(b.who), Req::from_words(b.req));
        // SAFETY: core 0's service loop, the only user of the router there; the reference ends with this call.
        let hub = unsafe { hub() };
        let mut port = Mail { l };
        match req {
            Some(req) => hub.router.request(p, who, req, &mut hub.svc, &mut port),
            None => port.answer(p, Answer::err(err::EINVAL)),
        }
    }

    /// Core 1's OP_IPCN: a = [kind, x, y, z]: 1 cancel (place, tag, why), 2 endpoint closed (id), 3 disconnect (id),
    /// 4 a place's process ended (place).
    pub fn notice(l: &mut Link, m: Msg) {
        // SAFETY: as `request`.
        let hub = unsafe { hub() };
        let mut port = Mail { l };
        match m.a[0] {
            1 => hub.router.cancel(m.a[1] as usize, m.a[2], m.a[3] as i32 as isize, &mut hub.svc, &mut port),
            2 => super::notice(hub, Notice::EpClosed(m.a[1]), &mut port),
            3 => super::notice(hub, Notice::Disconnect(m.a[1]), &mut port),
            5 => super::notice(hub, Notice::EpBind(m.a[1], m.a[2] != 0), &mut port),
            4 => hub.router.ended(m.a[1] as usize, &mut hub.svc, &mut port),
            #[cfg(shm_palloc)]
            6 => crate::shm::serve_free(m.a[1]),
            _ => {}
        }
    }

    /// A start of service `service`'s process failed after the kernel bound it to endpoint `ep` (rev-634i2 L2,
    /// `reaper::start_bound`): the binding goes (only if still `ep`'s), its clients' calls end with EPIPE. Core 0.
    pub fn unbind(l: &mut Link, service: u16, ep: u32) {
        // SAFETY: as `request`.
        let hub = unsafe { hub() };
        let mut port = Mail { l };
        hub.router.unbind_service(service, ep, &mut hub.svc, &mut port);
    }

    /// The kernel binds service id `service` to endpoint `ep` of the process `pid` it started at place `place`
    /// (ADR-001 5.1). False: the id is bound already, or no such endpoint or place.
    #[cfg_attr(
        any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
        allow(dead_code)
    )]
    pub fn bind(service: u16, ep: u32, place: usize, pid: u32) -> bool {
        // SAFETY: as `request`: core 0's thread context, the reference ends with this call.
        unsafe { hub() }.router.bind_service(service, ep, place, pid)
    }

    /// `bind`, replacing a binding of `service` to another endpoint: that life ended (the caller's supervisor says
    /// so), its clients get EPIPE (`Router::unbind_service`), then the new endpoint is bound.
    #[cfg_attr(
        any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
        allow(dead_code)
    )]
    pub fn bind_replacing(l: &mut Link, service: u16, ep: u32, place: usize, pid: u32) -> bool {
        // SAFETY: as `request`.
        let hub = unsafe { hub() };
        let mut port = Mail { l };
        hub.router.bind_replacing(service, ep, place, pid, &mut hub.svc, &mut port)
    }

    /// Between mailbox polls: refused answers again, then the services' deferred replies and signals.
    #[optimize(speed)]
    pub fn poll(l: &mut Link) {
        // SAFETY: core 0's service loop; the reference ends with this call.
        unsafe { RETRY.get() }.flush(|m| l.answer(m));
        // nothing connected: no service can hold a call or want a signal, and core 0's wait loop stays as cheap as the
        // mailbox_rtt rows measured it
        if !HUB_READY.load(core::sync::atomic::Ordering::Relaxed) {
            return;
        }
        // SAFETY: as `request`.
        let hub = unsafe { hub() };
        if hub.router.connections() != 0 || hub.router.signals_pending() {
            hub.router.poll(&mut hub.svc, &mut Mail { l });
        }
    }

    /// Processes connected to the input service.
    #[cfg(all(feature = "esp32p4", not(feature = "check")))]
    pub fn input_clients() -> usize {
        if !HUB_READY.load(core::sync::atomic::Ordering::Relaxed) {
            return 0;
        }
        // SAFETY: as `request`.
        unsafe { hub() }.svc.a.clients()
    }

    /// The serve pass: the clock and the compositor's focus owner (a pid) in, hold-Esc out (true: the shell takes focus
    /// back), and every raw key event `next` yields fed to the service. Nothing happens before the first connection.
    #[cfg(all(feature = "esp32p4", not(feature = "check")))]
    pub fn input_pump(
        now_ms: u32,
        owner: Option<u32>,
        mut next: impl FnMut() -> Option<(lichen_kcore::input::Raw, bool)>,
    ) -> bool {
        if !HUB_READY.load(core::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        // SAFETY: as `request`.
        let hub = unsafe { hub() };
        let reclaim = hub.svc.a.update(now_ms, owner).reclaim;
        while let Some((e, used)) = next() {
            if used {
                hub.svc.a.feed_used(e);
            } else {
                hub.svc.a.feed(e);
            }
        }
        // The driver's queue was full at some point: a release may have been lost with the events it dropped.
        if crate::input::take_overflow() {
            hub.svc.a.keys_lost();
        }
        reclaim
    }

    /// The display service (#790) for the glue: `f` runs on it with the router's hub, core 0's thread context only. The
    /// hub is built on first use, so this builds it too.
    #[cfg(all(feature = "esp32p4", not(feature = "check")))]
    #[cfg_attr(
        any(feature = "test-apps", feature = "c6-dev", feature = "c6-link-bench", feature = "compositor-bench"),
        allow(dead_code)
    )]
    pub fn display<R>(f: impl FnOnce(&mut crate::prod::dispsvc::Display) -> R) -> R {
        // SAFETY: as `request`; the reference ends with `f`.
        f(&mut unsafe { hub() }.svc.b.b.a)
    }

    /// From the serve loop: the display service lands a flip and draws the diagnostics frame when due (#790). Nothing
    /// before the hub exists: no gfx has connected, so there is nothing to land.
    #[cfg(all(feature = "esp32p4", not(feature = "check")))]
    pub fn display_poll() {
        if HUB_READY.load(core::sync::atomic::Ordering::Relaxed) {
            // SAFETY: as `request`.
            lichen_kcore::dispsvc::Control::step(&mut unsafe { hub() }.svc.b.b.a);
        }
    }

    /// The framebuffer the kernel's status screen draws into: the buffer on the glass, while the kernel owns the screen
    /// (before gfx, and again after gfx failed); None while gfx owns it (#790). FB0 before the hub exists.
    #[cfg(all(feature = "esp32p4", not(feature = "check")))]
    pub fn kernel_screen() -> Option<usize> {
        if !HUB_READY.load(core::sync::atomic::Ordering::Relaxed) {
            return Some(0);
        }
        // SAFETY: as `request`.
        let d = &unsafe { hub() }.svc.b.b.a;
        lichen_kcore::dispsvc::Control::kernel_draws(d).then(|| lichen_kcore::dispsvc::Control::front(d))
    }

    /// A check stage is over (`services::settle`): every parked call is answered EPIPE (core 1 ignores the answers of
    /// a stage that ended), every connection closed, the echo service and the retries emptied.
    #[cfg(feature = "check")]
    pub fn settle(l: &mut Link) {
        // SAFETY: as `request`.
        let hub = unsafe { hub() };
        hub.router.reset(&mut hub.svc, &mut Mail { l });
        hub.svc = new_svc();
        // SAFETY: as `poll`.
        unsafe { *RETRY.get() = Outbox::new() };
    }
}
