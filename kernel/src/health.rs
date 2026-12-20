//! Kernel health (#659 phase 2, prod only): the RWDT fed from the healthy path, the crash record, the bounded reset
//! and `bootstate::confirm_good`. The policy is `lichen_kcore::crash` (host-tested); this is the glue.
//!
//! - Heartbeats: each rearm bumps the hart's counter (`beat`, from `platform::timer_rearm`): core 1's trap path and
//!   idle loop on its tick only, so core 1 stuck with its tick dead stops beating; core 0's serve loop on every pass,
//!   doorbell wakes included (#659 phase 2e), so core 0's beat says its serve loop runs (review-659-2e L3).
//! - `ready` (core 0, after `kernel ready`): takes the RWDT over at `RWDT_MS` (the stage handed it over at 10 s) and
//!   starts the watch. `poll` (core 0's serve loop) feeds only when both heartbeats advanced, confirms the boot after
//!   `CONFIRM_MS` healthy, clears the crash count after `STABLE_MS`, and turns a heartbeat silent for `HANG_MS` into a
//!   hang crash.
//! - Crash: `record` on the hart that failed (first writer wins: core 1's record survives core 0's follow-up stop; the
//!   store's this-boot mark makes that hold even for a record that gets past `RECORDED`, #693),
//!   then `reset_or_halt` on core 0: a system reset while the run of crash resets is within `RESET_BUDGET`, else the
//!   RWDT off and park. The RWDT stays armed through the dump, so a hung crash path still resets.
//!
//! Armed (RWDT, crash store, reset) only on a stage boot, or in the `health-bench` image: a load-ram prod run keeps the
//! dev path (no watchdog, log and park), so every other bench of the prod image behaves as before.
#![cfg(not(feature = "check"))]
use crate::global::Global;
use crate::kprintln;
use crate::platform::hw;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
pub use lichen_kcore::crash::BootFacts;
use lichen_kcore::crash::{self as kc, Action, Kind, Record, Watch};
use lichen_kcore::gate::{self, Degraded};

static BEATS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
/// Set by `arm` (a stage boot, from BootInfo on; the bench image always): a crash is stored and resets, and `ready`
/// takes the RWDT over.
static ARMED: AtomicBool = AtomicBool::new(false);
/// What the boot handed over (`arm`); the default (load-ram) until then. Core 0 only.
static FACTS: Global<BootFacts> = Global::new(BootFacts { stage: false, trial: false, reset_reason: 0 });
/// The first crash of this boot is recorded; later ones (core 0 stopping after core 1) keep it. A fast path only: the
/// authority is the store's this-boot mark (`kc::on_crash`), which held where this flag did not (#693).
static RECORDED: AtomicBool = AtomicBool::new(false);
/// `arm` could not clear the previous crash's this-boot mark (the write did not read back): reported by `ready`, as
/// `arm` runs before the console is up (review-693 L1).
static MARK_KEPT: AtomicBool = AtomicBool::new(false);
/// Set once the recording hart has finished with the store (written or not): `reset_or_halt` must read the count it
/// left, not the one before (review-659-2d L4).
static STORED: AtomicBool = AtomicBool::new(false);
/// How long core 0 waits for another hart's record to land before it resets on whatever the store holds.
const STORED_WAIT_US: u64 = 1_000;
/// The degraded-boot gate's answer (#682 K1), set once by prod's boot before `ready`; core 0 only.
static DEGRADED: Global<Option<Degraded>> = Global::new(None);
/// Core 0's watch, set by `ready`, used only by `poll`.
static WATCH: Global<Option<Watch>> = Global::new(None);

/// Core 0 only: RWDT feeds so far and the time of the last one (ms), for `feed_stats`.
static FEEDS: Global<(u32, u64)> = Global::new((0, 0));

/// The kernel's RWDT feed tracking, for the console's `wdt` command (#660).
#[derive(Debug, Clone, Copy)]
pub struct FeedStats {
    /// The kernel owns the RWDT and feeds it (a stage boot, or the bench image).
    pub armed: bool,
    pub feeds: u32,
    /// Since the last feed; None before the first one.
    pub since_feed_ms: Option<u64>,
    /// The armed timeout as the hardware holds it (0 when it is off).
    pub timeout_ms: u64,
}

/// Feed tracking. Core 0 only (the serve loop and its services).
pub fn feed_stats() -> FeedStats {
    debug_assert!(crate::smp::hartid() == 0, "feed_stats is core 0 only");
    // SAFETY: core 0 only; a copy, the borrow ends here.
    let (feeds, last) = unsafe { *FEEDS.get() };
    let armed = ARMED.load(Ordering::Acquire);
    FeedStats {
        armed,
        feeds,
        since_feed_ms: (feeds > 0).then(|| now_ms().saturating_sub(last)),
        timeout_ms: if hw::rwdt::enabled() { hw::rwdt::timeout_ms() } else { 0 },
    }
}

/// The bench image's fault injection (`LICHEN_HEALTH_BENCH` at build time): `hang` silences core 1's heartbeat,
/// `wdt` stops core 0's feed, `panic` panics core 0, each `BENCH_AT_MS` after `ready`; `budget` seeds the store at
/// the reset budget first, so its panic halts; `safe` makes the boot SAFE for the degraded-boot gate (#682), so a
/// load-ram run shows `apps: none (SAFE)` with core 1 idle.
#[cfg(feature = "health-bench")]
const BENCH: &str = match option_env!("LICHEN_HEALTH_BENCH") {
    Some(m) => m,
    None => "",
};
#[cfg(feature = "health-bench")]
const BENCH_AT_MS: u64 = 20_000;
#[cfg(feature = "health-bench")]
static BENCH_START: Global<u64> = Global::new(0);
#[cfg(feature = "health-bench")]
static BENCH_ON: AtomicBool = AtomicBool::new(false);

/// Start of the oldest bounded forward core 1 waits on (the low 32 bits of ms, never 0; 0 for none; RV32 has no 64-bit atomics): core 1 writes it as calls begin and end.
static FORWARD_SINCE: AtomicU32 = AtomicU32::new(0);

/// Core 1's forwarded WRITE and SHM_CREATE calls in flight, as `Calls::oldest_bounded` says (#676 L3).
/// Core 1 is the only writer: each hart has its own Kernel, so core 0's empty calls table would store 0 and clear
/// a stall core 1 recorded, failing the L3 gate open.
pub fn forward_pending(oldest: Option<u64>) {
    if crate::smp::hartid() & 1 != 1 {
        return;
    }
    FORWARD_SINCE.store(oldest.map_or(0, |t| (t as u32).max(1)), Ordering::Relaxed);
}

/// A bounded forward has gone unanswered past its limit: the request is lost, and every caller blocked on it stays
/// blocked. Core 1 must not look alive then (its idle loop would beat on every tick and keep the RWDT fed for ever).
fn forward_stalled() -> bool {
    let t = FORWARD_SINCE.load(Ordering::Relaxed);
    // wrapping: an age below 2^31 ms (24 days) is right across the 32-bit wrap
    t != 0 && lichen_kcore::forward::stalled(Some(0), u64::from((now_ms() as u32).wrapping_sub(t)))
}

/// This hart's tick: the healthy path. Wrapping, compared for change only.
pub fn beat() {
    let h = crate::smp::hartid() & 1;
    if h == 1 && forward_stalled() {
        return;
    }
    #[cfg(feature = "health-bench")]
    if h == 1 && BENCH == "hang" && BENCH_ON.load(Ordering::Relaxed) {
        return;
    }
    BEATS[h].fetch_add(1, Ordering::Relaxed);
}

fn beats() -> [u32; 2] {
    [BEATS[0].load(Ordering::Relaxed), BEATS[1].load(Ordering::Relaxed)]
}

fn now_ms() -> u64 {
    lichen_kcore::timebase::ticks_to_us(hw::clint::mtime(), crate::timebase::hz()) / 1000
}

/// Arm the crash path (store and reset) from the moment the BootInfo is accepted, so a stop or panic anywhere in boot
/// is recorded and counted too (the stage's 10 s RWDT is still running then; `ready` retimes it). kmain's
/// `bootstate::at_boot` calls it; the bench image arms from the start.
pub fn arm(facts: BootFacts) {
    // SAFETY: core 0 at boot, before core 1 runs and before anything reads FACTS.
    unsafe { *FACTS.get() = facts };
    // The previous boot's crash is counted: clear its this-boot mark so this boot's own first crash counts (#693).
    // Before ARMED, so no crash of this boot can be recorded against the old mark. A stage boot finds it cleared
    // already (the stage owns it, #696); this is for the boots without one. Only word 1 changes and the mark is
    // outside the check, so a reset between the two writes leaves a valid record (#676 review-L1).
    if let Some(w) = kc::at_arm(hw::rwdt::crash_store_read()) {
        MARK_KEPT.store(!hw::rwdt::crash_store_write(w), Ordering::Relaxed);
    }
    ARMED.store(true, Ordering::Release);
}

/// Record the degraded-boot gate's answer (prod's boot, core 0, before `ready`): the watch expects core 0's heartbeat
/// only, the confirm writes no GOOD, and the console's `boot` reply names the reason.
pub fn set_degraded(d: Option<Degraded>) {
    // SAFETY: core 0 at boot, before `ready`, `poll` and the console read it; no other reference is live.
    unsafe { *DEGRADED.get() = d };
}

/// The health bench's `safe` injection (#682): the gate sees a SAFE boot without a BootInfo. Always false elsewhere.
pub fn bench_safe() -> bool {
    #[cfg(feature = "health-bench")]
    return BENCH == "safe";
    #[cfg(not(feature = "health-bench"))]
    false
}

/// The degraded-boot reason, None when the apps run. Core 0 only.
pub fn degraded() -> Option<Degraded> {
    // SAFETY: core 0 only; a copy, written once by `set_degraded` before anything reads it.
    unsafe { *DEGRADED.get() }
}

fn facts() -> BootFacts {
    // SAFETY: core 0 only (ready, poll, reset_or_halt); a copy, written once by `arm` before.
    unsafe { *FACTS.get() }
}

/// Core 0, once, after `kernel ready` and before `serve`.
pub fn ready() {
    #[cfg(feature = "health-bench")]
    if BENCH == "budget" {
        // The run of crash resets already at the budget: the bench's panic must halt, not reset.
        let seed = Record::new(Kind::Panic, 0, 0, 2, 0, None);
        let seed = Record { count: kc::RESET_BUDGET, ..seed };
        hw::rwdt::crash_store_write(seed.encode());
    }
    let armed = ARMED.load(Ordering::Acquire);
    let last = Record::decode(hw::rwdt::crash_store_read());
    match last {
        Some(r) => kprintln!("kernel: last crash: {}", Line(&r, None)),
        None => kprintln!("kernel: no crash record"),
    }
    if MARK_KEPT.load(Ordering::Relaxed) {
        kprintln!("kernel: crash store: this-boot mark not cleared (write failed): this boot's crash will not count");
    }
    if armed && facts().counts_rwdt_reset() {
        // #696: the stage decided (review-696 L2: say which case)
        let how = match kc::rwdt_case(last) {
            kc::RwdtCase::Counted => "counted by the stage as a hang, +1",
            kc::RwdtCase::Tail => "the tail of the crash recorded before it, +0",
            kc::RwdtCase::NewRun => "not counted, a new run",
        };
        kprintln!("kernel: this boot follows an RWDT reset (reason {}): {how}", facts().reset_reason);
    }
    if armed {
        hw::rwdt::set_timeout(kc::RWDT_MS);
        kprintln!(
            "kernel: RWDT {} ms, fed while both cores beat; confirm after {} s healthy",
            kc::RWDT_MS,
            kc::CONFIRM_MS / 1000
        );
    } else {
        kprintln!("kernel: load-ram: RWDT not armed, a crash parks (no reset, nothing stored)");
    }
    let now = now_ms();
    // SAFETY: core 0, before `serve` (the only caller of `poll`); no other reference to WATCH is live.
    unsafe { *WATCH.get() = Some(Watch::cores(now, beats(), gate::beating(degraded()))) };
    #[cfg(feature = "health-bench")]
    {
        // SAFETY: core 0 only, as WATCH.
        unsafe { *BENCH_START.get() = now };
        kprintln!("kernel: health bench, mode '{BENCH}' at +{} s, dry bootstate", BENCH_AT_MS / 1000);
    }
}

/// Core 0's serve loop, every pass.
pub fn poll() {
    let now = now_ms();
    // SAFETY: core 0's serve loop only; the borrow ends in this call.
    let Some(w) = (unsafe { WATCH.get() }).as_mut() else { return };
    let s = w.step(now, beats());
    #[cfg(feature = "health-bench")]
    let starve = bench(now);
    #[cfg(not(feature = "health-bench"))]
    let starve = false;
    if s.feed && !starve && ARMED.load(Ordering::Relaxed) {
        hw::rwdt::feed();
        // SAFETY: core 0's serve loop only, as WATCH.
        let f = unsafe { FEEDS.get() };
        f.0 = f.0.wrapping_add(1);
        f.1 = now;
    }
    if s.confirm {
        confirm();
        #[cfg(feature = "crash-test")]
        crash_test::arm(now);
    }
    #[cfg(feature = "crash-test")]
    {
        if s.stable {
            crash_test::stable(now);
        }
        crash_test::poll(now);
    }
    if s.stable && ARMED.load(Ordering::Relaxed) {
        #[cfg(not(feature = "health-bench"))]
        PENDING.fetch_or(WANT_STABLE, Ordering::Relaxed);
        #[cfg(feature = "health-bench")]
        stable();
    }
    #[cfg(not(feature = "health-bench"))]
    drive();
    if let Some(core) = s.hang {
        kprintln!("kernel: core {core} heartbeat silent for {} ms", kc::HANG_MS);
        record(Kind::Hang, core, 0, 0, 0, 6);
        crate::platform::exit(6);
    }
}

#[cfg(all(feature = "crash-test", feature = "health-bench"))]
compile_error!("crash-test and health-bench are separate bench images: build one or the other");

/// The #681 checklist kernel (feature `crash-test`): a recorded panic `AFTER_MS` after every confirm, before stable.
///
/// Bench (review-685 L3): flash it into ONE slot only, with a prod kernel GOOD in the other. In both slots (or as the
/// only bootable slot, today's table) the badge alternates SAFE boots forever and needs a USB reflash. Its normal boots
/// confirm it GOOD, so after checklist step 3 reflash that slot with prod: otherwise a GOOD fallback is left behind that
/// panics 15 s into every boot.
#[cfg(feature = "crash-test")]
mod crash_test {
    use crate::global::Global;
    const AFTER_MS: u64 = 5_000;
    /// The panic's time, set by the confirm; core 0 only.
    static AT: Global<Option<u64>> = Global::new(None);

    #[cfg(not(feature = "crash-test-late"))]
    pub fn arm(now: u64) {
        // SAFETY: core 0's serve loop only; no other reference is live.
        unsafe { *AT.get() = Some(now + AFTER_MS) };
        crate::kprintln!("kernel: crash test: panic in {} ms (after the confirm, before stable)", AFTER_MS);
    }

    #[cfg(not(feature = "crash-test-late"))]
    pub fn stable(_now: u64) {}

    /// The late variant (#681 "stable clears the count" row): early while this boot's stored count is below 2, else
    /// after `stable()` has cleared it. The count is the store's, as the stage and `ready` read it.
    #[cfg(feature = "crash-test-late")]
    pub fn arm(now: u64) {
        let count = super::Record::decode(super::hw::rwdt::crash_store_read()).map_or(0, |r| r.count);
        let at = super::kc::crash_test_late_at(count, now, AFTER_MS);
        // SAFETY: core 0's serve loop only; no other reference is live.
        unsafe { *AT.get() = at };
        match at {
            Some(at) => crate::kprintln!(
                "kernel: crash test late: EARLY armed, count {count}, panic in {} ms (before stable)",
                at - now
            ),
            None => crate::kprintln!("kernel: crash test late: LATE armed, count {count}, panic after stable"),
        }
    }

    /// The watch's stable step (681late L1: it moves when a late feed restarts the run, so the late panic follows it,
    /// not a fixed time after the confirm). `poll` runs `stable()` in the same pass, before this panic is due.
    #[cfg(feature = "crash-test-late")]
    pub fn stable(now: u64) {
        // SAFETY: core 0's serve loop only, as `arm`; the borrow ends in this call.
        let slot = unsafe { AT.get() };
        if slot.is_some() {
            return; // an EARLY arm (its panic precedes stable)
        }
        let at = super::kc::crash_test_late_after_stable(now);
        *slot = Some(at);
        crate::kprintln!("kernel: crash test late: stable, panic in {} ms", at - now);
    }

    pub fn poll(now: u64) {
        // SAFETY: as `arm`.
        if unsafe { *AT.get() }.is_some_and(|t| now >= t) {
            panic!("crash test: after the confirm");
        }
    }
}

/// `STABLE_MS` healthy on an armed boot: the slot a crash loop recovered to becomes GOOD and preferred first (#681
/// K2; the health bench writes no flash), then the crash count is cleared. When that write fails the count stays, as
/// the confirm keeps the backstop after a failed write: the next reset then goes straight back to this slot (row 6)
/// instead of crashing through the old preferred one first (review-685 L2; boot-core tests/crash_loop.rs).
fn stable() {
    #[cfg(not(feature = "health-bench"))]
    if GOOD_HELD.load(Ordering::Acquire) {
        // #640: a trial of the other slot is set; this slot's GOOD would cancel it
    } else if let Some(g) = crate::bootstate::stable_good(degraded().is_some()) {
        kprintln!("kernel: stable for {} s after a crash loop: {}", kc::STABLE_MS / 1000, GoodLine(g));
        if matches!(g, boot_core::bootstate_write::Good::Failed(_)) {
            kprintln!("kernel: crash count kept (the GOOD write failed)");
            return;
        }
    }
    if Record::decode(hw::rwdt::crash_store_read()).is_some() {
        hw::rwdt::crash_store_write([0, 0]);
        kprintln!("kernel: stable for {} s: crash count cleared", kc::STABLE_MS / 1000);
    }
}

#[cfg(feature = "health-bench")]
fn bench(now: u64) -> bool {
    // SAFETY: core 0 only.
    let due = now.saturating_sub(unsafe { *BENCH_START.get() }) >= BENCH_AT_MS;
    if due && !BENCH_ON.swap(true, Ordering::Relaxed) {
        kprintln!("kernel: health bench: '{BENCH}' now");
        if BENCH == "panic" || BENCH == "budget" {
            panic!("health bench panic");
        }
    }
    due && BENCH == "wdt"
}

/// The GOOD writes that are due (bits below). The confirm and the stable step only SET their bit; `drive` is the one
/// place that asks the service health window and the C6 gate and writes, so no path can write GOOD past either
/// (#783, #791, #734). A bit stays set until both hold: a service that never gets there, or a trial pair whose C6 is
/// not shown to be the paired image (`c6::good_gate`, closed at the latest `c6gate::GATE_MS` after boot), never lets
/// the boot be GOOD, and the stage's attempts roll the pair back.
#[cfg(not(feature = "health-bench"))]
static PENDING: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
#[cfg(not(feature = "health-bench"))]
const WANT_CONFIRM: u8 = 1;
#[cfg(not(feature = "health-bench"))]
const WANT_STABLE: u8 = 2;
/// This boot's confirm ran (its GOOD written, or none due).
#[cfg(not(feature = "health-bench"))]
static CONFIRMED: AtomicBool = AtomicBool::new(false);
/// This boot's stable step ran.
#[cfg(not(feature = "health-bench"))]
static STABLE_DONE: AtomicBool = AtomicBool::new(false);
/// The P4 update set TRIAL for the other slot (#640): no GOOD of the booted slot may follow, it would make the booted
/// slot preferred again and cancel the trial.
#[cfg(not(feature = "health-bench"))]
static GOOD_HELD: AtomicBool = AtomicBool::new(false);

/// Whether this boot's GOOD is behind it (#640: the P4 update starts only then): the confirm ran and no GOOD write is
/// due. False on load-ram and in the health bench (no real confirm).
#[cfg_attr(not(feature = "dev-p4up"), allow(dead_code))]
pub fn good_settled() -> bool {
    #[cfg(not(feature = "health-bench"))]
    {
        CONFIRMED.load(Ordering::Acquire) && PENDING.load(Ordering::Acquire) == 0
    }
    #[cfg(feature = "health-bench")]
    false
}

/// No GOOD of the booted slot from now on (#640, before the update writes TRIAL for the other slot). The crash count
/// is still cleared at stable.
#[cfg_attr(not(feature = "dev-p4up"), allow(dead_code))]
pub fn hold_good() {
    #[cfg(not(feature = "health-bench"))]
    GOOD_HELD.store(true, Ordering::Release);
}

/// Every pass: write the due GOOD(s) once the service health window allows (it uses its own clock, `svc`'s).
#[cfg(not(feature = "health-bench"))]
fn drive() {
    let due = PENDING.load(Ordering::Relaxed);
    if due == 0 || !crate::prod::may_confirm_good() || !c6_allows(now_ms()) {
        return;
    }
    PENDING.fetch_and(!due, Ordering::Relaxed);
    if due & WANT_CONFIRM != 0 {
        if !GOOD_HELD.load(Ordering::Acquire) {
            write_good();
        }
        CONFIRMED.store(true, Ordering::Release);
    }
    if due & WANT_STABLE != 0 {
        stable();
        STABLE_DONE.store(true, Ordering::Release);
    }
    // this boot's confirm and its stable step are both behind it: a core app that ends from here on is started again,
    // where before that its end withholds GOOD (#863). Either order of the two reaches this line with both set.
    if CONFIRMED.load(Ordering::Acquire) && STABLE_DONE.load(Ordering::Acquire) {
        crate::prod::good_written();
    }
}

/// The C6 part of the GOOD gate (#734, decision (A)): open for every boot but a trial of a slot with a C6 manifest,
/// which waits for the manager's verdict. A closed gate is reported once.
#[cfg(not(feature = "health-bench"))]
fn c6_allows(now: u64) -> bool {
    use lichen_kcore::c6gate::Gate;
    static TOLD: AtomicBool = AtomicBool::new(false);
    match crate::c6::good_gate(now) {
        Gate::Open => true,
        Gate::Wait => false,
        Gate::Closed(c) => {
            if !TOLD.swap(true, Ordering::Relaxed) {
                kprintln!(
                    "kernel: GOOD withheld: {} (no reset now; later boots use up the trial, then roll back)",
                    c.name()
                );
            }
            false
        }
    }
}

#[cfg(not(feature = "health-bench"))]
fn confirm() {
    if !(ARMED.load(Ordering::Acquire) && facts().confirms()) {
        // review-659-2d M3: without a BootInfo confirm writes nothing but would clear the stage's LP_STORE13 backstop.
        kprintln!(
            "kernel: healthy for {} s: no confirm (load-ram: the stage's backstop is left alone)",
            kc::CONFIRM_MS / 1000
        );
        return;
    }
    PENDING.fetch_or(WANT_CONFIRM, Ordering::Relaxed);
}

/// The confirm itself: GOOD for the booted slot (unless degraded) and the backstop cleared.
#[cfg(not(feature = "health-bench"))]
fn write_good() {
    let d = degraded();
    let c = crate::bootstate::confirm_good(d.is_some());
    match d {
        Some(d) => kprintln!(
            "kernel: healthy for {} s: confirm {} (degraded: {})",
            kc::CONFIRM_MS / 1000,
            Confirmed(&c),
            d.reason()
        ),
        None => kprintln!("kernel: healthy for {} s: confirm {}", kc::CONFIRM_MS / 1000, Confirmed(&c)),
    }
}

#[cfg(feature = "health-bench")]
fn confirm() {
    let d = crate::bootstate::dry::confirm_good();
    let seq = |r: Option<boot_core::bootstate::Record>| r.map_or(0, |r| r.seq);
    match d.confirm {
        Some(c) => kprintln!(
            "kernel: healthy for {} s: DRY confirm (RAM copy, no flash write; stand-in {}): {}; seq {} -> {}, slot states {:?}",
            kc::CONFIRM_MS / 1000,
            d.stand_in,
            Confirmed(&c),
            seq(d.before),
            seq(d.after),
            d.after.map(|r| [r.slots[0].state, r.slots[1].state])
        ),
        None => kprintln!("kernel: DRY confirm: the bootstate sectors could not be read"),
    }
}

/// By hand: a derived Debug of the record pulls in about 3 KB of formatting (review budget, prod).
struct Confirmed<'a>(&'a boot_core::bootstate_write::Confirm);
impl core::fmt::Display for Confirmed<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}, backstop cleared {}", GoodLine(self.0.good), self.0.backstop_cleared)
    }
}

/// What a GOOD write did, by hand for the same reason.
struct GoodLine(boot_core::bootstate_write::Good);
impl core::fmt::Display for GoodLine {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use boot_core::bootstate_write::Good;
        match self.0 {
            Good::Safe => write!(f, "nothing (SAFE or crash-loop boot)"),
            Good::NoBootInfo => write!(f, "nothing (no valid BootInfo)"),
            Good::NoWrite => write!(f, "no bootstate write (a foreign layout)"),
            Good::Wrote(r) => write!(f, "GOOD written, seq {}", r.seq),
            Good::Already => write!(f, "already GOOD"),
            Good::Failed(e) => write!(f, "FAILED {e:?}"),
        }
    }
}

/// The crash record line: what is stored, plus tval when it is this boot's.
struct Line<'a>(&'a Record, Option<usize>);
impl core::fmt::Display for Line<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let r = self.0;
        if r.by_stage() {
            // review-696 L1: the stage's record keeps an older epc word; no core, cause or epc of this hang exist
            return write!(
                f,
                "hang (an RWDT reset, recorded by the stage), crash {} in a row (budget {})",
                r.count,
                kc::RESET_BUDGET
            );
        }
        let kind = match r.kind {
            Kind::Stop => "stop",
            Kind::Panic => "panic",
            Kind::Hang => "hang",
        };
        write!(
            f,
            "{kind} core {} code {} mcause {}{} mepc {:#x}",
            r.core,
            r.code,
            if r.interrupt { "irq " } else { "" },
            r.cause,
            r.epc
        )?;
        if let Some(t) = self.1 {
            write!(f, " mtval {t:#x}")?;
        }
        write!(f, ", crash {} in a row (budget {})", r.count, kc::RESET_BUDGET)
    }
}

/// Record this boot's crash on the hart that failed: logged with cause, epc, tval and core, and stored when armed.
/// Only the first call of a boot records. Any hart, any state (the console is already raw on a fatal path).
pub fn record(kind: Kind, core: usize, mcause: u32, epc: u32, tval: usize, code: u32) {
    if RECORDED.swap(true, Ordering::AcqRel) {
        return;
    }
    let words = hw::rwdt::crash_store_read();
    let (r, how) = if ARMED.load(Ordering::Acquire) {
        match kc::on_crash(words, kind, core, mcause, code, epc) {
            (r, Some(w)) => (r, if hw::rwdt::crash_store_write(w) { "stored" } else { "not stored" }),
            (r, None) => (r, "kept: this boot's crash is already stored"),
        }
    } else {
        (Record::new(kind, core, mcause, code, epc, Record::decode(words)), "not stored")
    };
    STORED.store(true, Ordering::Release);
    kprintln!("KERNEL CRASH RECORD {} ({how})", Line(&r, Some(tval)));
}

/// Stop code 3: `trap::kernel_fault`, whose trap CSRs are the fault's own.
const KERNEL_FAULT: u32 = 3;

/// `record` on this hart, with its trap CSRs for a kernel fault. After a panic or any other stop they would be some
/// earlier trap's (the bench's panic showed the ROM's), so they are recorded as 0 rather than mislead.
pub fn record_here(kind: Kind, code: u32) {
    let (cause, epc, tval) = if kind == Kind::Stop && code == KERNEL_FAULT {
        (crate::csr::mcause(), crate::csr::mepc(), crate::csr::mtval())
    } else {
        (0, 0, 0)
    };
    record(kind, crate::smp::hartid(), cause as u32, epc as u32, tval, code);
}

/// Core 1 may have taken RECORDED and still be writing the store when core 0 stops on its own: wait (bounded) until it
/// is done, so the reset counts its crash. A hart that never finishes (it faulted mid-write) costs at most the wait.
fn wait_stored() {
    if !RECORDED.load(Ordering::Acquire) {
        return;
    }
    let deadline = hw::clint::mtime() + crate::timebase::us_to_ticks(STORED_WAIT_US);
    while !STORED.load(Ordering::Acquire) && hw::clint::mtime() < deadline {
        core::hint::spin_loop();
    }
}

/// How the owner gets past a halt (review-659-2d L5): a system reset keeps LP_STORE.
const HALT_HINT: &str = "power-cycle to retry; a reset keeps the count, 10 min healthy clears it";

/// Core 0 after the record: reset while the run of crash resets is within the budget; past it, the RWDT off and back
/// to the caller, which parks. Unarmed (load-ram): back to the caller at once.
pub fn reset_or_halt() {
    if !ARMED.load(Ordering::Acquire) {
        return;
    }
    wait_stored();
    let count = Record::decode(hw::rwdt::crash_store_read()).map_or(1, |r| r.count);
    let f = facts();
    if f.after_crash(count) == Action::Reset {
        let trial = if f.trial { ", a TRIAL: the stage's attempts bound it" } else { "" };
        kprintln!("kernel: system reset (crash {count} in a row, budget {}{trial})", kc::RESET_BUDGET);
        crate::platform::flush();
        hw::rwdt::system_reset();
    }
    hw::rwdt::off();
    kprintln!("kernel: {count} crash resets in a row: halted, RWDT off ({HALT_HINT})");
}
