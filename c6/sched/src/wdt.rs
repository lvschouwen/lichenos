//! The watchdog policy under the scheduler (#735). Two watchdogs, two questions:
//!
//! - **RWDT**: are timer interrupts still arriving? The tick feeds it, every tick; the kernel re-arms it to 1 s at the
//!   first tick (the stage hands over 10 s), so a dead tick resets through the RWDT well before MWDT0, which the tick
//!   also feeds, could fire and look like a starved idle thread.
//! - **MWDT0** (TIMG0, RESET_SYSTEM): does every thread still get the CPU? The tick feeds it only while the idle
//!   thread ran within the last `IDLE_WINDOW_TICKS` ticks. A thread that keeps the CPU from idle (a busy loop at any
//!   priority) stops the feeding, and MWDT0 resets the chip `MWDT0_TIMEOUT_MS` later (reset reason 7, CORE_MWDT0),
//!   as IDF's task watchdog does with its idle hooks, but as a reset, not a log line: the P4 then sees the ID line
//!   again and the reset reason in it.

/// Idle must have run within this many ticks (1 kHz: 2 s) for the tick to feed MWDT0.
pub const IDLE_WINDOW_TICKS: u64 = 2_000;
/// MWDT0 stage 0 (RESET_SYSTEM) timeout. A starved idle resets the chip `IDLE_WINDOW_TICKS` + this, about 7 s,
/// after it last ran.
pub const MWDT0_TIMEOUT_MS: u32 = 5_000;
/// MWDT0 counts at XTAL 40 MHz / 20000 = 2 kHz (PCR_TG0_WDT_CLK_SEL 0 = XTAL; IDF MWDT_LL_DEFAULT_CLK_PRESCALER).
pub const MWDT0_PRESCALER: u32 = 20_000;
pub const MWDT0_TICKS_PER_MS: u32 = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IdleWatch {
    /// The tick at which the idle thread was last seen running.
    last_idle: u64,
    /// Ticks at which MWDT0 was not fed (diag: how close a starvation came).
    pub missed: u32,
}

impl IdleWatch {
    pub const fn new() -> Self {
        IdleWatch { last_idle: 0, missed: 0 }
    }

    /// The idle thread ran (it sets a flag the tick reads, or the tick found it current).
    pub fn idle_ran(&mut self, now: u64) {
        self.last_idle = now;
    }

    /// Feed MWDT0 at this tick?
    pub fn feed(&mut self, now: u64) -> bool {
        let ok = now.saturating_sub(self.last_idle) <= IDLE_WINDOW_TICKS;
        if !ok {
            self.missed = self.missed.saturating_add(1);
        }
        ok
    }
}

/// MWDT0 stage-0 hold value for `ms`.
pub const fn mwdt0_hold(ms: u32) -> u32 {
    ms * MWDT0_TICKS_PER_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_keeps_mwdt0_fed_and_starvation_stops_it() {
        let mut w = IdleWatch::new();
        for now in 0..=IDLE_WINDOW_TICKS {
            assert!(w.feed(now), "tick {now}: idle ran at 0, still inside the window");
        }
        assert!(!w.feed(IDLE_WINDOW_TICKS + 1));
        assert_eq!(w.missed, 1);
        w.idle_ran(5_000);
        assert!(w.feed(5_001));
        assert!(!w.feed(5_000 + IDLE_WINDOW_TICKS + 1));
        assert_eq!(mwdt0_hold(MWDT0_TIMEOUT_MS), 10_000);
        assert_eq!(40_000_000 / MWDT0_PRESCALER, MWDT0_TICKS_PER_MS * 1000);
    }
}
