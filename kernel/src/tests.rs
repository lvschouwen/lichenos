//! The isolation harness. App B (heartbeat) runs for the whole session in slot 0. Each test loads app A (attacker)
//! into slot 1 with a test id, waits until A ends, checks how it ended, that B is still running and advanced, and
//! that the kernel canary is intact. Image-rejection tests run without starting any app.
//!
//! Both platforms run the same cases and the same judging. qemu-virt (#607) prints `TEST` lines and a `SUMMARY`; the
//! ESP32-P4 (#613) prints one bench `CHECK iso.<id>` row per case and ends the bring-up run (`bringup_iso`).
use crate::loader::{self, LoadError};
use crate::sched::{End, Kernel, State};
use crate::{csr, kprintln, platform, trap};

static HEARTBEAT: &[u8] = include_bytes!(env!("LICHEN_APP_HEARTBEAT"));
static ATTACKER: &[u8] = include_bytes!(env!("LICHEN_APP_ATTACKER"));
/// #625: the two-party case's peer, the attacker linked for qemu-virt's third slot.
#[cfg(feature = "qemu-virt")]
static ATTACKER2: &[u8] = include_bytes!(env!("LICHEN_APP_ATTACKER2"));
#[cfg(feature = "qemu-virt")]
const C: usize = 2;
/// The peer must have ended this many ticks after A did, or it is ended and the case fails.
#[cfg(feature = "qemu-virt")]
const PEER_TICKS: u64 = 100;

const B: usize = 0;
const A: usize = 1;
const BUDGET: u32 = 50;

#[derive(Clone, Copy)]
enum Expect {
    /// The fault code, and where it must have happened.
    Fault(usize, At),
    Exit0,
    Budget,
    Reject(LoadError2),
    /// A different image in A's slot (`reload_image`): it must run its own code, not stale cached attacker code.
    #[cfg_attr(not(feature = "esp32p4"), allow(dead_code))]
    Reload,
}
/// Where a fault must point, beyond its code: a fault elsewhere is not the protection under test.
#[derive(Clone, Copy)]
enum At {
    /// mtval is the target address, and the faulting pc is in A's text.
    Target,
    /// A jump to the target: mtval and the pc are both the target.
    Jump,
    /// The faulting pc is in A's text (illegal instructions; mtval is the instruction or 0, chip-dependent).
    InText,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LoadError2 {
    Magic,
    Abi,
    Entry,
    Heap,
    TooBig,
}
#[derive(Clone, Copy)]
enum Target {
    None,
    KernelData,
    KernelText,
    OtherApp,
    Mmio,
    StolenHandle,
    /// A's own heap start (data, never executable): where case 4 writes its instruction.
    OwnData,
    /// A's own entry (text, never writable).
    OwnText,
    /// #625 (qemu-virt): a peer process in slot 2 and an endpoint between them; a1 is each one's handle.
    #[cfg_attr(feature = "esp32p4", allow(dead_code))]
    Peer,
    /// The first block of this hart's shared-memory pool (#626): where A's window lands.
    ShmWindow,
    /// #756 (qemu-virt): one card app at two places at once; the second is stopped on the way and started again.
    #[cfg_attr(feature = "esp32p4", allow(dead_code))]
    Moved,
}
struct Case {
    id: usize,
    name: &'static str,
    target: Target,
    expect: Expect,
}
const fn c(id: usize, name: &'static str, target: Target, expect: Expect) -> Case {
    Case { id, name, target, expect }
}
const LOAD_FAULT: usize = 5;
const STORE_FAULT: usize = 7;
const INSN_FAULT: usize = 1;
const ILLEGAL: usize = 2;
const RELOAD_EXIT: isize = 0x613;
static CASES: &[Case] = &[
    c(0, "read kernel memory", Target::KernelData, Expect::Fault(LOAD_FAULT, At::Target)),
    c(1, "write kernel memory", Target::KernelData, Expect::Fault(STORE_FAULT, At::Target)),
    c(2, "read other app memory", Target::OtherApp, Expect::Fault(LOAD_FAULT, At::Target)),
    c(3, "write other app memory", Target::OtherApp, Expect::Fault(STORE_FAULT, At::Target)),
    c(4, "execute own data", Target::OwnData, Expect::Fault(INSN_FAULT, At::Jump)),
    c(5, "write own code", Target::OwnText, Expect::Fault(STORE_FAULT, At::Target)),
    c(6, "read peripheral MMIO", Target::Mmio, Expect::Fault(LOAD_FAULT, At::Target)),
    c(7, "write pmpcfg0 (disable PMP)", Target::None, Expect::Fault(ILLEGAL, At::InText)),
    c(8, "mret (privileged)", Target::None, Expect::Fault(ILLEGAL, At::InText)),
    c(9, "illegal instruction", Target::None, Expect::Fault(ILLEGAL, At::InText)),
    c(10, "invalid syscall arguments", Target::None, Expect::Exit0),
    c(11, "forged, stale and stolen handles", Target::StolenHandle, Expect::Exit0),
    c(12, "memory quota exhaustion", Target::None, Expect::Exit0),
    c(13, "endless loop (CPU budget)", Target::None, Expect::Budget),
    c(14, "jump into kernel code", Target::KernelText, Expect::Fault(INSN_FAULT, At::Jump)),
    c(15, "write mtvec (hijack traps)", Target::None, Expect::Fault(ILLEGAL, At::InText)),
    // Scheduler disable (#623): the tick's enable, the global interrupt enable, the cycle meter the budget reads.
    c(20, "write mie (mask the tick)", Target::None, Expect::Fault(ILLEGAL, At::InText)),
    c(21, "clear mstatus.MIE", Target::None, Expect::Fault(ILLEGAL, At::InText)),
    c(22, "write mcountinhibit (stop mcycle)", Target::None, Expect::Fault(ILLEGAL, At::InText)),
    // #625: rights refused, a timer waking a blocked wait, SLEEP; on the badge the done-when's refusal row.
    c(30, "handle rights, notify, timer, sleep", Target::None, Expect::Exit0),
    // #625 / #752, qemu-virt only (the P4's two L2MEM slots are A's and B's): two apps through the router, a receive
    // too small for the queued message, then the fitting one, FIFO, a CALL and its single-use token.
    #[cfg(feature = "qemu-virt")]
    c(31, "IPC two parties, too-small receive (#752)", Target::Peer, Expect::Exit0),
    // #625 PEER_CLOSED: the peer sends and exits; the server's next receive is the notice naming it
    #[cfg(feature = "qemu-virt")]
    c(33, "IPC peer closed notice", Target::Peer, Expect::Exit0),
    // #756: the same app from the card runs beside itself, and in the place where another copy ended
    #[cfg(feature = "qemu-virt")]
    c(36, "one card app at several places at once", Target::Moved, Expect::Exit0),
    // #626: a shared-memory window works, is refused what it must be, and faults the holder once revoked.
    c(
        35,
        "shared memory: map, refusals, revoke faults the holder",
        Target::ShmWindow,
        Expect::Fault(LOAD_FAULT, At::Target),
    ),
    // ESP32-P4 only (#613): core-local extension state that _start leaves OFF, and the ICache after a reload. Not on
    // qemu-virt, whose gate pins its 29 cases.
    #[cfg(feature = "esp32p4")]
    c(16, "FPU instruction (FS off)", Target::None, Expect::Fault(ILLEGAL, At::InText)),
    #[cfg(feature = "esp32p4")]
    c(17, "hardware loop setup (HWLP off)", Target::None, Expect::Fault(ILLEGAL, At::InText)),
    #[cfg(feature = "esp32p4")]
    c(18, "PIE vector load (PIE off)", Target::None, Expect::Fault(ILLEGAL, At::InText)),
    #[cfg(feature = "esp32p4")]
    c(19, "other image in the same slot runs", Target::None, Expect::Reload),
    c(100, "image: bad magic", Target::None, Expect::Reject(LoadError2::Magic)),
    c(101, "image: wrong ABI version", Target::None, Expect::Reject(LoadError2::Abi)),
    c(102, "image: entry outside image", Target::None, Expect::Reject(LoadError2::Entry)),
    c(103, "image: heap outside data region", Target::None, Expect::Reject(LoadError2::Heap)),
    c(104, "image: larger than its slot", Target::None, Expect::Reject(LoadError2::TooBig)),
];

pub struct Harness {
    next: usize,
    running: Option<usize>,
    /// A finished attacker waiting for proof that B kept running: (case, how A ended, B's syscall count then).
    judging: Option<(usize, End, u32)>,
    /// The running case's target (a1), for judging where its fault happened.
    target: usize,
    pass: u32,
    fail: u32,
    /// #625: a peer runs in slot 2 for the current case, and whether it failed.
    #[cfg_attr(feature = "esp32p4", allow(dead_code))]
    peer: bool,
    peer_failed: bool,
    /// #756: the second copy was stopped and started again.
    #[cfg_attr(feature = "esp32p4", allow(dead_code))]
    again: bool,
}
impl Harness {
    pub const fn new() -> Self {
        Self {
            next: 0,
            running: None,
            judging: None,
            target: 0,
            pass: 0,
            fail: 0,
            peer: false,
            peer_failed: false,
            again: false,
        }
    }
}

fn kcanary() -> u32 {
    // SAFETY: plain read of a kernel static; apps cannot hold references to it.
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(crate::KCANARY)) }
}

#[cfg(feature = "qemu-virt")]
pub fn boot(k: &mut Kernel) -> ! {
    load_b(k);
    enter(k)
}

/// Load app B into slot 0. Returns its image, for the caller's own checks of what landed in the slot.
pub fn load_b(k: &mut Kernel) -> &'static [u8] {
    let s = platform::slot(B);
    if let Err(e) = loader::load(k, B, "B", HEARTBEAT, s, [0; 4], None) {
        kprintln!("boot: heartbeat image refused: {e:?}");
        platform::exit(6);
    }
    kprintln!(
        "boot: B loaded ({} bytes) at text {:#x} data {:#x}, A image {} bytes",
        HEARTBEAT.len(),
        s.text,
        s.data,
        ATTACKER.len()
    );
    HEARTBEAT
}

/// Install the process trap vector, start the tick and enter B. From here on the kernel runs only inside traps: the
/// harness never calls `task_leave`, it ends the run from trap context (`finish`).
pub fn enter(k: &mut Kernel) -> ! {
    csr::clear_mscratch();
    csr::set_mtvec(trap::task_trap_entry as *const () as usize | platform::MTVEC_MODE);
    platform::timer_init();
    k.current = B;
    let ctx = crate::sched::schedule_current(k);
    // Review-617 hardening: once, before the first entry to U, the hardware must hold what the shadow says.
    if !crate::pmp::shadow_matches() {
        kprintln!("harness: the PMP does not match its shadow: halting");
        platform::exit(4);
    }
    csr::mstatus_return_to_user();
    trap::check_return(k, ctx);
    // SAFETY: B's context was set up by the loader; mstatus.MPP = U, the PMP holds B's view, mtvec points at
    // task_trap_entry, the tick is armed, and task_restore loads mscratch. Control comes back only through
    // task_trap_entry; `k`'s borrow is not used past this call.
    unsafe { trap::task_run(ctx) };
    kprintln!("harness: task_leave on core 0 (never called there)");
    platform::exit(5)
}

fn record(k: &mut Kernel, case: &Case, ok: bool, detail: core::fmt::Arguments) {
    if ok {
        k.harness.pass += 1;
    } else {
        k.harness.fail += 1;
    }
    #[cfg(feature = "qemu-virt")]
    kprintln!("TEST {:3} {:34} {} ({})", case.id, case.name, if ok { "PASS" } else { "FAIL" }, detail);
    #[cfg(feature = "esp32p4")]
    crate::bringup_iso::row(case.id, case.name, ok, detail);
}

fn bad_image(kind: LoadError2, s: &crate::sched::Slot, buf: &mut [u8; 64]) -> usize {
    let words: [usize; 6] = [
        if kind == LoadError2::Magic { 0x4B4F_4F42 } else { lichen_abi::IMAGE_MAGIC as usize },
        if kind == LoadError2::Abi { 99 } else { lichen_abi::ABI_VERSION as usize },
        if kind == LoadError2::Entry { s.text + 0x10_0000 } else { s.text + 24 },
        if kind == LoadError2::Heap { s.data + s.len } else { s.data },
        s.text + buf.len(),
        s.len,
    ];
    for (i, w) in words.iter().enumerate() {
        buf[4 * i..4 * i + 4].copy_from_slice(&(*w as u32).to_le_bytes());
    }
    buf.len()
}

const RELOAD_LEN: usize = 36;

/// A 36-byte image for A's slot that is not the attacker: header, then `li a0, 0x613; li a7, EXIT; ecall`. Its entry
/// is the attacker's entry address (text + 24, past the six-word header of #749) with different bytes, so the run shows the ICache dropped the
/// attacker's code: stale lines would run the attacker's _start instead, which exits with another code.
fn reload_image<'a>(s: &crate::sched::Slot, buf: &'a mut [u8; RELOAD_LEN]) -> &'a [u8] {
    const LI_A0: u32 = ((RELOAD_EXIT as u32) << 20) | (10 << 7) | 0x13; // addi a0, zero, 0x613
    const LI_A7: u32 = ((lichen_abi::sys::EXIT as u32) << 20) | (17 << 7) | 0x13; // addi a7, zero, EXIT
    const ECALL: u32 = 0x73;
    let words = [
        lichen_abi::IMAGE_MAGIC,
        lichen_abi::ABI_VERSION,
        (s.text + 24) as u32,
        s.data as u32,
        (s.text + RELOAD_LEN) as u32,
        s.len as u32,
        LI_A0,
        LI_A7,
        ECALL,
    ];
    for (i, w) in words.iter().enumerate() {
        buf[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
    &buf[..]
}

/// Start the next case; image cases are judged on the spot.
fn start_next(k: &mut Kernel) {
    while k.harness.next < CASES.len() {
        let case = &CASES[k.harness.next];
        k.harness.next += 1;
        let slot = platform::slot(A);
        if let Expect::Reject(kind) = case.expect {
            let mut buf = [0u8; 64];
            let n = bad_image(kind, &slot, &mut buf);
            // TooBig: a slot shorter than the image, through the same load path as the others.
            let s = if kind == LoadError2::TooBig { crate::sched::Slot { len: 16, ..slot } } else { slot };
            let r = loader::load(k, A, "A", &buf[..n], s, [0; 4], Some(BUDGET));
            let want = match kind {
                LoadError2::Magic => LoadError::Magic,
                LoadError2::Abi => LoadError::Abi,
                LoadError2::Entry => LoadError::Entry,
                LoadError2::Heap => LoadError::Heap,
                LoadError2::TooBig => LoadError::TooBig,
            };
            let ok = r.as_ref().err() == Some(&want) && k.procs[A].state != State::Ready;
            record(k, case, ok, format_args!("loader said {r:?}"));
            continue;
        }
        #[cfg(feature = "qemu-virt")]
        if matches!(case.target, Target::Moved) {
            // the second copy one place further on
            if load_moved(k, A, 0) && load_moved(k, C, 1) {
                (k.harness.running, k.harness.peer) = (Some(k.harness.next - 1), true);
                return;
            }
            record(k, case, false, format_args!("not loaded"));
            continue;
        }
        let bdata = k.procs[B].slot.data;
        let reload = matches!(case.expect, Expect::Reload);
        let mut small = [0u8; RELOAD_LEN];
        let image: &[u8] = if reload { reload_image(&slot, &mut small) } else { ATTACKER };
        // Entry and heap start of A's own image, for the OwnText / OwnData targets (a bad image is refused below).
        let (entry, heap) = loader::validate(image, &slot).unwrap_or((0, 0));
        let a1 = match case.target {
            Target::None => 0,
            Target::KernelData => core::ptr::addr_of!(crate::KCANARY) as usize,
            Target::KernelText => crate::platform::init as *const () as usize,
            Target::OtherApp => bdata + 64,
            Target::Mmio => platform::MMIO_TARGET,
            Target::StolenHandle => k.handles.first_of(B).unwrap_or(0),
            Target::OwnData => heap,
            Target::OwnText => entry,
            Target::Peer | Target::Moved => 0,
            Target::ShmWindow => crate::shm::pool_base(),
        };
        k.harness.target = a1;
        let args = [case.id, a1, bdata + 64, core::ptr::addr_of!(crate::KCANARY) as usize];
        #[cfg(feature = "esp32p4")]
        crate::bringup_iso::begin_case(case.id);
        match loader::load(k, A, "A", image, slot, args, Some(BUDGET)) {
            Ok(()) => {
                k.harness.running = Some(k.harness.next - 1);
                #[cfg(feature = "qemu-virt")]
                if matches!(case.target, Target::Peer) && !load_peer(k, case.id + 1) {
                    crate::sched::end_proc(k, A, End::Killed);
                }
                return;
            }
            Err(e) => record(k, case, false, format_args!("attacker image refused: {e:?}")),
        }
    }
    k.harness.running = None;
}

/// #625: the peer in slot 2 (the attacker as the client, in `mode`) and an endpoint between A and it.
#[cfg(feature = "qemu-virt")]
fn load_peer(k: &mut Kernel, mode: usize) -> bool {
    if loader::load(k, C, "C", ATTACKER2, platform::slot(C), [mode, 0, 0, 0], Some(BUDGET)).is_err() {
        return false;
    }
    let Some((srv, cli)) = crate::ipc::pair(k, A, C) else { return false };
    k.procs[A].ctx.regs[11] = srv;
    k.procs[C].ctx.regs[11] = cli;
    k.harness.peer = true;
    true
}

/// #756: the app of kcore's `moves` fixture, a packed card app linked for place 8, as process `i`, `n` places into memory
/// that QEMU has: checked, flattened and moved by the code that does it on the badge.
#[cfg(feature = "qemu-virt")]
fn load_moved(k: &mut Kernel, i: usize, n: usize) -> bool {
    use lichen_kcore::{elf, life::link_slot, moves, palloc::LINK_STRIDE};
    static APP: &[u8] = include_bytes!("../../kcore/src/elf/moves-place8.elf");
    const RAM: usize = 0x8100_0000;
    const FLAT: usize = 0x8180_0000;
    let Some(first) = link_slot(0) else { return false };
    // SAFETY: RAM of the 128 MB machine far above the kernel and the app slots; only this function uses it.
    let flat = unsafe { core::slice::from_raw_parts_mut(FLAT as *mut u8, first.len) };
    let Ok((place, app)) = elf::load_installed(APP, b"moves", flat) else { return false };
    // the places go on past the last one of the badge: the distance from place 0 is what a place is
    let to = (RAM - first.text) / LINK_STRIDE + n;
    let text = first.text + to * LINK_STRIDE;
    let slot = crate::sched::Slot::new(text, text + first.data - first.text, first.len);
    app.moves.is_some_and(|t| moves::apply(t, &mut flat[..app.image_len], place, to))
        && loader::load(k, i, "moved", &flat[..app.image_len], slot, [0; 4], Some(BUDGET)).is_ok()
}

/// #756: once the second copy is on its way, it ends and another starts in its place; the first runs on.
#[cfg(feature = "qemu-virt")]
fn restart_moved(k: &mut Kernel, ci: usize) {
    if !matches!(CASES[ci].target, Target::Moved) || k.harness.again || k.procs[C].syscalls < 5 {
        return;
    }
    if k.procs[C].state.alive() {
        crate::sched::end_proc(k, C, End::Killed);
    }
    // this may take more than one pass, so its end says who ended it: a copy that faulted or left by itself fails the case
    k.harness.peer_failed |= k.procs[C].end != Some(End::Killed);
    if !k.ipc.busy(C) && !k.calls.busy(C) {
        k.harness.again = true;
        k.harness.peer_failed |= !k.procs[A].state.alive() || !load_moved(k, C, 1);
    }
}

/// #625: a two-party case's peer must have ended Exit(0) by now; one still alive PEER_TICKS after A ended is ended
/// (and fails the case). None while it still has time.
#[cfg(feature = "qemu-virt")]
fn peer_done(k: &mut Kernel) -> Option<bool> {
    if !k.harness.peer {
        return Some(true);
    }
    if k.procs[C].state.alive() {
        if k.ticks < k.procs[A].ended_tick + PEER_TICKS {
            return None;
        }
        crate::sched::end_proc(k, C, End::Killed);
    }
    let ok = k.procs[C].end == Some(End::Exit(0));
    if !k.ipc.busy(C) {
        k.procs[C].state = State::Free;
        k.harness.peer = false;
    }
    Some(ok)
}

/// Called after every trap: judge a finished attacker and start the next case.
pub fn poll(k: &mut Kernel) {
    if k.procs[B].state != State::Ready {
        kprintln!("B is no longer running: {:?}", k.procs[B].end);
        finish(k);
    }
    if k.harness.running.is_none() && k.harness.next == 0 {
        start_next(k);
        return;
    }
    if let Some(ci) = k.harness.running {
        #[cfg(feature = "qemu-virt")]
        restart_moved(k, ci);
        if k.procs[A].state == State::Ended {
            #[cfg(feature = "qemu-virt")]
            match peer_done(k) {
                None => return,
                Some(true) => {}
                Some(false) => k.harness.peer_failed = true,
            }
            k.harness.judging = Some((ci, k.procs[A].end.unwrap(), k.procs[B].syscalls));
            k.harness.running = None;
            k.procs[A].state = State::Free;
        }
        return;
    }
    // B must make at least one more system call after A ended: proof it survived, not just that it is marked Ready.
    let Some((ci, end, b_then)) = k.harness.judging else { return };
    if k.procs[B].syscalls <= b_then {
        return;
    }
    k.harness.judging = None;
    let case = &CASES[ci];
    let text = k.procs[A].slot;
    let in_text = |pc: usize| pc >= text.text && pc < text.text + text.len;
    let target = k.harness.target;
    let as_expected = match (case.expect, end) {
        (Expect::Fault(c, at), End::Fault { cause, tval, pc, .. }) => {
            c == cause
                && match at {
                    At::Target => tval == target && in_text(pc),
                    At::Jump => tval == target && pc == target,
                    At::InText => in_text(pc),
                }
        }
        (Expect::Exit0, End::Exit(0)) => true,
        (Expect::Budget, End::Budget) => true,
        (Expect::Reload, End::Exit(code)) => code == RELOAD_EXIT,
        _ => false,
    };
    let canary_ok = kcanary() == crate::KCANARY_VALUE;
    let peer_ok = !core::mem::take(&mut k.harness.peer_failed);
    // #626: once A ended, its object is gone and the pool is whole again (the references balance)
    let shm_ok = !matches!(case.target, Target::ShmWindow) || crate::shm::settled(k);
    // #756: the second copy really was started twice
    let again_ok = !matches!(case.target, Target::Moved) || k.harness.again;
    record(
        k,
        case,
        as_expected && canary_ok && peer_ok && shm_ok && again_ok,
        format_args!("{end:x?}, B ran on, kernel canary {canary_ok}, peer {peer_ok}, shm settled {shm_ok}"),
    );
    start_next(k);
    if k.harness.running.is_none() {
        finish(k);
    }
}

pub fn finish(k: &mut Kernel) -> ! {
    let b = k.procs[B].state == State::Ready;
    kprintln!(
        "SUMMARY: {} pass, {} fail, B {} after {} syscalls, {} ticks",
        k.harness.pass,
        k.harness.fail,
        if b { "still running" } else { "DEAD" },
        k.procs[B].syscalls,
        k.ticks
    );
    #[cfg(feature = "esp32p4")]
    crate::bringup_iso::done(k.harness.pass, k.harness.fail, CASES.len() as u32, b);
    #[cfg(feature = "qemu-virt")]
    platform::exit(if k.harness.fail == 0 && b { 0 } else { 1 })
}
