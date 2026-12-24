//! App image loader. An image is linked for one slot (fixed addresses, see apps/app.ld.in) and starts with a header:
//! magic, ABI version, entry, heap start, image end. Everything in the header is checked against the slot before a
//! single byte is copied; a bad image is refused and nothing runs. The process's PMP view is planned here too (#617).
//!
//! PSRAM apps (#659 W2 A): core 0's reaper places, loads and views an image (`reaper::prepare`) and hands the result
//! over as a `Prepared`; `install` makes it a process. Before OP_PROCS core 0 installs straight into core 1's table;
//! later through `post` and OP_START, which core 1 takes in its trap path (`control`).
use crate::sched::{Kernel, Pcb, State};
use crate::trap::Context;
use lichen_kcore::grant::Grant;
use lichen_kcore::heap::Heap;

pub use lichen_kcore::image::{validate, LoadError, Slot, STACK_RESERVE};

// prod loads no L2MEM app since #659 W2 A (its apps are PSRAM ones, `install`); the check stages still do.
#[cfg_attr(not(feature = "check"), allow(dead_code))]
pub fn load(
    k: &mut Kernel,
    i: usize,
    name: &'static str,
    blob: &[u8],
    slot: Slot,
    args: [usize; 4],
    budget: Option<u32>,
) -> Result<(), LoadError> {
    // A live process is never overwritten (rev-624d L2), nor a place lent to a forwarded call of its last one.
    if k.procs[i].state.alive() || k.calls.busy(i) || k.ipc.busy(i) {
        return Err(LoadError::Busy);
    }
    let (entry, heap) = validate(blob, &slot)?;
    // validate refuses an image longer than its slot; checked again here, so a regression there is a refused image
    // and a FAIL row, never a wrapping length in the write_bytes below.
    let tail = slot.len.checked_sub(blob.len()).ok_or(LoadError::TooBig)?;
    // SAFETY: the slot regions are reserved for apps by the platform memory map and lie outside the kernel image;
    // task i is not running (the kernel runs), so nothing else accesses them now. Zeroing the whole data region
    // keeps a previous app's data from leaking to the next one.
    unsafe {
        core::ptr::copy_nonoverlapping(blob.as_ptr(), slot.text as *mut u8, blob.len());
        core::ptr::write_bytes((slot.text + blob.len()) as *mut u8, 0, tail);
        core::ptr::write_bytes(slot.data as *mut u8, 0, slot.data_len);
    }
    crate::platform::sync_icache(slot.text, slot.len);
    let mut ctx = Context::ZERO;
    ctx.pc = entry;
    ctx.regs[2] = slot.data + slot.data_len; // sp
    ctx.regs[10..14].copy_from_slice(&args);
    // The view is planned and checked here, once: a switch to this process only loads it (#617).
    let view = Some(crate::pmp::app_view(slot.text, slot.data, slot.len));
    // The slot's last view goes through the drop hook, never just overwritten (#664: its owner would stay ViewLive).
    crate::sched::drop_view(k, i);
    let abi = lichen_kcore::image::header_abi(blob).unwrap_or(0);
    k.procs[i] = Pcb {
        state: State::Ready,
        ctx,
        name,
        slot,
        view,
        heap: Heap::in_place(heap, slot.data, slot.data_len, STACK_RESERVE),
        budget,
        image_len: blob.len(),
        abi,
        ..Pcb::EMPTY
    };
    start(k, i, Grant::builtin());
    Ok(())
}

/// Process `i` was just written into its place: its pid (the place's next generation), its grant and the handle
/// quota that comes with it.
fn start(k: &mut Kernel, i: usize, grant: Grant) {
    k.procs[i].pid = k.pids.start(i);
    k.procs[i].grant = grant;
    // Nothing of the place's last process survives into this one, whatever path ended it (rev-624d L2).
    crate::objects::release(k, i);
    k.handles.set_limit(i, grant.limits.handles as usize);
    k.objects.set_system(i, grant.origin == lichen_abi::manifest::Origin::System);
    // its CPU share (#626): over it, it runs behind the processes still within theirs
    k.procs[i].share = lichen_kcore::account::Share::new(grant.limits.cpu_permille);
    // and a spinner that never waits is ended (#708)
    k.procs[i].cycle_budget = lichen_kcore::account::runaway_budget(grant.origin, 0);
}

/// A PSRAM process core 0 prepared (`reaper::prepare`): its place, entry, heap start, image length and its view, built
/// for hart 1 from the grants of its two blocks.
#[cfg(feature = "esp32p4")]
pub struct Prepared {
    pub name: &'static str,
    /// The image header's ABI version (PROC_INFO).
    pub abi: u32,
    /// Origin, caps and quotas, from the load origin and the manifest functions only (`lichen_kcore::grant`).
    pub grant: Grant,
    pub slot: Slot,
    pub entry: usize,
    /// In the data place, or the heap block core 0 took for a grant above the default (#750).
    pub heap: Heap,
    pub image_len: usize,
    pub view: lichen_kcore::view::View,
    /// A system service (`reaper::prepare_system`): `install` gives it a receive endpoint, its handle in a0.
    pub svc: bool,
}

/// Make `p` process `i`, Ready with `args` in a0..a3. Refused (and `p` handed back) while slot `i` holds a live process
/// or is lent to a forwarded call of its last one (#619). The slot's last view is dropped first (`drop_view`).
#[cfg(feature = "esp32p4")]
// The Prepared goes back to the caller on a refusal: its view must still reach `pmp::view_dropped` on its hart.
#[allow(clippy::result_large_err)]
pub fn install(k: &mut Kernel, i: usize, p: Prepared, args: [usize; 4]) -> Result<(), Prepared> {
    let svc = p.svc;
    if i >= crate::sched::MAX_PROCS || k.procs[i].state.alive() || k.calls.busy(i) || k.ipc.busy(i) {
        return Err(p);
    }
    // An SD app never takes a system place (#634: 0-7 are the core apps' and the services', `procman::SYSTEM_PLACES`).
    if !lichen_kcore::procman::may_install(p.grant.origin, i) {
        return Err(p);
    }
    crate::sched::drop_view(k, i);
    let mut ctx = Context::ZERO;
    ctx.pc = p.entry;
    ctx.regs[2] = p.slot.data + p.slot.data_len; // sp: the top of the data block (a system place's is its own size class, #789)
    ctx.regs[10..14].copy_from_slice(&args);
    k.procs[i] = Pcb {
        state: State::Ready,
        ctx,
        name: p.name,
        slot: p.slot,
        view: Some(p.view),
        heap: p.heap,
        image_len: p.image_len,
        abi: p.abi,
        psram: true,
        ..Pcb::EMPTY
    };
    start(k, i, p.grant);
    if svc && !give_receive_end(k, i) {
        // no endpoint left: the service ends at once and the supervisor counts it as a failed start
        crate::sched::end_proc(k, i, crate::sched::End::Killed);
    }
    // The slot may be the current one (its process just ended): its view must be loaded before U runs again.
    k.reload = true;
    Ok(())
}

/// A service's receive end (ADR-001 5.1): a fresh endpoint in process `i`'s table, its handle value in a0. The value
/// carries a generation, so it is not a constant: the process reads it from its first argument.
#[cfg(feature = "esp32p4")]
fn give_receive_end(k: &mut Kernel, i: usize) -> bool {
    let h = k.objects.ep_create(i, &mut k.handles);
    if h < 0 {
        return false;
    }
    k.procs[i].ctx.regs[10] = h as usize;
    true
}

/// The router id of the endpoint `install` gave service process `i`, and the process's pid: what core 0 binds the
/// service id to (`Router::bind_service`). None when the process has no such handle (it ended at once).
#[cfg(feature = "esp32p4")]
pub fn receive_end(k: &Kernel, i: usize) -> Option<(u32, u32)> {
    let o = k.handles.get(i, k.procs[i].ctx.regs[10])?;
    (o.kind == lichen_abi::rights::Kind::Endpoint).then(|| (k.objects.ep_id(o.object), k.procs[i].pid))
}

/// The hand-off cells, by core 1 process index (#659 W2 A): a `View` is neither Copy nor small, so it does not travel
/// in a message. Ownership moves with the messages, as the bounce buffers' does (forward.rs): core 0 owns cell `i`
/// until it pushes OP_START for it (release), core 1 from its pop (acquire) until its reply, core 0 again after it.
#[cfg(feature = "esp32p4")]
struct Handoff {
    /// Uninitialised in .bss (an `Option<Prepared>` table sat in .data: 1.8 KB of the loaded image); `full` says
    /// whether `p` holds a value.
    p: core::mem::MaybeUninit<Prepared>,
    full: bool,
}
#[cfg(feature = "esp32p4")]
static HANDOFF: [crate::global::Global<Handoff>; crate::sched::MAX_PROCS] =
    [const { crate::global::Global::new(Handoff { p: core::mem::MaybeUninit::uninit(), full: false }) };
        crate::sched::MAX_PROCS];

/// Core 0: put `p` in cell `i` before OP_START. Hands `p` back if the cell is taken (a start still in flight).
#[cfg(feature = "esp32p4")]
#[cfg_attr(feature = "check-a", allow(dead_code))]
#[allow(clippy::result_large_err)] // as `install`
pub fn post(i: usize, p: Prepared) -> Result<(), Prepared> {
    let Some(c) = HANDOFF.get(i) else { return Err(p) };
    // SAFETY: core 0 owns the cell between core 1's last reply for `i` and the next OP_START (see HANDOFF).
    let c = unsafe { c.get() };
    if c.full {
        return Err(p);
    }
    c.p.write(p);
    c.full = true;
    Ok(())
}

/// Hand-off cell `i`'s address, for the #623 hostile rows (address only; 0 past the table).
#[cfg(all(feature = "esp32p4", feature = "check", not(feature = "check-a")))]
pub fn handoff_addr(i: usize) -> usize {
    HANDOFF.get(i).map_or(0, |c| c as *const _ as usize)
}

/// Core 1, on OP_START: take cell `i`.
#[cfg(feature = "esp32p4")]
#[cfg_attr(feature = "check-a", allow(dead_code))]
fn take(i: usize) -> Option<Prepared> {
    // SAFETY: core 1 owns the cell from the OP_START pop until its reply (see HANDOFF).
    let c = unsafe { HANDOFF.get(i)?.get() };
    // SAFETY: `full` says `p` was written by `post` and not taken since.
    core::mem::take(&mut c.full).then(|| unsafe { c.p.assume_init_read() })
}

/// Core 1's trap path: the control requests core 0 queued (OP_START, OP_KILL, OP_SNAP; check-b adds OP_STOP). One
/// reply per request on the control queue; a reply the full queue refused is sent before the next request is taken.
#[cfg(feature = "esp32p4")]
#[cfg_attr(feature = "check-a", allow(dead_code))]
pub fn control(k: &mut Kernel) {
    use crate::smp::{self, Msg, REPLY};
    loop {
        // SAFETY: core 1's trap path; the mailbox loop holds no borrow meanwhile (it waits in the stage or never runs).
        let ends = unsafe { smp::c1() };
        if let Some(r) = k.ctl_out.take()
            && let Err(r) = ends.ctl_reply(r)
        {
            k.ctl_out = Some(r);
            return;
        }
        let Some(m) = ends.ctl_rx.pop() else { return };
        let a = request(k, m);
        k.ctl_out = Some(Msg { op: m.op | REPLY, seq: m.seq, a });
    }
}

/// One control request on core 1: the reply words.
#[cfg(feature = "esp32p4")]
#[cfg_attr(feature = "check-a", allow(dead_code))]
fn request(k: &mut Kernel, m: crate::smp::Msg) -> [u32; 6] {
    use crate::smp;
    use lichen_kcore::life::{CTL_BAD, CTL_BUSY, CTL_EMPTY, CTL_NOT_ALIVE, CTL_OK};
    let i = m.a[0] as usize;
    if i >= crate::sched::MAX_PROCS {
        // A snapshot of no process must not decode as one (review-659-2c L1: CTL_BAD == SNAP_READY).
        let code = if m.op == smp::OP_SNAP { lichen_kcore::life::SNAP_BAD } else { CTL_BAD };
        return [m.a[0], code, 0, 0, 0, 0];
    }
    let mut bound = (0u32, 0u32);
    let code = match m.op {
        smp::OP_START => match take(i) {
            None => CTL_EMPTY,
            Some(p) => match (p.svc, install(k, i, p, core::array::from_fn(|n| m.a[1 + n] as usize))) {
                (svc, Ok(())) => {
                    // a service's endpoint and pid go to core 0 in the reply, which binds its service id
                    if let (true, Some((ep, pid))) = (svc, receive_end(k, i)) {
                        bound = (ep, pid);
                    } else if !svc {
                        // an app has no endpoint; core 0 learns its pid for the proc service's SPAWN (#841, #634)
                        bound = (0, k.procs[i].pid);
                    }
                    // Code core 0 loaded since this hart last ran must be fetched fresh: core 0 synced both ICaches
                    // (`psram::load_image`), fence.i is the fetching hart's own.
                    // SAFETY: fence.i only orders this hart's instruction fetch after earlier stores.
                    unsafe { core::arch::asm!(".option push", ".option arch, +zifencei", "fence.i", ".option pop") };
                    CTL_OK
                }
                (_, Err(p)) => {
                    // Refused: its view still goes through this hart's drop hook, or the owner stays ViewLive and
                    // its blocks are never reaped.
                    k.reload = true;
                    crate::pmp::view_dropped(p.view);
                    CTL_BUSY
                }
            },
        },
        smp::OP_KILL if k.procs[i].state.alive() => {
            crate::sched::end_proc(k, i, crate::sched::End::Killed);
            CTL_OK
        }
        smp::OP_KILL => CTL_NOT_ALIVE,
        smp::OP_SNAP => return snap(k, i).encode(),
        #[cfg(feature = "check")]
        smp::OP_STOP => {
            k.stop = true;
            CTL_OK
        }
        _ => CTL_BAD,
    };
    [m.a[0], code, bound.0, bound.1, 0, 0]
}

#[cfg(feature = "esp32p4")]
#[cfg_attr(feature = "check-a", allow(dead_code))]
fn snap(k: &Kernel, i: usize) -> lichen_kcore::life::Snap {
    use lichen_kcore::life::{Snap, SNAP_BLOCKED, SNAP_ENDED, SNAP_FREE, SNAP_READY};
    let p = &k.procs[i];
    let state = match p.state {
        State::Free => SNAP_FREE,
        State::Ready => SNAP_READY,
        State::Blocked => SNAP_BLOCKED,
        State::Ended => SNAP_ENDED,
    };
    Snap { proc: i, state, ticks: p.ticks, syscalls: p.syscalls, cycles: p.meter.cycles() }
}
