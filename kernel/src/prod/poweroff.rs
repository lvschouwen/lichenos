//! Power-off (#631 increment 2): the kernel side of `kcore::power`. The system service books the op (`Book`); once its
//! reply has gone `drive` runs the sequencer on core 0, each step through the platform, with no wait on the display, the
//! shell or an app (v2 #281): a step that has no path yet is logged and counts as done, and every other step has a
//! deadline in the sequencer.
//!
//! What is not wired yet, and what it costs (the bench row decides what comes next):
//! - StopApps / Notify: nothing asks the apps; the core-1 stall at the end stops them mid-instruction.
//! - SyncStorage: fs-svc is a process and the kernel has no call into it: unsynced card data is LOST at a power-off.
//!   The system service must ask fs to sync first (a later increment), as v2's `sd_unmount` did. The fs protocol has
//!   SYNC now (#631), so a client can flush before it asks for POWER; a kernel-initiated power-off (battery, thermal)
//!   still cannot: the kernel is not an IPC client of a U-mode service.
//! - BacklightOff: the backlight is the C6's (LEDC); the C6 link is not in prod (#734). HoldC6 stops the PWM source.
//! - DeepSleep: the interim is a halt (core 1 stalled, the RWDT off, core 0 parked in `wfi` with every wake off), not
//!   PMU deep sleep. Whether the IP5306 sees under about 50 mA and cuts the 5 V after about 32 s is the bench question.
use crate::global::Global;
use crate::kprintln;
use crate::platform::{self, hw};
use core::sync::atomic::{AtomicBool, Ordering};
use lichen_kcore::power::{Book, Sequencer, Step};

/// Core 0 only (the system service's calls and the serve pass), never re-entered.
static BOOK: Global<Book> = Global::new(Book::new());
static SEQ: Global<Sequencer> = Global::new(Sequencer::new());

static THERMAL: AtomicBool = AtomicBool::new(false);

/// The booked power-off is a thermal one: arm the backstop.
pub(super) fn set_thermal() {
    THERMAL.store(true, Ordering::Relaxed);
}

/// The booked op book.
pub(super) fn book() -> &'static mut Book {
    // SAFETY: core 0's serve pass and the system service share one thread of control; no borrow outlives its call.
    unsafe { BOOK.get() }
}

/// One serve pass of a booked power-off at uptime `now_ms` (idempotent: the first call begins the sequence).
pub(super) fn drive(now_ms: u32) {
    // SAFETY: as `book`.
    let seq = unsafe { SEQ.get() };
    seq.begin(now_ms, THERMAL.load(Ordering::Relaxed));
    while let Some(step) = seq.poll(now_ms) {
        run(step);
        seq.done(step);
    }
}

fn run(step: Step) {
    match step {
        Step::StopApps | Step::Notify | Step::SyncStorage | Step::BacklightOff => {
            kprintln!("kernel: power-off {step:?}: no path yet, continuing");
        }
        Step::HoldC6 => {
            hw::c6::hold_reset();
            kprintln!("kernel: power-off: C6 held in reset");
        }
        Step::DeepSleep => halt(),
    }
}

/// The interim low-power end state (see the module docs). Never returns.
fn halt() -> ! {
    kprintln!("kernel: power-off: halting");
    platform::flush();
    // SAFETY: core 1 was started by the boot; nothing waits on it from here on and the badge is going dark.
    unsafe {
        let _ = hw::core1::stall(100_000);
    }
    hw::rwdt::off();
    platform::park()
}
