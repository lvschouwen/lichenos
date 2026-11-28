//! The cross-core doorbell's logic (#659 phase 2e, review-659 M2). Pure. A hart waits in `wfi` for its tick or for
//! the other hart's doorbell, a level line it rings after it pushed a message for this hart. The kernel glues the
//! two pieces here to the hardware:
//! - `take`: the order a woken hart clears its doorbell in, before it looks at its queues;
//! - `Wakes`: what woke the hart (tick, doorbell, neither) and the fail-closed rule for a doorbell that will not
//!   clear. A hart without a working doorbell still wakes on its 1 ms tick, so masking one costs latency, not a hang.

use core::sync::atomic::{AtomicU32, Ordering};

/// The doorbell of the hart that runs the code: its line as this hart's CLIC sees it, and the register that drives it.
pub trait Bell {
    /// The line is up (this hart's CLIC pending bit).
    fn pending(&self) -> bool;
    /// Drop the line and wait until the clear reached the register (a read-back), with every later memory access
    /// ordered after it (a fence).
    fn clear(&mut self);
}

/// Reads of the pending bit after a clear before the line counts as held: the level travels from the register
/// through the interrupt matrix to the CLIC, so the bit can trail the clear by a few cycles.
pub const SETTLE_READS: u32 = 32;

/// What `take` saw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Taken {
    /// The doorbell was up when the hart looked.
    pub bell: bool,
    /// It was still up `SETTLE_READS` reads after the clear: rung again since, or stuck.
    pub held: bool,
}

/// After a wake, before the queues are read: clear the doorbell if it is up. A ring that comes after the clear sets
/// the line again, so the next `wfi` returns at once and the message it announced is not left for the tick. A ring
/// that came before the clear belongs to a push that came before it too (the producer pushes, then rings), so the
/// read of the queues after the clear sees that message. A line that was not up needs no clear: a ring from now on
/// leaves it up for the next `wfi`.
pub fn take<B: Bell>(b: &mut B) -> Taken {
    if !b.pending() {
        return Taken::default();
    }
    b.clear();
    let held = (0..SETTLE_READS).all(|_| b.pending());
    Taken { bell: true, held }
}

/// After this many wakes in a row with the doorbell held after its clear, it is masked for good on that hart. A
/// working doorbell is held only when the other hart rang again within the settle reads; it rings once per message,
/// and at most a few messages are on their way at once (one forwarded call per process, one control request).
pub const STUCK_RUN: u32 = 32;

/// One hart's wake counters. Every field wraps (a u32: no 64-bit atomics on the target, so they are published as
/// they are); readers compare differences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wakes {
    /// Wakes with this hart's tick pending.
    pub tick: u32,
    /// Wakes with the doorbell up (a wake can count as both).
    pub bell: u32,
    /// Wakes with neither: another line, or a `wfi` that returned early.
    pub other: u32,
    /// Wakes with the doorbell held after its clear.
    pub held: u32,
    /// Held wakes in a row (reset by any wake whose doorbell cleared).
    pub run: u32,
    /// The doorbell was masked for good (`STUCK_RUN` held wakes in a row).
    pub masked: bool,
}

impl Wakes {
    pub const fn new() -> Self {
        Self { tick: 0, bell: 0, other: 0, held: 0, run: 0, masked: false }
    }
    /// One wake: `tick` says the tick was pending, `t` is what `take` saw. Returns true when the doorbell must be
    /// masked now (once: later calls return false).
    pub fn note(&mut self, tick: bool, t: Taken) -> bool {
        self.tick = self.tick.wrapping_add(tick as u32);
        self.bell = self.bell.wrapping_add(t.bell as u32);
        self.other = self.other.wrapping_add((!tick && !t.bell) as u32);
        if !t.bell {
            return false;
        }
        if !t.held {
            self.run = 0;
            return false;
        }
        self.held = self.held.wrapping_add(1);
        self.run = self.run.saturating_add(1);
        if self.run >= STUCK_RUN && !self.masked {
            self.masked = true;
            return true;
        }
        false
    }
}

/// One hart's idle counters as another hart reads them (`Board`). Every field wraps; readers compare differences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleStats {
    /// Cycles in `wfi` with nothing to do, in units of 1024 (wraps after about 3.4 h at 360 MHz); 0 where the hart
    /// does not meter its wait.
    pub idle_kcycles: u32,
    /// Its wakes by cause (`run` is not published and reads 0).
    pub wakes: Wakes,
    /// Its ticks taken while idle; 0 where the hart does not count them.
    pub ticks: u32,
}

/// One hart's `IdleStats`, written by that hart and read by any: one word per counter (Relaxed), so a reader may see
/// counters one wake apart, never a torn word. u32 words: the target has no 64-bit atomics.
pub struct Board {
    w: [AtomicU32; 7],
}

impl Board {
    pub const fn new() -> Self {
        Self { w: [const { AtomicU32::new(0) }; 7] }
    }
    /// The owning hart, after each wake.
    pub fn publish(&self, s: &IdleStats) {
        let w = &s.wakes;
        let v = [s.idle_kcycles, w.tick, w.bell, w.other, w.held, w.masked as u32, s.ticks];
        for (a, v) in self.w.iter().zip(v) {
            a.store(v, Ordering::Relaxed);
        }
    }
    /// Any hart.
    pub fn read(&self) -> IdleStats {
        let w = |i: usize| self.w[i].load(Ordering::Relaxed);
        IdleStats {
            idle_kcycles: w(0),
            wakes: Wakes { tick: w(1), bell: w(2), other: w(3), held: w(4), run: 0, masked: w(5) != 0 },
            ticks: w(6),
        }
    }
}

impl Default for Board {
    fn default() -> Self {
        Self::new()
    }
}

/// The boot probe of one hart's doorbell, done with its line masked and MIE clear: the route read back, the line low
/// before a ring, up after one, low again after the clear. Anything else leaves the doorbell off on that hart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Probe {
    /// Not probed yet.
    Unset = 0,
    /// The route read back, and the line rose and dropped with the register.
    Ok = 1,
    /// The interrupt matrix did not hold the route.
    NoRoute = 2,
    /// The line was up before the ring: something else drives it.
    Busy = 3,
    /// The ring did not raise the line.
    NoRise = 4,
    /// The clear did not drop it.
    NoDrop = 5,
}

impl Probe {
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::Ok,
            2 => Self::NoRoute,
            3 => Self::Busy,
            4 => Self::NoRise,
            5 => Self::NoDrop,
            _ => Self::Unset,
        }
    }
    /// The probe's verdict from what it read: the route, then the line before the ring, after it (within the settle
    /// reads), and after the clear (likewise).
    pub fn judge(routed: bool, before: bool, rose: bool, dropped: bool) -> Self {
        match (routed, before, rose, dropped) {
            (false, ..) => Self::NoRoute,
            (_, true, ..) => Self::Busy,
            (_, _, false, _) => Self::NoRise,
            (_, _, _, false) => Self::NoDrop,
            _ => Self::Ok,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// A doorbell line plus one message queue, shared by a modelled producer and consumer.
    #[derive(Default)]
    struct World {
        line: bool,
        queue: u32,
    }
    impl Bell for World {
        fn pending(&self) -> bool {
            self.line
        }
        fn clear(&mut self) {
            self.line = false;
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Step {
        /// The producer pushes a message.
        Push,
        /// The producer rings.
        Ring,
        /// The consumer's `take`, split in its two hardware steps: the pending read and the clear.
        Look,
        Clear,
        /// The consumer reads its queue.
        Drain,
    }

    /// Run the consumer's steps with the producer's push and ring inserted at positions `p <= r` (the push lands before the ring). The consumer's
    /// `Look` decides whether its `Clear` happens. Returns whether the consumer would sleep with a message queued and
    /// the line down: the lost wake.
    fn lost(consumer: &[Step], p: usize, r: usize) -> bool {
        let mut w = World::default();
        let mut steps: Vec<Step> = consumer.to_vec();
        steps.insert(r, Step::Ring);
        steps.insert(p, Step::Push);
        let mut saw = false;
        for s in steps {
            match s {
                Step::Push => w.queue += 1,
                Step::Ring => w.line = true,
                Step::Look => saw = w.pending(),
                Step::Clear if saw => w.clear(),
                Step::Clear => {}
                Step::Drain => w.queue = 0,
            }
        }
        // The consumer now sleeps in wfi: it returns only on a line that is up.
        w.queue != 0 && !w.line
    }

    fn any_lost(consumer: &[Step]) -> bool {
        let n = consumer.len();
        (0..=n).any(|r| (0..=r).any(|p| lost(consumer, p, r)))
    }

    #[test]
    fn clear_before_drain_loses_no_wake() {
        // `take` then the queues: every interleaving of one push + ring ends with the message read or the line up.
        assert!(!any_lost(&[Step::Look, Step::Clear, Step::Drain]));
    }

    #[test]
    fn the_model_catches_the_wrong_order() {
        // The queues first, then the clear: a push + ring between them is cleared away and sleeps until the tick.
        assert!(any_lost(&[Step::Drain, Step::Look, Step::Clear]));
    }

    #[test]
    fn take_clears_only_a_line_that_is_up() {
        let mut w = World::default();
        assert_eq!(take(&mut w), Taken::default());
        w.line = true;
        assert_eq!(take(&mut w), Taken { bell: true, held: false });
        assert!(!w.line);
    }

    #[test]
    fn a_line_that_trails_its_clear_is_not_held() {
        // The pending bit trails the clear for a few reads (the matrix delay): not held. A line stuck up is.
        struct Counted(core::cell::Cell<u32>, bool);
        impl Bell for Counted {
            fn pending(&self) -> bool {
                let n = self.0.get();
                self.0.set(n.saturating_sub(1));
                self.1 || n > 0
            }
            fn clear(&mut self) {}
        }
        assert!(!take(&mut Counted(core::cell::Cell::new(5), false)).held);
        assert!(take(&mut Counted(core::cell::Cell::new(0), true)).held);
    }

    #[test]
    fn wakes_split_by_cause() {
        let mut w = Wakes::new();
        let rung = Taken { bell: true, held: false };
        assert!(!w.note(true, Taken::default()));
        assert!(!w.note(false, rung));
        assert!(!w.note(true, rung));
        assert!(!w.note(false, Taken::default()));
        assert_eq!((w.tick, w.bell, w.other, w.held, w.masked), (2, 2, 1, 0, false));
    }

    #[test]
    fn a_stuck_doorbell_is_masked_once_after_the_run() {
        let mut w = Wakes::new();
        let stuck = Taken { bell: true, held: true };
        for _ in 0..STUCK_RUN - 1 {
            assert!(!w.note(false, stuck));
        }
        assert!(w.note(false, stuck), "the run's last held wake masks it");
        assert!(w.masked);
        assert!(!w.note(false, stuck), "only once");
        assert_eq!(w.held, STUCK_RUN + 1);
    }

    #[test]
    fn a_clean_wake_or_a_tick_breaks_the_run_only_when_it_cleared() {
        let mut w = Wakes::new();
        let stuck = Taken { bell: true, held: true };
        for _ in 0..STUCK_RUN - 1 {
            w.note(false, stuck);
        }
        // A tick alone says nothing about the doorbell: the run goes on.
        w.note(true, Taken::default());
        assert_eq!(w.run, STUCK_RUN - 1);
        // A doorbell that cleared ends it.
        w.note(false, Taken { bell: true, held: false });
        assert_eq!(w.run, 0);
        for _ in 0..STUCK_RUN - 1 {
            assert!(!w.note(false, stuck));
        }
        assert!(!w.masked);
    }

    #[test]
    fn counters_wrap() {
        let mut w = Wakes { tick: u32::MAX, bell: u32::MAX, ..Wakes::new() };
        w.note(true, Taken { bell: true, held: false });
        assert_eq!((w.tick, w.bell), (0, 0));
    }

    #[test]
    fn a_board_reads_back_what_was_published() {
        let b = Board::new();
        assert_eq!(b.read(), IdleStats::default());
        let s = IdleStats {
            idle_kcycles: 7,
            wakes: Wakes { tick: 1, bell: 2, other: 3, held: 4, run: 9, masked: true },
            ticks: 5,
        };
        b.publish(&s);
        // `run` is the owner's state, not published.
        assert_eq!(b.read(), IdleStats { wakes: Wakes { run: 0, ..s.wakes }, ..s });
    }

    #[test]
    fn probe_verdicts_in_order() {
        assert_eq!(Probe::judge(true, false, true, true), Probe::Ok);
        assert_eq!(Probe::judge(false, true, false, false), Probe::NoRoute);
        assert_eq!(Probe::judge(true, true, true, true), Probe::Busy);
        assert_eq!(Probe::judge(true, false, false, true), Probe::NoRise);
        assert_eq!(Probe::judge(true, false, true, false), Probe::NoDrop);
        for p in [Probe::Unset, Probe::Ok, Probe::NoRoute, Probe::Busy, Probe::NoRise, Probe::NoDrop] {
            assert_eq!(Probe::from_u32(p as u32), p);
        }
        assert_eq!(Probe::from_u32(99), Probe::Unset);
    }
}
