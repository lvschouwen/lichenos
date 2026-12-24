//! The ESP32-P4 bring-up run (#611, #612 checkpoint 1): banner with the build id, a CHECK line per fact the bench
//! wants, END. Every step that touches hardware is announced with `BEGIN <id>` and drained first: a hang then names
//! the step.
//!
//! Two images (#659 phase 2, `PLATFORM_ROWS` / `PROCESS_ROWS` below): check-a has the platform rows (flash, timer,
//! traps, U and PMP, core 1's rows, PSRAM, APM, peripheral IRQs); check-b has the process stages, their PERF lines (kernel.ctx_switch,
//! kernel.syscall.xcore) and the isolation harness. New lifecycle, health and console rows go to check-b, behind
//! `PROCESS_ROWS`. A check-b row that needs PSRAM must bring it up itself, because the PSRAM rows are check-a's.
use crate::mtrap;
use crate::platform::{self, hw};
use crate::{kcheck, kprintln};
use boot_core::bootinfo;
use lichen_kcore::check::{Tally, Verdict};
use lichen_kcore::l2;
use lichen_kcore::perf::Us;

pub const BUILD_ID: &str = env!("LICHEN_BUILD_ID");

/// The check image's two halves (#659 phase 2): one image with every row no longer fit the 175056 B load window of the
/// time (236496 B since #740), so `check-a` runs the platform rows and `check-b` the process stages and the isolation
/// harness. Both run the same
/// preamble first (banner, boot.*, image.layout, c6.*, l2.*, the clock, the APM seal, core 1 up and parked), so
/// either log passes the bench report's required ids on its own. A plain `check` build (clippy, the guards) runs
/// both. Plain `if`s, not `cfg`s: the skipped half still type-checks and lints, and LTO drops it from the image.
pub const PLATFORM_ROWS: bool = !cfg!(feature = "check-b");
pub const PROCESS_ROWS: bool = !cfg!(feature = "check-a");
/// check-c (#777) is check-b's twin: it runs the lifecycle stage with the heavy rows (`group_row`, the fault samples)
/// and none of the isolation harness, the hostile suite or the #617 process stages, which stay in check-b. A load-ram
/// image must end below `LOAD_RAM_END` (tools/check_image.py), well under the link window, so the process rows are
/// split over two images.
pub const HEAVY_ROWS: bool = cfg!(feature = "check-c");
/// The #613/#617/#623 process stages and the isolation harness: check-b's, and a plain `check` build's.
pub const ISO_ROWS: bool = PROCESS_ROWS && !HEAVY_ROWS;
/// The half in the banner (review-659-2a L1): the bench report then requires the half's own rows, so a half that
/// skipped all of them cannot end `END ok` on its preamble alone.
const HALF: &str = if cfg!(feature = "check-a") {
    "check-a"
} else if cfg!(feature = "check-c") {
    "check-c"
} else if cfg!(feature = "check-b") {
    "check-b"
} else {
    "check"
};

unsafe extern "C" {
    static _load_start: u8;
    static _load_end: u8;
    static _noload_start: u8;
    static _noload_end: u8;
    fn planted_fault();
    static _utext: u8;
    static _udata: u8;
    static _sbss: u8;
    fn u_echo();
    fn u_load();
    fn u_store();
    fn u_spin_illegal();
    fn u_illegal_at();
}

const UPAGE: usize = 4096;
/// U spin length for the preemption case: several 100 us ticks at any plausible core clock (40 to 400 MHz).
const U_SPIN: usize = 4_000_000;

/// The core 0 tick under test: 1 ms, 10 000 of them (#612 checkpoint 1).
const TICK_US: u64 = 1000;
const TICKS: u32 = 10_000;
/// A tick counts as on time within 20 us of its period (handler entry latency; nothing prints while it runs).
const TICK_TOL_US: u64 = 20;

fn addr(s: &u8) -> usize {
    s as *const u8 as usize
}

fn hartid() -> usize {
    let v: usize;
    // SAFETY: mhartid is a read-only CSR with no side effects.
    unsafe { core::arch::asm!("csrr {0}, mhartid", out(reg) v, options(nomem, nostack)) };
    v
}

pub fn begin(id: &str) {
    kprintln!("BEGIN {id}");
    platform::flush();
}

pub fn record(t: &mut Tally, id: &str, ok: Option<bool>, detail: core::fmt::Arguments) {
    let v = match ok {
        Some(true) => Verdict::Pass,
        Some(false) => Verdict::Fail,
        None => Verdict::Info,
    };
    t.record(v);
    kcheck!(id, v, "{detail}");
}

/// What kmain found in a1, copied before anything else ran (review-615b L4): `None` = a1 is not the BootInfo address.
pub type BootArg = Option<Result<bootinfo::BootInfo, bootinfo::BootInfoError>>;

/// CHECK boot.info: PASS when a1 is exactly the stage's BootInfo address and the block there is valid (magic, major,
/// size, CRC: boot_core::bootinfo, the one definition); INFO without it (load-ram leaves junk in a1, 0x14); FAIL when a1
/// is the address but the block is bad.
fn boot_info_row(t: &mut Tally, a1: usize, info: BootArg) {
    let Some(info) = info else {
        record(t, "boot.info", None, format_args!("a1={a1:#x} (no BootInfo: load-ram, no trial, no WDT handover)"));
        return;
    };
    match info {
        Ok(i) => record(
            t,
            "boot.info",
            Some(true),
            format_args!(
                "a1={a1:#x} LBI1 v{} slot {} flags {:#04x} attempts {} skipped {:#04x}/{} part {:#x}+{:#x} len {:#x} \
                 entry {:#x} sha256 {:02x}{:02x}{:02x}{:02x}.. seq {} layout {} stage {:08x} rst {:#x}/{:#x}",
                bootinfo::MAJOR,
                i.slot,
                i.flags,
                i.attempts,
                i.skipped_slot,
                i.skip_reason,
                i.partition_offset,
                i.partition_size,
                i.image_len,
                i.entry,
                i.sha256[0],
                i.sha256[1],
                i.sha256[2],
                i.sha256[3],
                i.bootstate_seq,
                i.layout_id,
                i.stage_build,
                i.reset_reason[0],
                i.reset_reason[1]
            ),
        ),
        Err(e) => record(t, "boot.info", Some(false), format_args!("a1={a1:#x} is the BootInfo address but {e:?}")),
    }
    if let Ok(i) = info {
        // The trial bit right after validation, before PSRAM, the C6 or any app (#665).
        let w = crate::bootstate::on_boot(&i);
        let failed = |s| matches!(s, crate::bootstate::Step::Failed(..));
        record(
            t,
            "boot.state",
            Some(!failed(w.trial) && !failed(w.skipped)),
            format_args!("trial: {}; skipped slot: {}", w.trial, w.skipped),
        );
    }
    let (c0, hold) = hw::rwdt::state();
    // INFO: the slice build hands over no RWDT until #659 feeds it; the row shows which build booted.
    record(
        t,
        "boot.rwdt",
        None,
        format_args!(
            "config0={c0:#010x} hold={hold:#x} (~{} ms) as the stage handed it over; the kernel feed is #659",
            hw::rwdt::timeout_ms()
        ),
    );
}

pub fn run(hart: usize, a1: usize, info: BootArg) -> ! {
    platform::init();
    hw::uart::spin(2_000_000); // esptool is still reading the MEM_END reply
    kprintln!("");
    kprintln!(
        "lichen-v3 {BUILD_ID} platform {} abi {} {HALF} (#612 traps + tick, #613 isolation, RAM only)",
        platform::NAME,
        lichen_abi::ABI_VERSION
    );
    let mut t = Tally::new();

    record(&mut t, "boot.hart", Some(hartid() == 0 && hart == 0), format_args!("mhartid={} a0={hart}", hartid()));
    let handoff = crate::bootstate::handoff(&info);
    boot_info_row(&mut t, a1, info);
    if PLATFORM_ROWS {
        crate::bringup_flash::run(&mut t);
    }

    // SAFETY: linker-defined symbols; only their addresses are used.
    let (ls, le, ns, ne) = unsafe { (addr(&_load_start), addr(&_load_end), addr(&_noload_start), addr(&_noload_end)) };
    let fits = ls >= hw::mem::LOAD_BASE
        && le <= hw::mem::LOAD_LIMIT
        && ns >= hw::mem::NOLOAD_BASE
        && ne <= hw::mem::NOLOAD_LIMIT;
    record(
        &mut t,
        "image.layout",
        Some(fits),
        format_args!("loaded {ls:#x}..{le:#x} ({} B), noload {ns:#x}..{ne:#x} ({} B)", le - ls, ne - ns),
    );

    begin("c6");
    // The same decision as prod's `c6::start` (#818): that module is not in the check images.
    match lichen_kcore::c6boot::start(hw::c6::p4_reset_reason()) {
        lichen_kcore::c6boot::Start::Release => hw::c6::release(),
        lichen_kcore::c6boot::Start::Pulse => hw::c6::reset_pulse(),
    }
    record(
        &mut t,
        "c6.strap",
        Some(hw::c6::strap_level()),
        format_args!("gpio13 level={}", hw::c6::strap_level() as u8),
    );
    record(&mut t, "c6.en", Some(hw::c6::en_level()), format_args!("gpio12 level={}", hw::c6::en_level() as u8));

    begin("l2");
    let reg = hw::cache::l2_cachesize_reg();
    match l2::cache_size_bytes(reg) {
        Some(size) => {
            record(
                &mut t,
                "l2.cache",
                None,
                format_args!("size={} KB reg={reg:#x} carve={:#x}", size / 1024, l2::carve_start(size)),
            );
            record(
                &mut t,
                "l2.fit",
                Some(ne <= l2::carve_start(size)),
                format_args!("noload end {ne:#x} vs carve {:#x}", l2::carve_start(size)),
            );
        }
        None => record(&mut t, "l2.cache", Some(false), format_args!("unreadable size reg={reg:#x}")),
    }

    let log_pre_boot = crate::console::log_us();
    mtime_rate(&mut t);
    let log_after_boot = crate::console::log_us();
    let clock_ok = clock(&mut t);
    crate::bringup_log::row(&mut t, crate::bringup_log::Marks(log_pre_boot, log_after_boot, crate::console::log_us()));
    if !clock_ok {
        // Every rate the kernel holds is unknown: no row after this could be judged.
        finish(t)
    }
    if PLATFORM_ROWS {
        timer(&mut t);
        fault(&mut t);
    }
    // #622: the APM UM bits sealed and the CORE_GPIO rule checked before any U code runs; fail closed.
    if !crate::bringup_apm::boot(&mut t) {
        finish(t)
    }
    // #662: both halves run on the kernel's PMA table (the uncached PSRAM alias read-only), checked by map.table.
    let pma = crate::bringup_pmp::program_pma();
    crate::bringup_map::table(&mut t);
    if PLATFORM_ROWS {
        user(&mut t);
        crate::bringup_u::run_rows(&mut t);
        crate::bringup_pmp::run(&mut t, pma);
    } else {
        u_page();
    }
    let mut core1 = crate::bringup_core1::run(&mut t);
    // #659 W2 A: core 1's PMA read back (both halves), then check-b's PSRAM lifecycle stage on core 1.
    crate::bringup_life::core1_pma(&mut t, &mut core1);
    crate::bringup_life::run(&mut t, &mut core1);
    // #874: the sound output, read back at its pads; after the stage, which brought PSRAM up and is done with place 0
    if HEAVY_ROWS {
        crate::bringup_sound::run(&mut t);
    }
    // #623: the hostile-app suite, a PSRAM attacker next to a victim on core 1, in a lifecycle stage of its own.
    #[cfg(not(feature = "check-a"))]
    crate::bringup_hostile::run(&mut t, &mut core1);
    if PLATFORM_ROWS {
        // Core-local U rows go last: a hang there must not hide the rows before them.
        crate::bringup_u::core_local_rows(&mut t);
        let psram = crate::bringup_psram::run(&mut t);
        crate::bringup_map::nc_store(&mut t, psram.is_some());
        // #793: M exec from PSRAM on both harts, W^X after the lock
        crate::bringup_kcold::run(&mut t, psram.is_some(), &mut core1);
        // #976: words at odd addresses, one instruction each, on both harts
        crate::bringup_words::run(&mut t, psram.is_some(), &mut core1);
        crate::bringup_apm::core0(&mut t);
        // #682: the degraded-boot gate over what this boot measured, then each reason injected
        crate::bringup_gate::run(&mut t, handoff, [pma.ok(), crate::smp::core1_pma() == crate::smp::PMA_OK], psram);
        // #628: peripheral sources through the matrix to core 0's dispatcher, core 1 with no peripheral line.
        crate::bringup_irq::run(&mut t);
        // #629: the I2C bus and the keyboard chip through that dispatcher.
        #[cfg(not(feature = "probe-622"))]
        crate::bringup_input::run(&mut t);
        // #771: the BME690 on the same bus.
        #[cfg(not(feature = "probe-622"))]
        crate::bringup_sensors::run(&mut t);
    }
    // #622: core 1 stays up across the PSRAM stage so its APM probe rows see PSRAM mapped (review-622 A10).
    crate::bringup_core1::park(&mut t, core1);
    if !ISO_ROWS {
        finish(t)
    }
    // The isolation harness (#613) takes the hart over for good (its own trap vector) and ends the run in `finish`.
    crate::bringup_iso::run(t)
}

/// The last rows and END. The harness calls this from trap context, once every case is judged.
pub fn finish(mut t: Tally) -> ! {
    let dropped = platform::take_dropped();
    record(&mut t, "log.ring", Some(dropped == 0), format_args!("dropped={dropped}"));

    let _ = lichen_kcore::check::write_end(&mut crate::console::Console, t.end_reason());
    platform::park()
}

/// The mtime rate against SYSTIMER (#654), before anything converts microseconds to ticks. PASS only if it matches
/// XTAL or the CPU clock, the latter measured independently (mcycle against SYSTIMER), so the row also answers #654's
/// hypothesis: `source=Cpu` means mtime follows the CPU clock. At the ROM clock the CPU is on XTAL and the row can
/// only say `XtalOrCpu`.
fn mtime_rate(t: &mut Tally) {
    begin("timebase");
    let m = crate::timebase::boot();
    let cpu_mhz = hw::clock::measure_mhz();
    let src_sel = hw::psram::systimer::src_sel();
    let detail = format_args!(
        "{} mtime ticks over {} SYSTIMER ticks (16 MHz, src_sel {src_sel} = {}); CPU {cpu_mhz:?} MHz by mcycle vs SYSTIMER",
        m.mtime_ticks,
        m.systimer_ticks,
        if src_sel == 0 { "XTAL" } else { "RC_FAST, not 16 MHz" }
    );
    match m.hz {
        Some(hz) => {
            let cpu_hz = cpu_mhz.unwrap_or(0) as u64 * 1_000_000;
            let source = lichen_kcore::timebase::mtime_source(hz, cpu_hz);
            let ok = source.is_some() && src_sel == 0;
            record(t, "timebase.mtime", Some(ok), format_args!("mtime_hz={hz} source={source:?}: {detail}"));
        }
        None => record(
            t,
            "timebase.mtime",
            Some(false),
            format_args!("not measured, timing rows use {} Hz unverified: {detail}", crate::timebase::hz()),
        ),
    }
}

/// The periodic tick armed across the clock switch (#655): a period longer than the switch takes (it prints every
/// register write, about 0.54 s at 115200 baud on the bench), so the first deadline falls after it, and three of them
/// so the rescaled period is judged too (left at 40 MHz ticks, the second would come after 1.11 s).
const REARM_US: u64 = 1_000_000;
const REARM_TICKS: u32 = 3;
/// How far each tick may fire from its deadline, judged by SYSTIMER: 0.1 % of the longest interval (the remeasure is
/// good to about 250 ppm, #654) plus the wake-up.
const REARM_TOL_US: u64 = REARM_US * REARM_TICKS as u64 / 1000;
/// The production clock (#645 owner decision: CPU 360, PSRAM 120 on rev 1.0).
const CPU_MHZ: u32 = 360;
const CPU_TOL_PCT: u32 = 1;

/// The CPU to 360 MHz through `timebase::switch` (#655), with a tick armed before it at the boot rate that must
/// fire on time after it. False when the switch or the remeasure failed (the kernel cannot judge time then) or the
/// CPU is not at 360 MHz (PSRAM 120 would then run above it).
fn clock(t: &mut Tally) -> bool {
    begin("clock");
    let sys0 = hw::psram::systimer::now_ticks().unwrap_or(0);
    let us0 = crate::timebase::now_us();
    mtrap::tick_start(crate::timebase::us_to_ticks(REARM_US), REARM_TICKS);
    let sw = crate::timebase::switch(|| {
        let mut log = |a: core::fmt::Arguments| {
            kprintln!("{a}");
            platform::flush();
        };
        // SAFETY: core 0 with nothing else running (`switch` halts otherwise), a RAM-only image: nothing runs from
        // flash or PSRAM while the clock tree and the core supply change.
        unsafe { hw::clock::cpu_to_360(&mut log) }
    });
    let mhz = match sw.out {
        Ok((_, after)) => after,
        Err(_) => None,
    };
    let ok_switch = sw.out.is_ok() && sw.m.hz.is_some();
    let cpu_ok = lichen_kcore::timebase::cpu_at(mhz, CPU_MHZ, CPU_TOL_PCT);
    let hz = sw.m.hz.unwrap_or(0);
    let source = lichen_kcore::timebase::mtime_source(hz, mhz.unwrap_or(0) as u64 * 1_000_000);
    record(
        t,
        "clock.cpu",
        Some(ok_switch && cpu_ok && source.is_some()),
        format_args!(
            "{:?}: CPU {mhz:?} MHz by mcycle vs SYSTIMER (want {CPU_MHZ} +- {CPU_TOL_PCT} %), mtime {hz} Hz source={source:?}, \
             generation {} -> {}, switch {} us by SYSTIMER",
            sw.out.map(|_| ()),
            sw.old.gen_no,
            sw.new.gen_no,
            sw.sys_ticks / 16
        ),
    );
    // Fail closed (review-655 M1): with the CPU not at its clock, PSRAM must not come up at 120 MHz above it.
    if !ok_switch || !cpu_ok {
        mtrap::tick_stop();
        return false;
    }
    kprintln!("PERF cpu.clock mhz={}", mhz.unwrap_or(0));
    rearm_row(t, sys0, us0, sw.sys_ticks / 16);
    true
}

/// timer.rearm: the tick armed before the switch fires at 1, 2 and 3 periods by SYSTIMER (a deadline that the switch
/// outlasted fires once, at once), misses none, and the monotonic clock moved by as much as SYSTIMER.
fn rearm_row(t: &mut Tally, sys0: u64, us0: u64, switch_us: u64) {
    use hw::psram::systimer;
    begin("timer.rearm");
    let limit = sys0 + 2 * REARM_US * REARM_TICKS as u64 * systimer::TICKS_PER_US;
    let mut at = [0u64; REARM_TICKS as usize];
    let mut seen = 0;
    while seen < REARM_TICKS && systimer::now_ticks().is_some_and(|s| s < limit) {
        // wfi only once the line is pending: a tick re-armed into the far future then ends in a FAIL at `limit`, not
        // in a hang (review-655 M2). Polling the pending bit costs a few us of the 3 ms tolerance.
        if hw::clic::line(lichen_kcore::trap::IRQ_MTIMER as usize)[0] & 1 != 0 {
            mtrap::wait_irq();
        }
        let n = mtrap::tick_count().min(REARM_TICKS);
        let now = systimer::now_ticks().unwrap_or(0);
        while seen < n {
            at[seen as usize] = systimer::elapsed(sys0, now) / systimer::TICKS_PER_US;
            seen += 1;
        }
    }
    let us1 = crate::timebase::now_us();
    let (count, missed) = mtrap::tick_stop().map_or((0, 0), |k| (k.stats.count, k.stats.missed));
    // Deadline k is k periods after arming, or at once after the switch if the switch outlasted it.
    let err = |k: usize| at[k].abs_diff(((k as u64 + 1) * REARM_US).max(switch_us));
    let worst = (0..REARM_TICKS as usize).map(err).max().unwrap_or(u64::MAX);
    let got = at[REARM_TICKS as usize - 1];
    let mono = us1.saturating_sub(us0);
    let ok = count == REARM_TICKS
        && missed == 0
        && worst <= REARM_TOL_US
        && us1 >= us0
        && mono.abs_diff(got) <= REARM_TOL_US;
    record(
        t,
        "timer.rearm",
        Some(ok),
        format_args!(
            "{REARM_US} us tick armed at the boot rate: {count} of {REARM_TICKS} fired at {at:?} us by SYSTIMER \
             (want each period +- {REARM_TOL_US}, worst error {worst} us), missed {missed}, monotonic clock \
             {us0} -> {us1} us ({mono} us)"
        ),
    );
    kprintln!("PERF kernel.timer_rearm err_us={worst} switch_us={switch_us}");
}

/// 10k CLINT ticks through the CLIC and the real trap vector, taken from the kernel's wait loop.
fn timer(t: &mut Tally) {
    begin("timer");
    let mtvec = hw::trap::mtvec();
    record(t, "trap.mtvec", Some(mtvec & 3 == 3), format_args!("mtvec={mtvec:#010x} (mode 3 = CLIC)"));
    let before = hw::clic::line(lichen_kcore::trap::IRQ_MTIMER as usize);
    let gen_no = crate::timebase::gen_no();
    let period = crate::timebase::us_to_ticks(TICK_US);
    kprintln!("timer: mtimectl={:#x} line 7 before ip/ie/attr/ctl {before:?}", hw::clint::ctl());
    platform::flush();
    // Nothing prints while the tick runs: the UART pump runs with MIE clear and would delay ticks.
    let thresh = mtrap::tick_start(period, TICKS);
    let armed = hw::clic::line(lichen_kcore::trap::IRQ_MTIMER as usize);
    let start = hw::clint::mtime();
    let deadline = start + period * (TICKS as u64 + 1000);
    while mtrap::tick_count() < TICKS && hw::clint::mtime() < deadline {
        mtrap::wait_irq();
    }
    let elapsed = hw::clint::mtime() - start;
    let Some(tick) = mtrap::tick_stop() else {
        record(t, "timer.ticks", Some(false), format_args!("tick state vanished"));
        return;
    };
    let s = tick.stats;
    kprintln!("timer: line 7 armed {armed:?}, threshold read back {thresh:#x}");
    record(
        t,
        "timer.ticks",
        Some(s.count == TICKS),
        format_args!(
            "{} of {TICKS} ticks in {} us (period {TICK_US} us)",
            s.count,
            crate::timebase::ticks_to_us(elapsed)
        ),
    );
    let tol = crate::timebase::us_to_ticks(TICK_TOL_US);
    record(
        t,
        "timer.period",
        Some(s.stable(period, tol)),
        format_args!(
            "gap min/mean/max {}/{}/{} ticks (want {period} +- {tol}), latency min/max {}/{} ticks, missed {}",
            s.gap_min,
            s.gap_mean().unwrap_or(0),
            s.gap_max,
            s.lat_min,
            s.lat_max,
            s.missed
        ),
    );
    let hz = crate::timebase::hz_in(gen_no);
    let jitter = lichen_kcore::perf::jitter_max(period, s.gap_min, s.gap_max);
    kprintln!(
        "perf: kernel.timer_jitter_core0 = core 0's tick, max |gap - {TICK_US} us|; core 0 in wfi, nothing printing"
    );
    kprintln!(
        "PERF kernel.timer_jitter_core0 max_us={} p2p_us={} n={} period_us={TICK_US}",
        Us { ticks: jitter, hz },
        Us { ticks: s.gap_max.saturating_sub(s.gap_min), hz },
        s.count
    );
    let stray = mtrap::stray_irqs();
    record(t, "timer.stray", Some(stray == 0), format_args!("{stray} interrupt(s) other than the tick"));
}

/// An M-mode illegal instruction goes through the trap vector and the fault dump (mcause, mepc, mtval, ICM record).
fn fault(t: &mut Tally) {
    begin("mfault");
    let pc = planted_fault as *const () as usize as u32;
    mtrap::expect_fault(pc);
    // SAFETY: planted_fault is one illegal word and a ret; the armed handler skips the word, so the call returns.
    unsafe { planted_fault() };
    match mtrap::take_caught() {
        Some(c) => {
            let d = lichen_kcore::trap::decode(c.cause);
            record(
                t,
                "trap.mfault",
                Some(!d.interrupt && d.code == lichen_kcore::trap::EXC_ILLEGAL && d.mpp == 3 && c.epc == pc),
                format_args!("mcause={:#010x} mepc={:#010x} (want {pc:#010x}) mtval={:#010x}", c.cause, c.epc, c.tval),
            );
        }
        None => record(t, "trap.mfault", Some(false), format_args!("the planted fault never trapped")),
    }
}

fn fnaddr(f: unsafe extern "C" fn()) -> usize {
    f as *const () as usize
}

fn fault_line(u: &mtrap::URun) -> (u16, u32, u32) {
    u.fault.map_or((0xFFF, 0, 0), |f| (lichen_kcore::trap::decode(f.cause).code, f.epc, f.tval))
}

/// Core 0's PMP discovery and the U stub view: the stub page R+X, the data page R+W and zeroed. Every U row after it
/// relies on both, so check-b, which skips the U rows, runs this alone. Returns U's stack top.
fn u_page() -> usize {
    begin("pmp");
    crate::pmp::report();
    // SAFETY: linker symbols; only their addresses are used.
    let (utext, udata) = unsafe { (addr(&_utext), addr(&_udata)) };
    // The U data page is NOLOAD: whatever the ROM or an earlier stage left there is not U's to read. The text page is
    // part of the loaded image (padded with zeros by the linker), so its tail needs no clearing.
    // SAFETY: the page is kernel-owned NOLOAD memory that no one else uses yet.
    unsafe { core::ptr::write_bytes(udata as *mut u8, 0, UPAGE) };
    crate::pmp::apply(utext, udata, UPAGE);
    kprintln!("pmp: U view text {utext:#x} R+X, data {udata:#x} R+W ({UPAGE} B each), rest denied");
    udata + UPAGE
}

/// U-mode under PMP (#612 checkpoint 1 U cases, checkpoint 2 first rows): the stub page R+X, the data page R+W,
/// everything else denied by an explicit deny-all entry.
fn user(t: &mut Tally) {
    let sp = u_page();
    // SAFETY: linker symbols; only their addresses are used.
    let (udata, kram) = unsafe { (addr(&_udata), addr(&_sbss)) };

    begin("u.echo");
    let u = mtrap::run_u(fnaddr(u_echo), sp, 0x1234, 0);
    record(
        t,
        "u.ecall",
        Some(u.echoes == 1 && u.exit == Some(0x1235) && u.fault.is_none()),
        format_args!(
            "U ecall round trip: {} echo(es), exit a0={:x?}, mintstatus {:#x}",
            u.echoes,
            u.exit,
            hw::trap::mintstatus()
        ),
    );

    begin("u.grant");
    let st = mtrap::run_u(fnaddr(u_store), sp, udata, 0xA5A5_0612);
    let ld = mtrap::run_u(fnaddr(u_load), sp, udata, 0);
    // SAFETY: the U data page is NOLOAD kernel-owned memory the kernel may read.
    let m_view = unsafe { core::ptr::read_volatile(udata as *const u32) };
    record(
        t,
        "u.grant",
        Some(st.exit.is_some() && ld.exit == Some(0xA5A5_0612) && m_view == 0xA5A5_0612),
        format_args!(
            "U store+load of its data page: store {:?}, load {:x?}, M reads {m_view:#x}",
            st.exit.is_some(),
            ld.exit
        ),
    );

    // Each must be refused by the PMP: load-access-fault (5) with mtval = the address.
    let denied: [(&str, usize); 6] = [
        ("u.deny.kram", kram),
        ("u.deny.peri", 0x500C_A01C),
        ("u.deny.lpram", 0x5010_8000),
        ("u.deny.uncached", udata + 0x4000_0000),
        ("u.deny.cache-mon", 0x3FF0_0000),
        ("u.deny.cache-ctl", 0x3FF1_0000),
    ];
    for (id, a) in denied {
        begin(id);
        let u = mtrap::run_u(fnaddr(u_load), sp, a, 0);
        let (code, epc, tval) = fault_line(&u);
        record(
            t,
            id,
            Some(code == 5 && tval as usize == a && epc as usize == fnaddr(u_load) && u.exit.is_none()),
            format_args!(
                "U load {a:#010x}: code {code} ({}) mepc {epc:#x} mtval {tval:#x}",
                lichen_kcore::trap::exception_name(code)
            ),
        );
    }
    begin("u.deny.kram-store");
    let u = mtrap::run_u(fnaddr(u_store), sp, kram, 0xBAD);
    let (code, _, tval) = fault_line(&u);
    record(
        t,
        "u.deny.kram-store",
        Some(code == 7 && tval as usize == kram),
        format_args!(
            "U store {kram:#010x}: code {code} ({}) mtval {tval:#x}",
            lichen_kcore::trap::exception_name(code)
        ),
    );

    begin("u.preempt");
    mtrap::tick_start(crate::timebase::us_to_ticks(100), u32::MAX);
    let u = mtrap::run_u(fnaddr(u_spin_illegal), sp, U_SPIN, 0);
    let tick = mtrap::tick_stop();
    let (code, epc, _) = fault_line(&u);
    let want = fnaddr(u_illegal_at);
    record(
        t,
        "u.preempt-illegal",
        Some(code == lichen_kcore::trap::EXC_ILLEGAL && epc as usize == want && u.preempts >= 3),
        format_args!(
            "U spin {U_SPIN} then illegal: {} preemption(s), {} tick(s), fault code {code} at {epc:#x} (want {want:#x})",
            u.preempts,
            tick.map_or(0, |k| k.stats.count)
        ),
    );
}
