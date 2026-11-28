//! The persistent kernel (#659, the prod profile): the same scheduler, loader, syscalls and trap vector as a check
//! build, without a single bring-up row. The boot sequence on core 0:
//! 1. boot info: kmain has validated it (#615) and done the bootstate writes, the trial bit first (#665); this logs
//!    what they did (a load-ram boot is the dev path: no BootInfo, nothing written). GOOD (`bootstate::confirm_good`)
//!    comes with #659 phase 2, after 10 s of stable services;
//! 2. memory: core 0's PMA (the kernel's entries over the ROM table);
//! 3. platform: the mtime rate, the CPU to 360 MHz (#645, #655), PSRAM at 120 MHz;
//! 4. the scheduler: core 1 starts, core 0 loads the apps into core 1's table and hands it over (OP_PROCS); core 1 runs
//!    them under its 1 ms tick for good, core 0 serves their forwarded syscalls and sleeps in `wfi` between requests.
//!
//! One trap vector (task_trap_entry, trap.S) on both harts from their first instruction: with mscratch 0 a trap in
//! kernel code is `kernel_fault`. Each app's end is printed by core 0 (OP_END from core 1); once no app is left core 1
//! stops, and core 0 after it. Nothing here writes flash. A fault or a kernel stop logs what it can and parks with the
//! tick off; a crash record and a bounded reset come with #615's boot contract.
use crate::platform::{self, hw};
use crate::sched::{self, Kernel, State, Supervise, MAX_PROCS};
use crate::smp::{self, Link, Msg, REPLY};
use crate::{csr, kprintln, loader, trap};
use lichen_kcore::sched::{end_decode, end_encode, EndLine};

pub const BUILD_ID: &str = env!("LICHEN_BUILD_ID");

/// The production clock (#645 owner decision: CPU 360, PSRAM 120 on rev 1.0).
const CPU_MHZ: u32 = 360;
const CPU_TOL_PCT: u32 = 1;
/// How long core 0 waits for core 1's UP.
const UP_MS: u64 = 2000;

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
static APPS: [(&str, &[u8], usize); 2] = [("worker", WORKER, PING_EVERY), ("rogue", ROGUE, lichen_abi::rogue::PING)];
/// How long core 1 tries to hand its last end reports to core 0 before it stops anyway.
const REPORT_MS: u64 = 100;

/// kmain's prod path: boot, start the apps, then serve them for good.
pub fn run(hart: usize, boot_info: *const u8, writes: crate::bootstate::Boot) -> ! {
    platform::init();
    hw::uart::spin(2_000_000); // under load-ram esptool is still reading the MEM_END reply
    kprintln!("");
    kprintln!("lichen-v3 {BUILD_ID} platform {} abi {} prod", platform::NAME, lichen_abi::ABI_VERSION);
    if hart != 0 || smp::hartid() != 0 {
        stop("kmain off core 0", 2);
    }
    // kmain validated the BootInfo (#615) and did the bootstate writes before this ran (#665).
    kprintln!("kernel: boot info a1={boot_info:p}; bootstate: {writes}");
    pma();
    // Core 0's PMP: discovery and granularity before any view is planned (the apps' views are planned here).
    crate::pmp::report();
    clock();
    match crate::psram::up() {
        Ok(_) => kprintln!("kernel: PSRAM up at 120 MHz, mapped"),
        Err(why) => kprintln!("kernel: PSRAM not up ({why}); apps do not use it yet"),
    }
    // #622: every UM allow bit of both cores cleared and no pad on CORE_GPIO before any U code runs. The U entries
    // halt until this held (csr::require_sealed), so it comes before core 1 starts.
    if !hw::apm::lockdown().ok() {
        stop("APM lockdown did not hold (#622)", 4);
    }
    kprintln!("kernel: APM sealed for U on both cores, no pad on CORE_GPIO");
    // Core 1 owns the console from its start until UP: nothing of core 0's may still be queued then.
    platform::flush();
    let mut l = start_core1();
    let n = load_apps();
    let seq = l.next_seq();
    if !l.send(Msg { op: smp::OP_PROCS, seq, a: [0; 6] }, after_ms(100)) {
        stop("core 1 took no OP_PROCS", 5);
    }
    kprintln!("kernel ready: {n} apps on core 1, core 0 serves");
    platform::flush();
    serve(&mut l)
}

fn after_ms(ms: u64) -> u64 {
    hw::clint::mtime() + crate::timebase::us_to_ticks(ms * 1000)
}

/// Log why the kernel cannot go on and park (`platform::exit`).
fn stop(why: &str, code: u32) -> ! {
    kprintln!("kernel: {why}");
    platform::exit(code)
}

/// Core 0's PMA: the kernel's entries (L2MEM, flash, PSRAM cacheable) over the ROM table, read back. A table that is
/// not the ROM's is left alone, as the check build does.
fn pma() {
    use lichen_kcore::pma as ka;
    let mut table = [ka::Entry::default(); ka::ENTRIES];
    for (i, e) in table.iter_mut().enumerate() {
        let (cfg, addr) = hw::pma::read(i);
        *e = ka::Entry { cfg, addr };
    }
    if !ka::programmable(&table) {
        kprintln!("kernel: PMA is not the ROM table, left untouched");
        return;
    }
    for (i, e) in ka::kernel_entries() {
        hw::pma::write(i, e.cfg, e.addr);
    }
    hw::pma::fence();
    if !ka::kernel_entries().iter().all(|(i, e)| hw::pma::read(*i) == (e.cfg, e.addr)) {
        stop("PMA entries did not read back", 4);
    }
}

/// The mtime rate, then the CPU to 360 MHz through `timebase::switch`. Fails closed: with the rate unknown or the CPU
/// not at its clock, PSRAM must not come up at 120 MHz and no tick can be trusted.
fn clock() {
    let m = crate::timebase::boot();
    let Some(hz) = m.hz else { stop("mtime rate not measured", 4) };
    kprintln!("kernel: mtime {hz} Hz at boot ({} ticks over {} SYSTIMER ticks)", m.mtime_ticks, m.systimer_ticks);
    let sw = crate::timebase::switch(|| {
        let mut log = |a: core::fmt::Arguments| {
            kprintln!("{a}");
            platform::flush();
        };
        // SAFETY: core 0 with nothing else running (`switch` halts otherwise), a RAM-only image: nothing runs from
        // flash or PSRAM while the clock tree and the core supply change.
        unsafe { hw::clock::cpu_to_360(&mut log) }
    });
    let mhz = sw.out.ok().and_then(|(_, after)| after);
    if sw.m.hz.is_none() || !lichen_kcore::timebase::cpu_at(mhz, CPU_MHZ, CPU_TOL_PCT) {
        stop("CPU not at 360 MHz after the switch", 4);
    }
    kprintln!(
        "kernel: CPU {} MHz, mtime {} Hz (clock generation {} -> {}, switch {} us by SYSTIMER)",
        mhz.unwrap_or(0),
        crate::timebase::hz(),
        sw.old.gen,
        sw.new.gen,
        sw.sys_ticks / 16
    );
}

/// Start core 1 and wait for its UP (core 0 prints nothing meanwhile: core 1 owns the console until then).
fn start_core1() -> Link {
    let Some((mut l, _)) = smp::start() else { stop("core 1 stayed stalled", 5) };
    match l.recv(after_ms(UP_MS)) {
        Some(m) if m.op == smp::OP_UP && m.a[0] == 1 => l,
        _ => stop("no UP from core 1", 5),
    }
}

/// App region `i`: phase 1 runs the apps in the L2MEM app slots, the one seam #621's regions replace.
fn app_region(i: usize) -> lichen_kcore::image::Slot {
    platform::slot(i)
}

/// Core 0 fills core 1's table (core 1 waits in its mailbox loop and does not touch it until OP_PROCS). Returns the
/// number of apps loaded; a refused image stops the kernel.
fn load_apps() -> usize {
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

/// Core 0 for good: answer core 1's requests (`services`), and sleep in `wfi` between them. Core 0's own tick wakes
/// it every millisecond with MIE clear (wfi wakes on a pending enabled line, the #612 bench), so no trap is taken and
/// the mailbox is polled at most a tick late; the rearm drops the level line before the next wfi.
fn serve(l: &mut Link) -> ! {
    platform::timer_init();
    loop {
        while let Some(m) = l.try_recv() {
            if m.op == smp::OP_END {
                report_end(m);
            } else if m.op & REPLY == 0 {
                crate::services::request(l, m);
            } else {
                l.drop_stale();
            }
        }
        crate::services::poll(l);
        platform::console_pump();
        hw::trap::wfi();
        platform::timer_rearm();
    }
}

/// Core 1's OP_END: print the app's end on a line of its own.
fn report_end(m: Msg) {
    let Some((i, end, ticks)) = end_decode(m.a) else {
        kprintln!("kernel: core 1 reported an end it does not encode ({:#x})", m.a[1]);
        return;
    };
    let name = APPS.get(i).map_or("?", |a| a.0);
    crate::services::close_lines();
    kprintln!("kernel: {}", EndLine { name, end, ticks });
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
