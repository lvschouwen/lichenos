//! Power-off (#631 increment 2): the kernel side of `kcore::power`. The system service books the op (`Book`); once its
//! reply has gone `drive` runs the sequencer on core 0, each step through the platform, with no wait on the display, the
//! shell or an app (v2 #281): a step that has no path yet is logged and counts as done, and every other step has a
//! deadline in the sequencer.
//!
//! SyncStorage spans serve passes: the block service tells fs (`blk::sync_ask`, BLK `SHUTDOWN`), fs flushes its volume
//! and answers; fs polls, so core 1 keeps running. After its answer the block service takes no further write. A silent
//! fs is passed at the step's deadline, and the line below says that unsynced data was lost.
//!
//! What is not wired yet, and what it costs:
//! - StopApps / Notify: nothing asks the apps; the core-1 stall at the end stops them mid-instruction.
//! - BacklightOff: the backlight is the C6's (LEDC) and nothing asks it over the link; HoldC6 stops the PWM source.
//! - DeepSleep: PMU deep sleep (`hw::sleep`) with no wake source in prod; EN reset or a power cycle boots again. Whether
//!   the IP5306 then sees under about 50 mA and cuts the 5 V after about 32 s needs a run on battery (no USB power). The
//!   panel and the card keep their supplies.
#[cfg(feature = "kcold")]
use super::blk;
use crate::global::Global;
use crate::kprintln;
use crate::platform::{self, hw};
#[cfg(feature = "kcold")]
use core::sync::atomic::{AtomicBool, Ordering};
use lichen_kcore::power::{Book, End};
#[cfg(feature = "kcold")]
use lichen_kcore::power::{Sequencer, Step};

/// Core 0 only (the system service's calls and the serve pass), never re-entered.
static BOOK: Global<Book> = Global::new(Book::new());
#[cfg(feature = "kcold")]
static SEQ: Global<Sequencer> = Global::new(Sequencer::new());

/// `SyncStorage`'s bit in `Sequencer::skipped` (its index in `kcore::power::STEPS`).
#[cfg(feature = "kcold")]
const SYNC_BIT: u8 = 1 << 2;
#[cfg(feature = "kcold")]
static THERMAL: AtomicBool = AtomicBool::new(false);

/// The booked power-off is a thermal one: arm the backstop.
#[cfg(feature = "kcold")]
pub(super) fn set_thermal() {
    THERMAL.store(true, Ordering::Relaxed);
}

/// The booked op book.
pub(super) fn book() -> &'static mut Book {
    // SAFETY: core 0's serve pass and the system service share one thread of control; no borrow outlives its call.
    unsafe { BOOK.get() }
}

/// The images without the cold blob are bench images with no services: nothing to sync or log, the C6 down and sleep.
#[cfg(not(feature = "kcold"))]
pub(super) fn drive(_now_ms: u32) {
    hw::c6::hold_through_sleep();
    hw::sleep::prepare(wake_secs());
    halt(End::Sleep);
}

/// One serve pass of a booked power-off at uptime `now_ms` (idempotent: the first call begins the sequence).
#[cfg(feature = "kcold")]
pub(super) fn drive(now_ms: u32) {
    // the sequencer's last step hands back: the end state runs from internal RAM, not from the cold code in PSRAM
    if let Some(end) = lichen_kcore::power::end_of(drive_cold(now_ms).ok()) {
        halt(end);
    }
}

// Cold (#842): it runs once per power-off. True when the sequence reached its end, with the sleep state written.
#[cfg(feature = "kcold")]
crate::kcold_fn!(12, __kcold_entry_12, drive_cold(now_ms: u32) -> bool {
    // SAFETY: as `book`.
    let seq = unsafe { SEQ.get() };
    seq.begin(now_ms, THERMAL.load(Ordering::Relaxed));
    // ignored unless the sync is the step that runs
    if blk::synced() {
        seq.done(Step::SyncStorage);
    }
    while let Some(step) = seq.poll(now_ms) {
        if step == Step::DeepSleep {
            hw::sleep::prepare(wake_secs());
            return true;
        }
        if run(step, seq.skipped()) {
            seq.done(step);
        }
    }
    false
});

/// Starts `step`; true when it is finished already.
#[cfg(feature = "kcold")]
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn run(step: Step, skipped: u8) -> bool {
    match step {
        // no path yet (module docs)
        Step::StopApps | Step::Notify => {}
        Step::SyncStorage => {
            if blk::sync_ask() {
                kprintln!("kernel: power-off: waiting for fs to sync");
                return false;
            }
            kprintln!("kernel: power-off: no fs, nothing to sync");
        }
        Step::BacklightOff => {
            let sync = match (blk::synced(), skipped & SYNC_BIT != 0) {
                (true, _) => "done",
                (false, true) => "TIMED OUT, data lost",
                (false, false) => "not needed",
            };
            kprintln!("kernel: power-off: storage sync {sync}");
        }
        Step::HoldC6 => {
            hw::c6::hold_through_sleep();
            let held = if hw::sleep::pad_held(hw::c6::EN_PIN) { "1" } else { "0" };
            kprintln!("kernel: power-off: C6 held in reset, pad hold {held}");
        }
        Step::DeepSleep => {}
    }
    true
}

/// The sys-dev image wakes this long after it went down, so the bench can prove the sleep (the ROM names the reset) and
/// gets its badge back. On battery the IP5306 has cut the 5 V long before (about 32 s). Prod never wakes.
const DEV_WAKE_SECS: u32 = 60;
/// After the dev wake: the watchdog's reset when that wake did not come.
const DEV_BACKSTOP_MS: u32 = 90_000;
/// And this much later a reset of the LP domain as well.
const DEV_RTC_RESET_MS: u32 = 20_000;

#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn wake_secs() -> Option<u32> {
    cfg!(feature = "sys-dev").then_some(DEV_WAKE_SECS)
}

/// The end state: core 1 stalled, the RWDT off, then PMU deep sleep (`sleep::prepare` has run). Never returns: a PMU
/// that does not sleep, and a sequence that could not run, leave core 0 parked in `wfi` with every wake off. Resident:
/// the clock and the supply move under it, and it must work without the cold code.
fn halt(end: End) -> ! {
    if end == End::Park {
        hw::c6::hold_through_sleep();
        kprintln!("kernel: power-off: cold code not ready, C6 held, parked without deep sleep");
    } else {
        kprintln!("kernel: power-off: deep sleep");
    }
    platform::flush();
    // SAFETY: core 1 was started by the boot; nothing waits on it from here on and the badge is going dark.
    unsafe {
        let _ = hw::core1::stall(100_000);
    }
    // sys-dev keeps the watchdog running through the sleep: if the wake fails, it brings the badge back with the PMU's
    // and the LP timer's state still there (`sleep::take_trace`)
    if end == End::Sleep && cfg!(feature = "sys-dev") {
        hw::rwdt::set_sleep_backstop(DEV_BACKSTOP_MS, DEV_RTC_RESET_MS);
    } else {
        hw::rwdt::off();
    }
    if end == End::Sleep {
        hw::sleep::enter();
        kprintln!("kernel: power-off: sleep refused");
        platform::flush();
    }
    platform::park()
}
