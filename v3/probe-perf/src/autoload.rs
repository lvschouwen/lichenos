//! Cache autoload and manual preload (#648 P3b): the register access. The words come from `lichen_perflab::autoload` (host-tested).
//!
//! Safety rules this file implements:
//! - the first action of every image is `dump()`: the LIVE registers, before anything is written (a retained setting shows here);
//! - `off_raw()` is one bounded pass of plain writes with nothing printed, called on every exit (normal end, failure, panic, trap
//!   on either core) and before every cache maintenance call (`suspend`) and region reuse; `off_verify()` reads it back and prints;
//! - sections cover only the plan's window (`window::AUTOLOAD_*`: mapped, outside the #620 hole, with a guard);
//! - the retention suite is the one place that leaves an engine armed on purpose, behind `RETAINED` and an explicit CHECK.
use crate::con::{check, pass_if};
use crate::hw::{ticks, TICK_HZ};
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use lichen_kcore::check::Verdict;
use lichen_perflab::autoload::*;
use lichen_platform_esp32p4::mmio::{read32, write32};

/// The retention suite armed an engine and means to leave it so.
static RETAINED: AtomicBool = AtomicBool::new(false);
/// Bounded waits: an engine that never reports DONE must not hang the run.
const POLLS: u32 = 200_000;

fn rd(off: usize) -> u32 {
    // SAFETY: a cache controller register of this chip (CACHE + a documented offset), read.
    unsafe { read32(CACHE + off) }
}
fn wr(off: usize, v: u32) {
    // SAFETY: as `rd`; every caller writes words built by perflab::autoload for a window the plan validated.
    unsafe { write32(CACHE + off, v) }
}

fn wait_done(ctrl: usize) -> bool {
    for _ in 0..POLLS {
        if rd(ctrl) & CTRL_DONE != 0 {
            return true;
        }
    }
    false
}

/// ROM `rtc_get_reset_reason(cpu)` (esp32p4.rom.ld, rev 1.0 and eco0_4 agree).
fn reset_reason() -> u32 {
    // SAFETY: a fixed ROM entry point of this chip: a pure read of the reset-cause register.
    unsafe {
        let f: extern "C" fn(u32) -> u32 = core::mem::transmute(0x4FC0_0018usize);
        f(0)
    }
}

/// What the registers hold right now, printed before anything is touched. True when any engine or preload was on.
pub fn dump() -> bool {
    pl!("autoload: reset reason {} (ROM rtc_get_reset_reason, core 0)", reset_reason());
    let mut live_on = false;
    for u in UNITS {
        let c = rd(u.ctrl);
        live_on |= !engine_off(c);
        pl!("autoload live {}: ctrl={c:#010x}", u.name);
        for (i, (a, s)) in u.sct.iter().enumerate() {
            pl!("autoload live {} sct{i}: addr={:#010x} size={:#010x}", u.name, rd(*a), rd(*s));
        }
    }
    for p in PRELOADS {
        let c = rd(p.ctrl);
        live_on |= !preload_idle(c);
        pl!("autoload live pre-{}: ctrl={c:#010x} addr={:#010x} size={:#010x}", p.name, rd(p.addr), rd(p.size));
    }
    for (name, off) in OTHER {
        pl!("autoload live {name}: {:#010x}", rd(off));
    }
    check(
        "648.autoload.live",
        Verdict::Info,
        format_args!(
            "{} at the first action of this image",
            if live_on { "an engine or preload was ON" } else { "all off" }
        ),
    );
    live_on
}

/// Every engine and preload off and idle, as the registers say.
pub fn all_off() -> bool {
    // DONE too: an engine with ENA clear that still reports busy is not off (rev-648p M2)
    UNITS.iter().all(|u| {
        let c = rd(u.ctrl);
        engine_off(c) && c & CTRL_DONE != 0
    }) && PRELOADS.iter().all(|p| preload_idle(rd(p.ctrl)))
}

/// Turn everything off: plain writes, bounded, nothing printed. Safe on any path and any number of times.
pub fn off_raw() -> bool {
    RETAINED.store(false, Relaxed);
    for u in UNITS {
        wr(u.ctrl, 0);
    }
    for p in PRELOADS {
        if rd(p.ctrl) & PRE_ENA != 0 {
            wr(p.ctrl, 0);
        }
    }
    // a timeout is not printed here (this runs on trap paths); `all_off` then reads not-off and the callers fail on it
    UNITS.iter().all(|u| wait_done(u.ctrl))
}

/// The raw off for the common exit: not while the retention suite holds its armed state on purpose (a trap or panic calls `off_raw`
/// itself, which clears that state first).
pub fn exit_raw() {
    if !RETAINED.load(Relaxed) {
        off_raw();
    }
}
pub fn retained() -> bool {
    RETAINED.load(Relaxed)
}

/// The CHECK of the off path, printed before END (and by the arm switches when they fail).
pub fn off_verify() -> bool {
    let ok = all_off();
    pass_if(ok, "648.autoload.off", format_args!("every engine and preload off and idle, read back"));
    ok
}

/// The way out of a run: off and verified, except for the retention suite's deliberate armed state.
pub fn finish() {
    if RETAINED.load(Relaxed) {
        check(
            "648.autoload.retain",
            Verdict::Info,
            format_args!("autoload LEFT ARMED on purpose (the retention suite); the next image reads it first"),
        );
        return;
    }
    off_raw();
    off_verify();
}

/// Write the sections of `plan` and enable the engines, then read the control words back. False (everything off again) when a
/// read-back differs.
pub fn apply(plan: &Plan) -> bool {
    if !off_raw() {
        return false;
    }
    let mut ok = true;
    let mut arm = |u: Unit, w: Option<Words>| {
        let Some(w) = w else { return };
        wr(u.sct[0].0, w.addr0);
        wr(u.sct[0].1, w.size0);
        for (a, s) in &u.sct[1..] {
            wr(*a, 0);
            wr(*s, 0);
        }
        wr(u.ctrl, w.ctrl);
        let live = rd(u.ctrl);
        let same = ctrl_matches(w.ctrl, live) && rd(u.sct[0].0) == w.addr0 && rd(u.sct[0].1) == w.size0;
        if !same {
            pl!("autoload: {} read back ctrl={live:#010x}, wanted {:#010x}", u.name, w.ctrl);
        }
        ok &= same;
    };
    arm(L1D, plan.l1d);
    arm(L2, plan.l2);
    arm(IC0, plan.ic);
    arm(IC1, plan.ic);
    if !ok {
        off_raw();
    }
    ok
}

/// Control words of the engines, to put back after a cache maintenance call.
#[derive(Clone, Copy)]
pub struct Saved([u32; 4]);

/// Stop the engines for a maintenance call (the ROM sync loops are not known to hold off a prefetch): clear ENA, wait for DONE.
/// Does nothing but read when nothing is armed.
pub fn suspend() -> Saved {
    let mut s = [0; 4];
    for (i, u) in UNITS.iter().enumerate() {
        s[i] = rd(u.ctrl) & CTRL_WRITE_MASK;
        if s[i] & CTRL_ENA != 0 {
            wr(u.ctrl, s[i] & !CTRL_ENA);
        }
    }
    for (i, u) in UNITS.iter().enumerate() {
        if s[i] & CTRL_ENA != 0 && !wait_done(u.ctrl) {
            crate::con::check("648.autoload.suspend", Verdict::Fail, format_args!("{} did not report DONE", u.name));
        }
    }
    Saved(s)
}
pub fn resume(s: Saved) {
    for (i, u) in UNITS.iter().enumerate() {
        if s.0[i] & CTRL_ENA != 0 {
            wr(u.ctrl, s.0[i]);
        }
    }
}

/// Start a manual preload of `[addr, addr + len)` (cached alias, line aligned, `len` within the register's size field).
pub fn preload_start(p: &Preload, addr: usize, len: u32) {
    wr(p.addr, addr as u32);
    wr(p.size, len);
    wr(p.ctrl, PRE_ENA);
}
/// Wait until the preload is done (hardware clears ENA), bounded at 20 ms. False on timeout, with the logic reset.
pub fn preload_wait(p: &Preload) -> bool {
    let t0 = ticks();
    while rd(p.ctrl) & PRE_ENA != 0 {
        if ticks() - t0 > TICK_HZ / 50 {
            wr(p.ctrl, 0);
            check("648.preload", Verdict::Fail, format_args!("{} preload did not finish in 20 ms", p.name));
            return false;
        }
    }
    true
}

/// The retention suite: arm the smallest setting (L2, miss, one 64 KB section at `RETAIN_START`) and leave it armed.
/// The caller ends the run (END is printed with `finish`) and lets the chip reset.
pub fn retain_arm() -> bool {
    use lichen_perflab::window::{RETAIN_LEN, RETAIN_START};
    let Ok(plan) = plan(Knob::RETAIN, RETAIN_START, RETAIN_LEN) else {
        check("648.autoload.retain", Verdict::Fail, format_args!("the retention window is refused"));
        return false;
    };
    let ok = apply(&plan);
    pass_if(
        ok,
        "648.autoload.armed",
        format_args!(
            "L2 miss autoload, section {:#010x} + {:#x}, left on across the reset that follows",
            plan.window.0, plan.window.1
        ),
    );
    if ok {
        RETAINED.store(true, Relaxed);
    }
    ok
}
