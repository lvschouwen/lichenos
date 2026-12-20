//! ESP32-P4 M-mode trap handling and the core 0 tick (#612 checkpoint 1, increment 1).
//!
//! The kernel takes M-mode interrupts only inside `wait_irq`'s window (MIE set for one wfi), so no `&mut` to kernel
//! state is ever live when the handler runs, and the handler cannot nest (the CPU clears MIE on entry; a fault inside
//! the handler goes to `nested_fault`, see boot_esp32p4.S).
//!
//! A synchronous exception can come from anywhere, also from code holding the console ring, so the fatal paths switch
//! the console to its raw ring-free mode (`platform::enter_fatal`) before they print. Exceptions are fatal (dump,
//! END fatal), except one the bring-up arms on purpose with `expect_fault`: that one is
//! dumped through the same path, recorded, and skipped, so the bench sees a real dump and the run still ends cleanly.
use crate::global::Global;
use crate::platform::{self, hw};
use crate::{kcheck, kprintln};
use lichen_kcore::check::Verdict;
use lichen_kcore::timebase::{self, Epoch};
use lichen_kcore::trap::{self, Cause, PeriodStats};

/// The caller-saved registers trap_entry stores, in its order, then the interrupted sp.
#[repr(C)]
pub struct Frame {
    pub ra: usize,
    pub t: [usize; 3],
    pub a: [usize; 8],
    pub t3_6: [usize; 4],
    pub sp: usize,
}
const _: () = assert!(core::mem::size_of::<Frame>() == 68);

pub struct Tick {
    pub period: u64,
    pub cmp: u64,
    pub target: u32,
    pub stats: PeriodStats,
}

#[derive(Clone, Copy)]
pub struct Caught {
    pub cause: u32,
    pub epc: u32,
    pub tval: u32,
}

/// What one U run did (`run_u`).
#[derive(Clone, Copy, Default)]
pub struct URun {
    pub echoes: u32,
    pub preempts: u32,
    /// a0 of the exit ecall, if the run ended with one.
    pub exit: Option<usize>,
    /// The exception that ended the run otherwise.
    pub fault: Option<Caught>,
    /// The run was still going at its deadline (`RUN_LIMIT_US`) and was ended by the tick (review L-b, #617).
    pub timed_out: bool,
}

struct State {
    tick: Option<Tick>,
    /// Some while a U run is in progress.
    user: Option<URun>,
    /// The mtime at which the U run in progress is ended by the next tick.
    user_deadline: Option<u64>,
    /// Set by `expect_fault`: the next exception at this pc is recorded and skipped instead of ending the run.
    expect_pc: Option<u32>,
    /// Bytes after `expect_pc` where a late (imprecise) bus fault of the load at `expect_pc` may land; resumed there
    /// (#622). Only a load-access fault with mtval = `expect_addr` counts (review-622 A6).
    expect_span: u32,
    expect_addr: u32,
    caught: Option<Caught>,
    stray: u32,
}

/// One per hart (#612 checkpoint 3), each touched only by its own hart: by its handler and by its kernel code with
/// MIE clear (see the module invariant). The tick, U run and fault state are per core like the CLINT compare, the
/// CLIC and mscratch they go with.
static STATE: [Global<State>; 2] = [const {
    Global::new(State {
        tick: None,
        user: None,
        user_deadline: None,
        expect_pc: None,
        expect_span: 0,
        expect_addr: 0,
        caught: None,
        stray: 0,
    })
}; 2];

/// This hart's State.
///
/// # Safety
/// As `Global::get`, for this hart's instance: no other live reference to it.
unsafe fn state() -> &'static mut State {
    unsafe {
        // mhartid is 0 or 1 on the P4 (_start and _start1 park anything else before Rust runs).
        STATE[crate::smp::hartid() & 1].get()
    }
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    hw::trap::irq_disable();
    // SAFETY: MIE is clear here and this hart's handler is not running (it never calls `with`), so this is the only
    // &mut to this hart's State; the other hart only uses its own.
    f(unsafe { state() })
}

/// Configure CLINT + CLIC line 7 for a periodic tick and arm the first deadline. Returns the threshold read back.
pub fn tick_start(period: u64, target: u32) -> u32 {
    hw::clint::disarm();
    hw::clic::configure(trap::IRQ_MTIMER as usize, hw::clic::ATTR_M_LEVEL, hw::clic::CTL_MAX);
    let thresh = hw::clic::set_threshold(0);
    let cmp = hw::clint::mtime() + period;
    with(|s| s.tick = Some(Tick { period, cmp, target, stats: PeriodStats::new() }));
    hw::clint::set_cmp(cmp);
    hw::clic::set_enabled(trap::IRQ_MTIMER as usize, true);
    thresh
}

/// A clock change (`timebase::switch`, #655): this hart's tick period in ticks of the new rate, its pending compare
/// and the U-run deadline moved to the same wall time (one that passed during the switch fires once, at once), and
/// the tick's gap statistics restarted (they were in ticks of the old rate).
pub fn clock_changed(old: &Epoch, new: &Epoch) {
    let cmp = with(|s| {
        s.user_deadline = s.user_deadline.map(|d| old.rearm(new, d));
        let t = s.tick.as_mut()?;
        t.period = timebase::rescale(t.period, old.hz, new.hz).max(1);
        t.cmp = old.rearm(new, t.cmp);
        t.stats.rebase();
        // A finished tick stays disarmed (or on the U deadline, which no U run holds during a switch).
        (t.stats.count < t.target).then_some(t.cmp)
    });
    if let Some(c) = cmp {
        hw::clint::set_cmp(c);
    }
}

pub fn tick_stop() -> Option<Tick> {
    hw::clic::set_enabled(trap::IRQ_MTIMER as usize, false);
    hw::clint::disarm();
    with(|s| s.tick.take())
}

pub fn tick_count() -> u32 {
    with(|s| s.tick.as_ref().map_or(0, |t| t.stats.count))
}

/// Sleep until an interrupt is pending, then take it in a window with MIE set. wfi wakes on a pending enabled CLIC
/// line with MIE clear (bench, increment 1), so the interrupt is never taken mid-way through kernel code.
pub fn wait_irq() {
    hw::trap::irq_disable();
    hw::trap::wfi();
    // SAFETY: no reference into STATE (or any Global the handler uses) is live here; `with` borrows end before it.
    unsafe { hw::trap::irq_enable() };
    hw::trap::irq_disable();
}

pub fn stray_irqs() -> u32 {
    with(|s| s.stray)
}

/// The next exception at `pc` is dumped, recorded and skipped (pc += 4) instead of ending the run.
pub fn expect_fault(pc: u32) {
    expect_fault_span(pc, 0, 0)
}
/// `expect_fault`, also accepting a load-access fault at `addr` anywhere in the `span` bytes after `pc` (an M load of
/// a clock-gated block faults a few instructions late on the P4, #622): there the run resumes at the faulting pc.
pub fn expect_fault_span(pc: u32, span: u32, addr: u32) {
    with(|s| {
        s.expect_pc = Some(pc);
        s.expect_span = span;
        s.expect_addr = addr;
        s.caught = None;
    });
}
pub fn take_caught() -> Option<Caught> {
    with(|s| {
        s.expect_pc = None;
        s.expect_span = 0;
        s.caught.take()
    })
}

/// The fault dump: mcause decoded, mepc, mtval, mstatus, mintstatus and the AXI ICM address-hole record.
fn dump(tag: &str, mcause: u32, c: Cause) {
    let icm = hw::trap::icm_record();
    kprintln!(
        "{tag} mcause={mcause:#010x} ({} code {} mpp {} mpil {}) mepc={:#010x} mtval={:#010x} mstatus={:#010x} \
         mintstatus={:#010x}",
        if c.interrupt { "irq" } else { trap::exception_name(c.code) },
        c.code,
        c.mpp,
        c.mpil,
        hw::trap::mepc(),
        hw::trap::mtval(),
        hw::trap::mstatus(),
        hw::trap::mintstatus(),
    );
    kprintln!(
        "{tag} icm int_raw={:#010x} cpu_hole_addr={:#010x} cpu_hole_info={:#010x}",
        icm.int_raw,
        icm.cpu_hole_addr,
        icm.cpu_hole_info
    );
    // #684: a DMA master's hole (the scan-out DMA reading where it may not). Raw fields only: the meaning of b8 and the
    // id's nibble order are bench-owed (review-684 L3, platform `icm`).
    let m = hw::trap::hole_info(icm.sys_hole_info);
    kprintln!(
        "{tag} icm sys_hole {} addr={:#010x} info={:#010x} id={:#04x} b8={} b9={}",
        if icm.int_raw & hw::trap::ICM_SYS_HOLE != 0 { "set" } else { "clear" },
        icm.sys_hole_addr,
        icm.sys_hole_info,
        m.id,
        m.b8 as u8,
        m.b9 as u8
    );
}

fn on_timer(s: &mut State) {
    let deadline = s.user_deadline;
    let Some(t) = s.tick.as_mut() else {
        hw::clint::disarm();
        s.stray += 1;
        return;
    };
    let now = hw::clint::mtime();
    if now < t.cmp {
        // The line fired before its deadline: not a tick (spurious, or a stale level). Count it, keep the deadline.
        s.stray += 1;
        return;
    }
    if t.stats.count >= t.target {
        // Already done (only a U run's deadline keeps the line armed): nothing to count.
        disarm_or_deadline(deadline);
        return;
    }
    t.stats.record(t.cmp, now);
    if t.stats.count >= t.target {
        disarm_or_deadline(deadline);
        return;
    }
    let (next, skipped) = trap::next_deadline(t.cmp, t.period, hw::clint::mtime());
    t.stats.add_missed(skipped);
    t.cmp = next;
    hw::clint::set_cmp(next);
}

/// A finished tick disarms, unless a U run is in progress: then the compare goes to the run's deadline, so the run
/// still ends there (review L3). m_trap ends the run on that tick (`trap_past`).
fn disarm_or_deadline(deadline: Option<u64>) {
    match deadline {
        Some(d) => hw::clint::set_cmp(d),
        None => hw::clint::disarm(),
    }
}

unsafe extern "C" {
    fn run_user(entry: usize, sp: usize, a0: usize, a1: usize);
}

/// mcause code of a load access fault (the late M bus error `expect_fault_span` accepts).
const LOAD_ACCESS_FAULT: u16 = 5;

/// Watchdog tick period for U runs that have no tick of their own.
const WATCHDOG_US: u64 = 10_000;
/// Any U run ends at the first tick after this long (review L-b): a spinning stub cannot keep the hart. The longest
/// legitimate run, the 4M-iteration preemption spin, takes well under a second even at the 40 MHz ROM clock.
const RUN_LIMIT_US: u64 = 2_000_000;

/// Run U code at `entry` (on the U stub page, under the PMP view the caller applied) until it exits or faults.
pub fn run_u(entry: usize, sp: usize, a0: usize, a1: usize) -> URun {
    run_u_limit(entry, sp, a0, a1, RUN_LIMIT_US)
}

/// `run_u` with its own run limit in microseconds (the bench rows that prove the limit use a short one).
pub fn run_u_limit(entry: usize, sp: usize, a0: usize, a1: usize, limit_us: u64) -> URun {
    // U never runs without the boot lockdown (review-622 A8), nor without the fixed window entry (a U window load
    // would hang, #646) ...
    crate::csr::require_sealed();
    if !crate::pmp::view_loaded() {
        platform::enter_fatal();
        kprintln!("KERNEL: run_u without a safe PMP view (#646): halting");
        platform::exit(4);
    }
    // ... nor without a tick: a spinning stub would keep the hart (TW is WARL and reads 0; a U wfi itself is an
    // illegal instruction on the P4, #657). A run with no tick of its own gets a watchdog tick that only preempts
    // (nothing counts it), and every run ends at its deadline. A tick that already reached its target is disarmed, so
    // it counts as none (review L-a); its finished state is kept aside and put back after the run.
    let (watchdog, finished) = with(|s| {
        let live = s.tick.as_ref().is_some_and(|t| t.stats.count < t.target);
        (!live, if live { None } else { s.tick.take() })
    });
    if watchdog {
        tick_start(crate::timebase::us_to_ticks(WATCHDOG_US), u32::MAX);
    }
    let deadline = hw::clint::mtime() + crate::timebase::us_to_ticks(limit_us);
    with(|s| {
        s.user = Some(URun::default());
        s.user_deadline = Some(deadline);
    });
    // SAFETY: run_user saves the kernel's callee-saved registers and returns here through to_kernel when m_trap ends
    // the run; no &mut into STATE is live across it (the `with` borrow above has ended).
    unsafe { run_user(entry, sp, a0, a1) };
    if watchdog {
        tick_stop();
        with(|s| s.tick = finished);
    } else if with(|s| s.tick.as_ref().is_some_and(|t| t.stats.count >= t.target)) {
        // The caller's tick ran out during the run, and its compare was moved to the run's deadline (on_timer), which
        // may now be in the past: disarm, or the level line stays pending (review L-b).
        hw::clint::disarm();
    }
    with(|s| {
        s.user_deadline = None;
        s.user.take().unwrap_or_default()
    })
}

fn set_mepc(v: u32) {
    // SAFETY: mepc is only read by the coming mret; the callers pass the trapped pc + 4 (norvc, 4-byte instructions).
    unsafe { core::arch::asm!("csrw mepc, {0}", in(reg) v, options(nomem, nostack)) };
}

/// A trap from U: 0 = resume U, 1 = the run is over (to_kernel).
fn from_user(s: &mut State, frame: &mut Frame, mcause: u32, c: Cause) -> usize {
    let Some(u) = s.user.as_mut() else {
        platform::enter_fatal();
        dump("KERNEL FAULT (U trap with no U run)", mcause, c);
        platform::exit(3)
    };
    let epc = hw::trap::mepc();
    if c.code == trap::EXC_ECALL_U {
        match trap::classify_ucall(frame.a[7]) {
            trap::UCall::Echo => {
                u.echoes += 1;
                frame.a[0] = frame.a[0].wrapping_add(1);
            }
            trap::UCall::Unknown => frame.a[0] = trap::ENOSYS_RET,
            trap::UCall::Exit => {
                u.exit = Some(frame.a[0]);
                return 1;
            }
        }
        set_mepc(epc + 4);
        return 0;
    }
    u.fault = Some(Caught { cause: mcause, epc, tval: hw::trap::mtval() });
    1
}

fn trap_past(deadline: Option<u64>) -> bool {
    lichen_kcore::sched::past_deadline(hw::clint::mtime(), deadline)
}

#[unsafe(no_mangle)]
extern "C" fn m_trap(frame: *mut Frame) -> usize {
    let _trap = crate::global::trap_scope();
    let mcause = hw::trap::mcause();
    let c = trap::decode(mcause);
    // SAFETY: trap entry; the kernel holds no &mut into STATE while MIE can be set (module invariant), and a nested
    // trap never reaches here (it takes the nested_fault path).
    let s = unsafe { state() };
    if c.interrupt {
        if c.code == trap::IRQ_MTIMER {
            on_timer(s);
            if c.mpp == 0
                && let Some(u) = s.user.as_mut()
            {
                u.preempts += 1;
                if trap_past(s.user_deadline) {
                    u.timed_out = true;
                    return 1;
                }
            }
        } else {
            // Masked, and on core 0 a claimed peripheral line is posted to its owner as `irq::poll` would (#628).
            crate::irq::stray(c.code as usize);
            s.stray += 1;
        }
        return 0;
    }
    if c.mpp == 0 {
        // SAFETY: trap_entry passes its own frame on the trap stack; nothing else references it during m_trap.
        return from_user(s, unsafe { &mut *frame }, mcause, c);
    }
    let epc = hw::trap::mepc();
    let late_ok = c.code == LOAD_ACCESS_FAULT && hw::trap::mtval() == s.expect_addr;
    if s.expect_pc.is_some_and(|pc| epc == pc || (late_ok && epc.wrapping_sub(pc) <= s.expect_span)) {
        dump("MFAULT", mcause, c);
        s.caught = Some(Caught { cause: mcause, epc, tval: hw::trap::mtval() });
        let late = s.expect_pc != Some(epc);
        s.expect_pc = None;
        s.expect_span = 0;
        set_mepc(if late { epc } else { epc + 4 });
        return 0;
    }
    platform::enter_fatal();
    dump("KERNEL FAULT", mcause, c);
    kcheck!("trap.fatal", Verdict::Fail, "unexpected M-mode exception, see the dump above");
    platform::exit(3)
}

/// A trap while a trap was being handled: mscratch was 0. Report on the fault stack and stop.
#[unsafe(no_mangle)]
extern "C" fn nested_fault() -> ! {
    let mcause = hw::trap::mcause();
    platform::enter_fatal();
    dump("NESTED FAULT", mcause, trap::decode(mcause));
    platform::exit(4)
}
