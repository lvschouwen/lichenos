//! The process manager (#659): the apps prod starts at boot, their load into core 1's table, and core 1's side, which
//! runs them for good under `ProdSup`.
use super::{after_ms, stop};
use crate::platform::{self, hw};
use crate::sched::{self, Kernel, State, Supervise, MAX_PROCS};
use crate::smp::{self, Msg};
use crate::{csr, kprintln, loader, trap};
use lichen_kcore::sched::end_encode;

/// The apps prod starts at boot, each linked for its own app region (v3/build.sh). Phase 1 of #659: the regions are
/// the L2MEM app slots (`app_region`); the #621 allocator replaces them in phase 2. The worker runs for good; the
/// rogue in its PING mode makes 100 forwarded one-byte WRITEs and a newline, then exits 0 and is reclaimed.
static WORKER: &[u8] = include_bytes!(env!("LICHEN_APP_WORKER"));
static ROGUE: &[u8] = include_bytes!(env!("LICHEN_APP_ROGUE"));
/// apps/worker's a0: a forwarded WRITE every this many rounds, so each app shows on the console that it is alive.
/// 1 << 22 printed one line per app about every 28 s at CPU 360 with two apps running (bench, 980d5990): this is
/// about one every 3.5 s.
const PING_EVERY: usize = 1 << 19;
/// The apps by process index (name, image, a0): core 0 loads them and names them in their end lines.
pub(super) static APPS: [(&str, &[u8], usize); 2] =
    [("worker", WORKER, PING_EVERY), ("rogue", ROGUE, lichen_abi::rogue::PING)];
/// How long core 1 tries to hand its last end reports to core 0 before it stops anyway.
const REPORT_MS: u64 = 100;

/// App region `i`: phase 1 runs the apps in the L2MEM app slots, the one seam #621's regions replace.
fn app_region(i: usize) -> lichen_kcore::image::Slot {
    platform::slot(i)
}

/// Core 0 fills core 1's table (core 1 waits in its mailbox loop and does not touch it until OP_PROCS). Returns the
/// number of apps loaded; a refused image stops the kernel.
pub(super) fn load_apps() -> usize {
    // SAFETY: core 1 does not use its Kernel before OP_PROCS; this is the only reference to it.
    let k = unsafe { sched::of(1) };
    // An ended app gives its memory and view back at once.
    k.reclaim = true;
    for (i, (name, img, a0)) in APPS.iter().enumerate() {
        if let Err(e) = loader::load(k, i, name, img, app_region(i), [*a0, 0, 0, 0], None) {
            kprintln!("kernel: app {name} refused: {e:?}");
            stop("an app image was refused", 2);
        }
    }
    k.current = 0;
    APPS.len()
}

/// Core 1 on OP_PROCS: run the table core 0 loaded, for good. Its trap path from here on is the task vector
/// (trap.S); it never comes back to the mailbox loop (prod has no `task_leave`).
pub fn core1_run() -> ! {
    // A raised CLIC level (mintstatus.mil) or a nonzero mcause.mpil would mask the tick for good: refuse.
    if hw::trap::mintstatus() != 0 || (hw::trap::mcause() >> 16) & 0xFF != 0 {
        stop("core 1 entered its processes at a raised interrupt level", 5);
    }
    smp::uninhibit_mcycle();
    let ctx = {
        // SAFETY: core 0 handed this table over with OP_PROCS and never touches it again; the only reference on this
        // hart. The borrow ends before task_run, whose traps take their own.
        let k = unsafe { sched::this() };
        if k.procs[k.current].state != State::Ready {
            stop("core 1 got no runnable app", 5);
        }
        // mscratch = 0 before the vector: MIE is clear here, so nothing traps in between.
        csr::clear_mscratch();
        csr::set_mtvec(trap::task_trap_entry as *const () as usize | platform::MTVEC_MODE);
        platform::timer_init();
        let ctx = sched::schedule_current(k);
        csr::mstatus_return_to_user();
        trap::check_return(k, ctx);
        // The hardware holds what the shadow says, all 16 entries, before the first entry to U (review-617).
        if !crate::pmp::shadow_matches() {
            stop("core 1's PMP does not hold its shadow", 4);
        }
        ctx
    };
    // Code core 0 loaded since this hart last ran must be fetched fresh: fence.i on the fetching hart.
    // SAFETY: fence.i only orders this hart's instruction fetch after earlier stores.
    unsafe { core::arch::asm!(".option push", ".option arch, +zifencei", "fence.i", ".option pop") };
    // SAFETY: ctx is app 0's context from the loader: MPP = U, its view loaded and checked, the vector and the tick
    // are this hart's. Nothing calls task_leave in prod, so this does not return.
    unsafe { trap::task_run(ctx) };
    stop("core 1 left its processes", 5)
}

/// prod's supervisor: the process manager on core 1.
pub struct ProdSup;
impl Supervise for ProdSup {
    fn poll(k: &mut Kernel) {
        // Replies to forwarded calls wake their callers; they run at their next turn.
        crate::forward::drain(k);
        report_ends(k);
        if smp::core0_stopped() {
            // Nobody serves the console or the calls any more: stop here too rather than run blind.
            stop("core 0 stopped", 5);
        }
    }
    /// Every app is blocked on a forwarded call or ended. With one still alive, core 1 sleeps in `wfi` inside the
    /// trap (MIE is clear, the pending tick line wakes it), counts the ticks and takes the replies until an app is
    /// Ready. With none left it stops (`all_ended`).
    fn nothing_runnable(k: &mut Kernel) {
        if !k.procs.iter().any(|p| p.state.alive()) {
            all_ended(k);
        }
        let line = lichen_kcore::trap::IRQ_MTIMER as usize;
        // The wait is idle time, not the kernel's (review-659 L3): the kernel's span ends here and starts again after
        // it; each wfi is metered on its own (at most one tick), so no span gets near the u32 wrap of mcycle's low word.
        k.kernel_time.charge(csr::mcycle() as u32);
        while !k.procs.iter().any(|p| p.state == State::Ready) {
            k.idle_time.resume(csr::mcycle() as u32);
            hw::trap::wfi();
            k.idle_time.charge(csr::mcycle() as u32);
            k.idle_wakeups = k.idle_wakeups.wrapping_add(1);
            if hw::clic::line(line)[0] & 1 != 0 {
                platform::timer_rearm();
                k.ticks += 1;
            }
            crate::forward::drain(k);
            report_ends(k);
            if smp::core0_stopped() {
                // A blocked caller's reply will never come: stop here, as `poll` does.
                stop("core 0 stopped", 5);
            }
        }
        k.kernel_time.resume(csr::mcycle() as u32);
    }
    /// Only core 1 runs processes in prod, and its console is core 0's service. A process on core 0 (phase 2) would
    /// forward to itself and wait for good (review-659 L5).
    fn forwards(_k: &Kernel) -> bool {
        smp::hartid() == 1
    }
}

/// Hand core 0 an OP_END for every process that ended since the last call; one the full mailbox refused is tried again
/// at the next trap. True once every ended process is reported. Core 1's trap path only.
fn report_ends(k: &mut Kernel) -> bool {
    let mut all = true;
    for i in 0..MAX_PROCS {
        let p = &mut k.procs[i];
        if p.state != State::Ended || p.end_reported {
            continue;
        }
        let Some(end) = p.end else { continue };
        let m = Msg { op: smp::OP_END, seq: 0, a: end_encode(i, end, p.ended_tick) };
        // SAFETY: core 1's trap path; the mailbox loop holds no borrow meanwhile (prod never returns to it).
        if unsafe { smp::c1() }.tx.push(m).is_ok() {
            p.end_reported = true;
        } else {
            all = false;
        }
    }
    all
}

/// No app is left: report the last ends, then stop core 1 with code 0. Core 1 prints nothing itself (its raw output
/// would run into core 0's end lines): core 0 takes the reports first (`Link::try_recv`), then logs the stop and
/// parks too. The tick goes off first, so neither hart spins.
fn all_ended(k: &mut Kernel) -> ! {
    let deadline = after_ms(REPORT_MS);
    while !report_ends(k) && hw::clint::mtime() < deadline {
        core::hint::spin_loop();
    }
    platform::timer_stop();
    smp::post_exit(0);
    loop {
        hw::trap::wfi();
    }
}
