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

/// A hart's receive side as `recv` drives it: the queue the other hart pushes to, the flag it posts when it exits for
/// good, and the doorbell it rings after either.
pub trait Inbox {
    type Msg;
    type Door: Bell;
    /// The other hart has posted its exit (an Acquire load: what it pushed before the post is visible after it).
    fn exited(&self) -> bool;
    fn pop(&mut self) -> Option<Self::Msg>;
    /// This hart's doorbell while it sleeps on it, else None (it then wakes on its tick only).
    fn door(&mut self) -> Option<Self::Door>;
    /// The doorbell was up and `take` cleared it (`t`); the pop after the clear found the queue `empty`.
    fn rung(&mut self, t: Taken, empty: bool);
}

/// One non-blocking receive (core 0's `Link::try_recv`): the next message, and whether the other hart has exited with
/// nothing left to take, so the caller ends the run. The order, and why:
/// - the exit flag is read before the last pop (review-659 H1): the other hart pushes its last reports, then posts
///   its exit, so a flag seen set means every report it sent is in the queue for that pop;
/// - an empty queue clears the doorbell, then pops again (`take`): a push announced by a cleared ring is seen;
/// - still empty after that clear, the flag is read again and the queue popped once more (review-659-2e L6): the
///   exit's ring may be the one just cleared, and the first read can predate the post, so without this second read
///   the exit would wait for the next tick. The second pop keeps H1 for the second read.
pub fn recv<I: Inbox>(i: &mut I) -> (Option<I::Msg>, bool) {
    let mut exited = i.exited();
    let mut m = i.pop();
    if m.is_none()
        && let Some(mut d) = i.door()
    {
        let t = take(&mut d);
        if t.bell {
            m = i.pop();
            i.rung(t, m.is_none());
        }
        if m.is_none() && !exited && i.exited() {
            exited = true;
            m = i.pop();
        }
    }
    let ended = m.is_none() && exited;
    (m, ended)
}

/// What core 0 takes from core 1 in one round of its loop (#967): at most so many messages, and no new one once `span`
/// ticks have gone by. What an app makes core 1 send may come in as fast as core 0 takes it, so a loop that ran until
/// the queue is empty might never get to the keys, the services and the watchdog.
#[derive(Clone, Copy, Debug)]
pub struct Share {
    pub messages: u32,
    /// Ticks of the clock `drain` is given.
    pub span: u64,
}

/// Take messages from `l` (`recv`) and `serve` them, up to `share`. True: the queue was found empty, by a `recv` that
/// cleared the doorbell first, so the caller may sleep and any later message wakes it. False: the share is used up and
/// there may be more. The doorbell was not looked at then and the caller must not sleep, but go round again.
pub fn drain<L, M>(
    l: &mut L,
    share: Share,
    now: impl Fn() -> u64,
    mut recv: impl FnMut(&mut L) -> Option<M>,
    mut serve: impl FnMut(&mut L, M),
) -> bool {
    let start = now();
    for _ in 0..share.messages {
        let Some(m) = recv(l) else { return true };
        serve(l, m);
        if now().wrapping_sub(start) >= share.span {
            break;
        }
    }
    false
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
    /// One wake of a hart that cannot see the doorbell here (core 0's `serve` after its `wfi`): the tick was pending.
    pub fn tick_wake(&mut self) {
        self.tick = self.tick.wrapping_add(1);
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

/// A hart's time in `wfi`, summed in u64 from mcycle's low word (`csr::mcycle`). Each span is a wrapping u32
/// difference, so a wait that crosses the wrap of 2^32 cycles is exact (a single span of 2^32 or more, 11.9 s at 360 MHz, would count mod 2^32); one wait is at most a tick
/// (1 ms) on core 0, far below the wrap, and the sum is u64 (#703).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdleMeter {
    cycles: u64,
}

impl IdleMeter {
    pub const fn new() -> Self {
        Self { cycles: 0 }
    }
    /// One `wfi` that began at cycle count (low word) `before` and ended at `after`.
    pub fn add_span(&mut self, before: u32, after: u32) {
        self.cycles = self.cycles.wrapping_add(after.wrapping_sub(before) as u64);
    }
    pub fn cycles(&self) -> u64 {
        self.cycles
    }
    /// The published form: units of 1024 cycles, wrapping as a u32 (`IdleStats::idle_kcycles`).
    pub fn kcycles(&self) -> u32 {
        (self.cycles >> 10) as u32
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
    /// The owning hart, after each wake. Field by field, inlined, and only the words that changed are stored (a wake
    /// changes one to three of the seven): the owner is their only writer, so its load reads back its own last store.
    /// Core 0 publishes between its doorbell wake and the reply's pop (`Inbox::rung` in `recv`); there, the out-of-line
    /// publish of all seven words through a copy cost kernel.ipi_rtt 0.66 us (3.65 -> 4.31 median), and this form
    /// takes it back to 3.74 (bench, #659 perf; five unconditional inline stores measured 3.82).
    #[inline(always)]
    pub fn publish(&self, s: &IdleStats) {
        put(&self.w[0], s.idle_kcycles);
        self.publish_wakes(&s.wakes);
        put(&self.w[6], s.ticks);
    }
    /// The owning hart, its idle time and its tick wakes only (core 0's `Link::idle_wake`; the other words are
    /// `publish_wakes`'). Two words, not the seven: it runs on every pass of core 0's serve loop.
    pub fn publish_idle(&self, kcycles: u32, tick_wakes: u32) {
        put(&self.w[0], kcycles);
        put(&self.w[1], tick_wakes);
    }
    /// The owning hart, its wake counters only (a hart that meters no idle time or ticks: they stay 0).
    #[inline(always)]
    pub fn publish_wakes(&self, w: &Wakes) {
        put(&self.w[1], w.tick);
        put(&self.w[2], w.bell);
        put(&self.w[3], w.other);
        put(&self.w[4], w.held);
        put(&self.w[5], w.masked as u32);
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

/// Store `v` unless the word holds it already (the owner's own word: no other hart writes it).
#[inline(always)]
fn put(a: &AtomicU32, v: u32) {
    if a.load(Ordering::Relaxed) != v {
        a.store(v, Ordering::Relaxed);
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

    /// #967: messages that never stop cost a round its share and no more, by number and by time.
    #[test]
    fn a_flood_ends_the_round() {
        let clock = core::cell::Cell::new(u64::MAX - 5); // across the wrap
        let share = Share { messages: 32, span: 100 };
        let round = |cost: u64| {
            let mut served = 0;
            let idle = drain(
                &mut served,
                share,
                || clock.get(),
                |_| Some(()),
                |n, ()| {
                    *n += 1;
                    clock.set(clock.get().wrapping_add(cost));
                },
            );
            assert!(!idle, "there is more: no sleep");
            served
        };
        assert_eq!(round(0), 32);
        assert_eq!(round(30), 4, "no new one past the span");
        assert_eq!(round(1000), 1, "one that takes long is one");
    }

    /// The L6 model: core 1's `post_exit` (an optional last report, then the flag, then the ring) at every point of
    /// one `recv` on core 0, each core 0 access one step.
    mod exit {
        use super::super::*;
        extern crate std;
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::vec::Vec;

        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Peer {
            Report,
            Flag,
            Ring,
        }

        #[derive(Default)]
        struct World {
            queue: u32,
            flag: bool,
            line: bool,
            step: usize,
            script: Vec<(usize, Peer)>,
        }
        impl World {
            /// Apply the peer actions due before core 0's next access, then count the access.
            fn access(&mut self) {
                let due: Vec<Peer> = self.script.iter().filter(|(at, _)| *at == self.step).map(|(_, p)| *p).collect();
                for p in due {
                    match p {
                        Peer::Report => self.queue += 1,
                        Peer::Flag => self.flag = true,
                        Peer::Ring => self.line = true,
                    }
                }
                self.step += 1;
            }
        }
        type W = Rc<RefCell<World>>;

        struct Door(W);
        impl Bell for Door {
            fn pending(&self) -> bool {
                let mut w = self.0.borrow_mut();
                w.access();
                w.line
            }
            fn clear(&mut self) {
                let mut w = self.0.borrow_mut();
                w.access();
                w.line = false;
            }
        }
        struct Core0(W);
        impl Inbox for Core0 {
            type Msg = ();
            type Door = Door;
            fn exited(&self) -> bool {
                let mut w = self.0.borrow_mut();
                w.access();
                w.flag
            }
            fn pop(&mut self) -> Option<()> {
                let mut w = self.0.borrow_mut();
                w.access();
                (w.queue > 0).then(|| w.queue -= 1)
            }
            fn door(&mut self) -> Option<Door> {
                Some(Door(self.0.clone()))
            }
            fn rung(&mut self, _: Taken, _: bool) {}
        }

        /// The pre-L6 order (5107cc38): one flag read, before the first pop.
        fn recv_pre_l6(i: &mut Core0) -> (Option<()>, bool) {
            let exited = i.exited();
            let mut m = i.pop();
            if m.is_none()
                && let Some(mut d) = i.door()
                && take(&mut d).bell
            {
                m = i.pop();
            }
            (m, m.is_none() && exited)
        }

        /// #967: rounds with a share, `n` messages queued at first and one more pushed and rung at every point: core
        /// 0 sleeps only with an empty queue, or with the line up so that it wakes at once.
        #[test]
        fn a_round_that_leaves_messages_does_not_sleep() {
            let share = Share { messages: 3, span: u64::MAX };
            for n in 0..8 {
                for at in 0..64 {
                    let script = Vec::from([(at, Peer::Report), (at, Peer::Ring)]);
                    let w: W = Rc::new(RefCell::new(World { queue: n, line: n > 0, script, ..World::default() }));
                    let (mut c, mut served) = (Core0(w.clone()), 0);
                    let mut rounds = 1;
                    while !drain(&mut c, share, || 0, |c| recv(c).0, |_, ()| served += 1) {
                        rounds += 1;
                    }
                    assert!(rounds <= (n + 1) / 3 + 1);
                    let slept_at = w.borrow().step;
                    if at < slept_at {
                        assert!(w.borrow().queue == 0 || w.borrow().line, "n {n} at {at}: asleep on a message");
                        assert_eq!(served + w.borrow().queue, n + 1);
                    } else {
                        assert_eq!((served, w.borrow().queue), (n, 0));
                    }
                }
            }
        }

        /// What went wrong in one run: the exit (or a report) left with the line down, so core 0 sleeps until its
        /// tick; or the run ended with a report still queued (H1).
        #[derive(Debug, PartialEq)]
        enum Bad {
            Late,
            LeftReport,
        }

        /// The run's verdict and how many core 0 accesses it made before it slept (the placements must cover them).
        fn run_steps(script: &[(usize, Peer)], f: fn(&mut Core0) -> (Option<()>, bool)) -> (Option<Bad>, usize) {
            let w: W = Rc::new(RefCell::new(World { script: script.to_vec(), ..World::default() }));
            let mut c = Core0(w.clone());
            let mut ended = false;
            // `serve` calls until None; then it sleeps in wfi.
            for _ in 0..4 {
                let (m, e) = f(&mut c);
                ended |= e;
                if m.is_none() {
                    break;
                }
            }
            // The rest of the peer's actions happen while core 0 sleeps.
            let mut w = w.borrow_mut();
            let steps = w.step;
            let tail = w.script.iter().map(|(at, _)| at + 1).max().unwrap_or(0);
            while w.step < tail {
                w.access();
            }
            if ended && w.queue != 0 {
                return (Some(Bad::LeftReport), steps);
            }
            ((!ended && !w.line && (w.flag || w.queue != 0)).then_some(Bad::Late), steps)
        }

        fn run(script: &[(usize, Peer)], f: fn(&mut Core0) -> (Option<()>, bool)) -> Option<Bad> {
            run_steps(script, f).0
        }

        /// Placements over every access a receive can make (review-659-2e L10): a held doorbell costs the look, the
        /// clear and SETTLE_READS reads; the test below checks that no run outgrows it.
        const STEPS: usize = SETTLE_READS as usize + 16;

        /// Every placement of the peer's actions, in their order, over the first `n` accesses. With `report`, core 1
        /// pushes a last report and rings for it before the exit's own flag and ring (as `send` then `post_exit`), so
        /// a doorbell can be rung again while core 0 clears it (held).
        fn scripts(report: bool, n: usize) -> Vec<Vec<(usize, Peer)>> {
            let mut out = Vec::new();
            for f in 0..n {
                for r in f..n {
                    if !report {
                        out.push(std::vec![(f, Peer::Flag), (r, Peer::Ring)]);
                        continue;
                    }
                    for q in 0..=f {
                        for p in 0..=q {
                            out.push(std::vec![(p, Peer::Report), (q, Peer::Ring), (f, Peer::Flag), (r, Peer::Ring)]);
                        }
                    }
                }
            }
            out
        }

        #[test]
        fn recv_never_leaves_an_exit_for_the_tick_nor_a_report_behind() {
            let mut most = 0;
            for report in [false, true] {
                for s in scripts(report, STEPS) {
                    let (bad, steps) = run_steps(&s, recv);
                    assert_eq!(bad, None, "{s:?}");
                    most = most.max(steps);
                }
            }
            // Every access of every run had a placement before it, and a held doorbell was among the runs.
            assert!(most < STEPS, "a run made {most} accesses, placements cover {STEPS}");
            assert!(most > SETTLE_READS as usize, "no run reached the settle reads ({most})");
        }

        #[test]
        fn the_pre_l6_order_leaves_an_exit_for_the_tick() {
            // Flag and ring after the first flag read, before the doorbell look: cleared away, seen at the tick.
            let late = scripts(false, STEPS).into_iter().filter(|s| run(s, recv_pre_l6) == Some(Bad::Late)).count();
            assert!(late > 0);
            assert_eq!(run(&[(1, Peer::Flag), (2, Peer::Ring)], recv_pre_l6), Some(Bad::Late));
            assert_eq!(run(&[(1, Peer::Flag), (2, Peer::Ring)], recv), None);
        }

        #[test]
        fn reading_the_flag_after_the_last_pop_would_leave_a_report_behind() {
            // H1's reason: the flag must come before the pop it covers.
            fn flag_last(i: &mut Core0) -> (Option<()>, bool) {
                let m = i.pop();
                (m, m.is_none() && i.exited())
            }
            let s = [(1, Peer::Report), (1, Peer::Flag), (5, Peer::Ring)];
            assert_eq!(run(&s, flag_last), Some(Bad::LeftReport));
            assert_eq!(run(&s, recv), None);
        }
    }

    #[test]
    fn a_board_publishes_a_partial_change_and_a_return_to_zero() {
        // `publish` stores only the words that differ from the last publish: the others must read back unchanged,
        // and a word going back to 0 (a wrapped counter, `masked` never does) is still stored.
        let b = Board::new();
        let s = IdleStats { idle_kcycles: 3, wakes: Wakes { bell: 1, ..Wakes::default() }, ticks: 2 };
        b.publish(&s);
        let t = IdleStats { wakes: Wakes { bell: 2, ..s.wakes }, ..s };
        b.publish(&t);
        assert_eq!(b.read(), t);
        let u = IdleStats { idle_kcycles: 0, ..t };
        b.publish(&u);
        assert_eq!(b.read(), u);
        // `publish_wakes` leaves the idle time and the ticks alone.
        b.publish_wakes(&Wakes { bell: 9, masked: true, ..Wakes::default() });
        assert_eq!(b.read(), IdleStats { wakes: Wakes { bell: 9, masked: true, ..Wakes::default() }, ..u });
    }

    #[test]
    fn an_idle_meter_sums_spans_across_the_low_word_wrap() {
        let mut m = IdleMeter::new();
        assert_eq!((m.cycles(), m.kcycles()), (0, 0));
        m.add_span(1_000, 361_000);
        assert_eq!(m.cycles(), 360_000);
        // A span that crosses the wrap of the low word is exact. One of 2^32 cycles or more would count mod 2^32; the 1 ms
        // tick keeps core 0's far below that.
        m.add_span(0xFFFF_FF00, 0x100);
        assert_eq!(m.cycles(), 360_000 + 0x200);
        // The sum is u64: it passes 2^32 and 2^42 without wrapping, and the published word wraps as a u32.
        let mut w = IdleMeter::new();
        for _ in 0..4 {
            w.add_span(0, 0xFFFF_F000);
        }
        assert_eq!(w.cycles(), 4 * 0xFFFF_F000);
        assert_eq!(w.kcycles(), ((4 * 0xFFFF_F000u64) >> 10) as u32);
        let before = w.kcycles();
        w.add_span(77, 77);
        assert_eq!(w.kcycles(), before);
    }

    #[test]
    fn publish_idle_leaves_the_wakes_alone() {
        let b = Board::new();
        b.publish_wakes(&Wakes { bell: 4, ..Wakes::default() });
        b.publish_idle(9, 3);
        assert_eq!((b.read().idle_kcycles, b.read().wakes.tick), (9, 3));
        assert_eq!(b.read().wakes.bell, 4);
        let mut w = Wakes::new();
        w.tick_wake();
        assert_eq!((w.tick, w.bell, w.other), (1, 0, 0));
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
