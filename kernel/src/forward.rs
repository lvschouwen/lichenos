//! Syscall forwarding, core 1's side (#619). A U process on core 1 makes a service syscall (WRITE today); core 1's
//! kernel checks the range (syscall.rs), copies the bytes into the process's bounce buffer here, sends OP_SYS to core
//! 0 and blocks the caller. Core 0's `services` answers on TO_C1; `drain` (after every trap on core 1, and in the
//! short wait below) makes the caller Ready with the result in a0. The queues and the bounce buffers are L2MEM; the only
//! hardware core 1 touches for a call is core 0's doorbell (`smp::ring`, #659 phase 2e).
//!
//! Fairness, the design:
//! - One call in flight per process (`Calls`): a blocked caller cannot trap again, so a flood is one request at a
//!   time, and TO_C0 never holds more than MAX_PROCS of them.
//! - A blocked caller does not run; the others do. A reply only makes the caller Ready, it does not preempt: the
//!   caller runs again at its next turn in the round robin. So a process that floods gets one call per turn at most,
//!   and gives up the rest of its turn with each call.
//! - The kernel's work for a call (trap, check, copy, push) is billed to the caller (`bill_service`), so a flood is
//!   metered and its cycle budget still ends it.
//! - Core 0 holds a WRITE while its console is short of room (`services`): the caller stays blocked, so the flood
//!   goes at the UART's rate (about 66 bytes per ms on the #619 bench) and never pushes the kernel's rows out of the log ring.
//! - Latency (check builds, whose core 0 polls in `Link::call`; prod sleeps on the doorbells instead, see `write`):
//!   when no other process can run,
//!   core 1 waits for the reply inside the trap for up to FAST_WAIT_US
//!   (`fast` in the counts) instead of switching to idle, which would leave the reply until the next tick. The wait
//!   is billed to the caller whether the reply came or not.
//! - A process that ends with a call in flight leaves its slot lent (`Calls::cancel`): core 0 may still read its
//!   bounce buffer, so no call begins there and nothing loads there until that call's reply or the stage end.
#[cfg(feature = "perf")]
use crate::global::Global;
use crate::platform::hw;
#[cfg(feature = "perf")]
use crate::sched::Samples;
use crate::sched::{Kernel, State, MAX_PROCS};
use crate::smp::{self, Msg, OP_SYS, REPLY};
use crate::smp::{OP_IPCN, OP_SIGNAL};
use crate::{csr, timebase};
use lichen_abi::{err, sys};
use lichen_kcore::account::bill_service;

/// How long core 1 waits in the trap for a reply when nothing else can run (check builds only, see `write`): a few round trips (the #619 bench measured
/// a forwarded WRITE at 30.7 us median, 32.7 us p95 at 40 MHz), so a reply core 0 holds back does not keep the trap
/// (and core 1's tick) waiting; that call is answered at a later trap instead. The spin is billed to the caller.
const FAST_WAIT_US: u64 = 50;

/// The bounce buffers moved to `ipc` (#625): WRITE and IPC share one per place, with the same ownership rule.
pub use crate::ipc::bounce;

/// Round-trip latency samples on core 1: trap entry stamp of the call to the caller's resume with its result.
#[cfg(feature = "perf")]
pub struct FwdPerf {
    /// Answered while the caller waited in the trap (nothing else could run).
    pub fast: Samples,
    /// Answered while other processes ran: the caller resumed at its next turn.
    pub slow: Samples,
}
#[cfg(feature = "perf")]
static PERF: Global<FwdPerf> = Global::new(FwdPerf { fast: Samples::new(), slow: Samples::new() });

/// Core 1's samples.
///
/// # Safety
/// Core 1's trap path during a stage, or core 0 while core 1 waits in its mailbox loop (before OP_PROCS, after its
/// reply); no other live reference.
#[cfg(feature = "perf")]
pub unsafe fn perf() -> &'static mut FwdPerf {
    unsafe { PERF.get() }
}

/// WRITE from process `cur` on core 1, its range already checked. Returns whether the caller gives up the CPU.
pub fn write(k: &mut Kernel, cur: usize, ptr: usize, len: usize) -> bool {
    let Some(seq) = k.calls.begin_bounded(cur, now_ms()) else {
        // Cannot happen (a blocked caller does not trap): refuse rather than overwrite a buffer core 0 may be reading.
        k.procs[cur].ctx.regs[10] = err::EAGAIN as usize;
        return false;
    };
    // SAFETY: `cur` has no call in flight (begin above), so core 1 owns its bounce buffer.
    let b = unsafe { bounce(cur) };
    // SAFETY: 0 < len <= WRITE_MAX (dispatch answers an empty WRITE itself and never forwards it), and [ptr, ptr + len)
    // lies inside the caller's own slot (checked by dispatch), mapped L2MEM: a valid, non-null source.
    unsafe { core::ptr::copy_nonoverlapping(ptr as *const u8, b.buf.as_mut_ptr(), len) };
    b.name = Some(k.procs[cur].name);
    b.len = len;
    let m = Msg { op: OP_SYS, seq, a: [cur as u32, sys::WRITE as u32, len as u32, 0, 0, 0] };
    // SAFETY: core 1's trap path during a stage; the mailbox loop holds no borrow meanwhile.
    if unsafe { smp::c1() }.send(m).is_err() {
        k.calls.withdraw(cur);
        k.fwd.refused += 1;
        k.procs[cur].ctx.regs[10] = err::EAGAIN as usize;
        return false;
    }
    k.fwd.sent += 1;
    note_forwards(k);
    let p = &mut k.procs[cur];
    p.state = State::Blocked;
    p.call_entry = p.ctx.entry_cycle as u32;
    p.call_woken = false;
    bill_service(&mut p.meter, &mut k.kernel_time, csr::mcycle() as u32);
    wait_fast(k, cur)
}

/// SHM_CREATE of process `cur` on core 1 (#792): the block of `size` bytes (the rounded, NAPOT size) is core 0's palloc to
/// give. `Some(gave_up)`: it left (the caller blocks; `gave_up` false when the answer came in the trap already, check
/// builds); None: the queue to core 0 is full, nothing was sent.
#[cfg(shm_palloc)]
pub fn shm_create(k: &mut Kernel, cur: usize, size: u32) -> Option<bool> {
    let seq = k.calls.begin_bounded(cur, now_ms())?;
    let m = Msg { op: OP_SYS, seq, a: [cur as u32, sys::SHM_CREATE as u32, size, 0, 0, 0] };
    // SAFETY: core 1's trap path during a stage; the mailbox loop holds no borrow meanwhile.
    if unsafe { smp::c1() }.send(m).is_err() {
        k.calls.withdraw(cur);
        k.fwd.refused += 1;
        return None;
    }
    k.fwd.sent += 1;
    note_forwards(k);
    let p = &mut k.procs[cur];
    p.state = State::Blocked;
    p.call_entry = p.ctx.entry_cycle as u32;
    p.call_woken = false;
    bill_service(&mut p.meter, &mut k.kernel_time, csr::mcycle() as u32);
    Some(wait_fast(k, cur))
}

/// Hand an SHM block back to core 0 (OP_IPCN kind 6, the palloc token): true when it is queued, false when the queue has
/// no room above the notice reserve (the caller asks again later). Core 1's trap path.
#[cfg(shm_palloc)]
pub fn shm_free(token: u32) -> bool {
    // SAFETY: core 1's trap path; the borrow ends with this statement.
    let c = unsafe { smp::c1() };
    c.notice_room() != 0 && c.send(Msg { op: OP_IPCN, seq: 0, a: [6, token, 0, 0, 0, 0] }).is_ok()
}

/// The call of `cur` left for core 0: in a check build with nothing else to run, wait for its reply in the trap a
/// little (`FAST_WAIT_US`). Returns whether the caller gives up the CPU (no reply yet).
#[optimize(speed)]
fn wait_fast(k: &mut Kernel, cur: usize) -> bool {
    // prod (#659, review M2): no spin. The push above rang core 0's doorbell, which ends its `wfi` in `serve` at once;
    // its reply rings core 1's, which ends the `wfi` in `nothing_runnable` (`sched::wait_ready`). So the caller
    // blocks and core 1 sleeps for the round trip instead of spinning through it (phase 2e).
    if others_ready(k, cur) || !cfg!(feature = "check") {
        return true;
    }
    let deadline = hw::clint::mtime() + timebase::us_to_ticks(FAST_WAIT_US);
    while hw::clint::mtime() < deadline {
        drain(k);
        if k.procs[cur].state == State::Ready {
            k.procs[cur].call_woken = false;
            k.fwd.fast += 1;
            let c = (csr::mcycle() as u32).wrapping_sub(k.procs[cur].call_entry);
            note(&mut k.procs[cur], c);
            // SAFETY: core 1's trap path, the only reference.
            #[cfg(feature = "perf")]
            if sampled(cur) {
                unsafe { perf() }.fast.push(c);
            }
            return false;
        }
        if others_ready(k, cur) {
            break;
        }
    }
    // No reply in time: the spin was for this caller, so it is the caller's (review M1), not the kernel's.
    let p = &mut k.procs[cur];
    bill_service(&mut p.meter, &mut k.kernel_time, csr::mcycle() as u32);
    true
}

/// Only this place's round trips are sampled (#625 `ipc.app`: the client's, not the server's); usize::MAX: all. Set
/// by core 0 before OP_PROCS, read by core 1 during the stage.
#[cfg(feature = "perf")]
static SAMPLE_ONLY: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(usize::MAX);
#[cfg(all(feature = "perf", feature = "check", not(feature = "check-a")))]
pub fn sample_only(p: Option<usize>) {
    SAMPLE_ONLY.store(p.unwrap_or(usize::MAX), core::sync::atomic::Ordering::Release);
}
#[cfg(feature = "perf")]
fn sampled(i: usize) -> bool {
    let s = SAMPLE_ONLY.load(core::sync::atomic::Ordering::Acquire);
    s == usize::MAX || s == i
}

/// One finished call of `p`: its round trip in cycles.
fn note(p: &mut crate::sched::Pcb, cycles: u32) {
    p.call_n += 1;
    p.call_max = p.call_max.max(cycles);
}

/// Another process (not idle) could run now.
fn others_ready(k: &Kernel, cur: usize) -> bool {
    (0..MAX_PROCS).any(|i| i != cur && Some(i) != k.idle && k.procs[i].state == State::Ready)
}

/// Take every reply core 0 sent: each wakes its caller with the result in a0. A reply for no call in flight (its
/// process ended, or a stale seq) is counted and dropped. Core 1's trap path only.
pub fn drain(k: &mut Kernel) {
    drain_replies(k);
    note_forwards(k);
}

/// Tell the health watch which bounded forward is oldest (#676 L3): a lost one stops core 1's heartbeat.
pub fn note_forwards(k: &Kernel) {
    #[cfg(all(feature = "esp32p4", not(feature = "check")))]
    crate::health::forward_pending(k.calls.oldest_bounded());
    #[cfg(not(all(feature = "esp32p4", not(feature = "check"))))]
    let _ = k;
}

fn now_ms() -> u64 {
    lichen_kcore::timebase::ticks_to_us(crate::platform::hw::clint::mtime(), crate::timebase::hz()) / 1000
}

#[optimize(speed)]
fn drain_replies(k: &mut Kernel) {
    loop {
        // SAFETY: core 1's trap path during a stage; the borrow ends with this statement.
        let Some(r) = (unsafe { smp::c1() }).rx.pop() else { return };
        let i = r.a[0] as usize;
        if r.op == OP_SIGNAL {
            crate::ipc::signalled(k, r.a[1]);
            continue;
        }
        if r.op != OP_SYS | REPLY {
            k.calls.stale = k.calls.stale.saturating_add(1);
            continue;
        }
        // an SHM_CREATE answer (#792): the block (or the error) finishes the create, for a live creator or an ended one
        // (an SHM answer carries the call number in a[4]: serve_create marks it)
        #[cfg(shm_palloc)]
        if r.a[4] == sys::SHM_CREATE as u32 {
            // matched by process and sequence: a live creator's call, or an ended creator's lent slot
            let creating = k.objects.shm.creating(i).is_some();
            let matched = if creating { k.calls.finish(i, r.seq) } else { None };
            match lichen_kcore::shm::answered(creating, matched, r.a[1] as i32 as isize) {
                lichen_kcore::shm::Answered::Finish { live } => {
                    crate::shm::finished(k, i, r.a[1] as i32 as isize, r.a[2], r.a[3], live)
                }
                // a block that matches no create (a late answer, or a newer create is in flight): it goes back
                lichen_kcore::shm::Answered::Stray => crate::shm::stray_block(r.a[2]),
                lichen_kcore::shm::Answered::Stale => k.calls.stale = k.calls.stale.saturating_add(1),
            }
            continue;
        }
        // an IPC answer (#625): live or an ended process's, it is applied (or let go) from the bounce buffer
        if k.ipc.in_flight(i) {
            if let Some(_live) = k.calls.finish(i, r.seq) {
                // SAFETY: the reply handed place i's buffer back to core 1.
                let a = lichen_kcore::ipc::Answer::from_words(unsafe { bounce(i) }.ans);
                crate::ipc::answered(k, i, a);
                k.procs[i].call_woken = k.procs[i].state == State::Ready;
            }
            continue;
        }
        if !k.calls.complete(i, r.seq) {
            continue;
        }
        let p = &mut k.procs[i];
        if p.state == State::Blocked {
            p.ctx.regs[10] = r.a[1] as i32 as isize as usize;
            p.state = State::Ready;
            p.call_woken = true;
        }
    }
}

/// An IPC call of process `cur` to the router on core 0 (#625): its request is in its bounce buffer; begin a call in
/// flight and push OP_SYS. A full queue answers EAGAIN on the spot (through `ipc::answered`, so a lent handle comes
/// back), as for WRITE.
#[optimize(speed)]
pub fn ipc(k: &mut Kernel, cur: usize) {
    let Some(seq) = k.calls.begin(cur) else {
        let a = lichen_kcore::ipc::Answer { a0: err::EAGAIN, returned: true, ..Default::default() };
        return crate::ipc::answered(k, cur, a);
    };
    let m = Msg { op: OP_SYS, seq, a: [cur as u32, sys::IPC_CALL as u32, 0, 0, 0, 0] };
    // SAFETY: core 1's trap path during a stage; the mailbox loop holds no borrow meanwhile.
    if unsafe { smp::c1() }.send(m).is_err() {
        k.calls.withdraw(cur);
        k.fwd.refused += 1;
        let a = lichen_kcore::ipc::Answer { a0: err::EAGAIN, returned: true, ..Default::default() };
        return crate::ipc::answered(k, cur, a);
    }
    k.fwd.sent += 1;
    let p = &mut k.procs[cur];
    p.call_entry = p.ctx.entry_cycle as u32;
    p.call_woken = false;
    bill_service(&mut p.meter, &mut k.kernel_time, csr::mcycle() as u32);
    wait_fast(k, cur);
}

/// Tags an ended place in `ipc_notices`.
const GONE: usize = 1 << 16;

/// The cancels and notices core 0's router is owed, as OP_IPCN, while TO_C0 has room (the rest at the next trap).
pub fn ipc_notices(k: &mut Kernel) {
    loop {
        // SAFETY: core 1's trap path; the borrow ends with this statement.
        if unsafe { smp::c1() }.notice_room() == 0 {
            return;
        }
        let m = if let Some((p, tag, why)) = k.ipc.next_cancel() {
            (Msg { op: OP_IPCN, seq: 0, a: [1, p as u32, tag, why as i32 as u32, 0, 0] }, Ok(p))
        } else if let Some(p) = k.ipc.next_gone() {
            (Msg { op: OP_IPCN, seq: 0, a: [4, p as u32, 0, 0, 0, 0] }, Ok(p | GONE))
        } else if let Some(n) = k.objects.peek_notice() {
            let a = match n {
                lichen_kcore::objects::Notice::EpClosed(id) => [2, id, 0, 0, 0, 0],
                lichen_kcore::objects::Notice::Disconnect(id) => [3, id, 0, 0, 0, 0],
                lichen_kcore::objects::Notice::EpBind(id, bound) => [5, id, bound as u32, 0, 0, 0],
            };
            (Msg { op: OP_IPCN, seq: 0, a }, Err(n))
        } else {
            return;
        };
        // SAFETY: core 1's trap path; the mailbox loop holds no borrow meanwhile.
        if unsafe { smp::c1() }.send(m.0).is_err() {
            return;
        }
        match m.1 {
            Ok(p) if p & GONE != 0 => k.ipc.gone_sent(p & !GONE),
            Ok(p) => k.ipc.sent(p),
            Err(n) => k.objects.ack_notice(n),
        }
    }
}

/// `sched::resume` hands the CPU to process `i` at `now`: if a reply woke it while others ran, that call's round trip
/// ends here.
pub fn resumed(k: &mut Kernel, i: usize, now: u32) {
    let p = &mut k.procs[i];
    if p.call_woken {
        p.call_woken = false;
        k.fwd.slow += 1;
        let c = now.wrapping_sub(p.call_entry);
        note(p, c);
        // SAFETY: core 1's trap path (resume runs inside on_trap), the only reference.
        #[cfg(feature = "perf")]
        if sampled(i) {
            unsafe { perf() }.slow.push(c);
        }
    }
}
