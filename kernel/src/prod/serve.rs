//! Core 0 for good (#659): the services core 1 forwards to it, and the end line of every app core 1 reports.
use super::procmgr::APPS;
use crate::kprintln;
use crate::platform::{self, hw};
use crate::smp::{self, Link, Msg, REPLY};
use lichen_kcore::ipi::{drain, Share};
use lichen_kcore::sched::{end_decode, End, EndLine};

/// What core 0 takes from core 1 per round (#967): an app can make core 1 send without a pause, and the keys, the
/// services and the watchdog have their turn once a round. 32 messages are half the mailbox and more than all processes
/// have calls in flight; one message costs core 0 up to about 2 ms (a 256 KB block cleared as it is freed).
const ROUND_MESSAGES: u32 = 32;
const ROUND_US: u64 = 2_000;

/// Core 0 for good: answer core 1's requests (`services`), and sleep in `wfi` between them. Core 0's own tick wakes
/// it every millisecond with MIE clear (wfi wakes on a pending enabled line, the #612 bench), so no trap is taken and
/// the mailbox is polled at most a tick late; the rearm drops the level line before the next wfi. A round that left
/// messages behind (`ROUND_MESSAGES`, `ROUND_US`) does not sleep.
pub(super) fn serve(l: &mut Link) -> ! {
    // mcycle may be inhibited by the boot chain: without this the idle meter reads 0 with no error (review-703 L1).
    smp::uninhibit_mcycle();
    platform::timer_init();
    // #628: no source routed but the doorbells, every peripheral line masked, before a service claims one.
    match crate::irq::init() {
        Ok(s) => kprintln!("kernel: irq matrix swept: {} stale routes on core 0, {} on core 1", s.stale[0], s.stale[1]),
        Err(e) => kprintln!("kernel: irq matrix not swept ({e:?}: a line was claimed before serve)"),
    }
    let share = Share { messages: ROUND_MESSAGES, span: crate::timebase::us_to_ticks(ROUND_US) };
    loop {
        let idle = drain(l, share, hw::clint::mtime, Link::try_recv, |l, m| {
            if m.op == smp::OP_END {
                report_end(m);
            } else if m.op & REPLY == 0 {
                crate::services::request(l, m);
            } else {
                l.drop_stale();
            }
        });
        // Before the router's poll, so a key that arrived signals its client in this pass.
        super::input::poll();
        crate::services::poll(l);
        // Before the booked ops: a thermal shutdown (#631) is carried out in the same pass.
        super::temp::watch();
        // After the router's answers went out: a booked reboot waits for its reply.
        super::system::poll();
        // The backlight settings and the screen timeout (#825).
        super::light::poll();
        // The C6 manager (#734): one bounded step of its boot check, install or GOOD record per pass.
        #[cfg(feature = "c6-mgr")]
        crate::c6::mgr_poll();
        // The P4 slot update (#640): a few bounded flash steps per pass while one runs.
        #[cfg(feature = "c6-mgr")]
        crate::p4up::poll();
        // The display service after the router's poll: a flip that landed, the diagnostics frame when due (#790).
        super::dispsvc::poll();
        // The card's bring-up: one bounded step per pass (#630).
        super::blk::poll();
        // After the drain: once the doorbell clear ran there, no control-reply wake is lost (review-659-2e). A drain that
        // left messages behind did not clear it, and the round does not sleep.
        super::procmgr::poll(l);
        crate::health::poll();
        // #917: drain the PSRAM ECC count (6 bits, stops at 63) into the book the `mem` reply shows.
        crate::psram::ecc_poll();
        super::display::poll();
        // The #689 bench draws first; the status screen takes over once it is done.
        #[cfg(feature = "gfx-bench")]
        let bench = super::gfxbench::poll();
        #[cfg(not(feature = "gfx-bench"))]
        let bench = false;
        // #632: the compositor owns both framebuffers in its bench image; the status screen draws into FB0 directly.
        #[cfg(feature = "compositor-bench")]
        super::compositor::poll();
        if !bench && !cfg!(feature = "compositor-bench") {
            super::status::poll();
        }
        platform::console_pump();
        crate::diag::poll();
        // The c6 dev commands (#720, c6-dev image only): a ROM job's pass, its bounded work and the C6 boot-log copy.
        #[cfg(any(feature = "c6-dev", feature = "c6-link-bench"))]
        crate::c6::poll();
        if idle {
            sleep(l);
        }
        // #628: mask and post the peripheral lines that woke it; their services take them on the next pass.
        crate::irq::poll();
        platform::timer_rearm();
    }
}

/// Core 0 waits for its tick, core 1's doorbell or a peripheral, and books the time.
fn sleep(l: &mut Link) {
    #[cfg(feature = "gfx-bench")]
    let w0 = crate::timebase::now_us();
    let before = crate::csr::mcycle() as u32;
    hw::trap::wfi();
    let after = crate::csr::mcycle() as u32;
    #[cfg(feature = "gfx-bench")]
    super::gfxbench::idle_us(crate::timebase::now_us() - w0);
    // Before the rearm drops the level line: was it the tick that ended the wait (#703)?
    let tick = hw::clic::line(lichen_kcore::trap::IRQ_MTIMER as usize)[0] & 1 != 0;
    l.idle_wake(before, after, tick);
}

/// Core 1's OP_END: print the app's end on a line of its own.
fn report_end(m: Msg) {
    let Some((i, end, ticks)) = end_decode(m.a) else {
        kprintln!("kernel: core 1 reported an end it does not encode ({:#x})", m.a[1]);
        return;
    };
    let name = APPS.get(i).map_or_else(|| super::plaunch::name(i), |a| a.0);
    crate::services::close_lines();
    // causes 5 and 7: a load or a store it may not do
    let stack = matches!(end, End::Fault { cause: 5 | 7, tval, .. } if crate::psram::below_stack(i, tval));
    kprintln!("kernel: {}", EndLine { name, end, ticks, stack });
    super::procmgr::ended(i, end);
}
