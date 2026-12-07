//! Per-process CPU accounting and what termination gives back (#618). Pure logic: the kernel feeds it the low word of
//! mcycle at the points where a process starts and stops running, and zeroes the ranges `reclaim_ranges` names.
//!
//! The cycle counter is the low 32 bits of mcycle, so a span is measured with a wrapping subtraction and is only
//! right while it is shorter than 2^32 cycles (107 s at 40 MHz). A process cannot run that long between two traps:
//! the 1 ms tick ends every span.
use crate::image::Slot;

/// CPU time of one process: cycles from the point the kernel resumed it to its next trap entry. The kernel's restore
/// and mret path after the resume stamp counts as process time (the stamp is taken before it), and so does the service
/// time of a trap that returns to the same process (`keep_running`). The kernel's own work for a trap that switches
/// processes (trap entry to the next resume) is nobody's: a `Meter` of its own holds it, and meters plus kernel add up
/// to the wall clock.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Meter {
    cycles: u64,
    resumed: u32,
}
impl Meter {
    pub const fn new() -> Self {
        Self { cycles: 0, resumed: 0 }
    }
    /// The kernel hands the CPU to this process at `now` (mcycle, low word).
    pub fn resume(&mut self, now: u32) {
        self.resumed = now;
    }
    /// The process trapped at `entry` (the stamp trap.S takes at trap entry). Returns the total so far. Charging again
    /// without a `resume` in between adds nothing, so a second look at the same trap cannot double count.
    pub fn charge(&mut self, entry: u32) -> u64 {
        self.cycles += entry.wrapping_sub(self.resumed) as u64;
        self.resumed = entry;
        self.cycles
    }
    /// The trap ends with the same process running again at `now`: the time since its trap entry (the syscall's service
    /// time) is the process's own, so a loop of slow syscalls cannot hide in the kernel's time. Returns the total.
    pub fn keep_running(&mut self, now: u32) -> u64 {
        let total = self.charge(now);
        self.resume(now);
        total
    }
    pub fn cycles(&self) -> u64 {
        self.cycles
    }
}

/// A process's CPU share (#626, `Limits::cpu_permille`): in each window of `WINDOW` cycles of wall clock it may use
/// `permille / 1000` of them *while another process wanted the CPU*; past that it is *over* until the window ends.
/// Time nobody else wanted is free (`charge`), so a lone app is never over its share the moment a second one arrives
/// (bench 9a8100e3: a victim that had the core alone starved the next spinner's whole window). Over only demotes it
/// behind the processes that are within their share (`sched::pick_shared`): it is the order, not a cap on a machine
/// with nothing else to run, so a runaway SD app cannot starve a system app yet a lone app keeps the whole CPU.
/// `permille` 1000 or 0 (none set) is never over.
pub const WINDOW: u64 = 1 << 24;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Share {
    permille: u16,
    start: u64,
    used: u64,
    /// The meter total already accounted (`account`).
    seen: u64,
}
impl Share {
    pub const UNLIMITED: Share = Share { permille: 1000, start: 0, used: 0, seen: 0 };
    pub const fn new(permille: u16) -> Share {
        Share { permille, start: 0, used: 0, seen: 0 }
    }
    /// Does the share need any bookkeeping? (A process without one is never charged or rolled.)
    pub const fn limited(&self) -> bool {
        self.permille != 0 && self.permille < 1000
    }
    /// Move the window on to `now` (wall cycles): a new window starts at the multiple of `WINDOW` `now` is in, with
    /// nothing used. Cheap enough for every tick.
    pub fn roll(&mut self, now: u64) {
        let start = now - now % WINDOW;
        if start != self.start {
            (self.start, self.used) = (start, 0);
        }
    }
    /// The process ran `span` cycles; they count only when another process was Ready (`contended`).
    pub fn charge(&mut self, span: u64, contended: bool) {
        if contended {
            self.used = self.used.saturating_add(span);
        }
    }
    /// Account everything the process's `Meter` billed since the last call, whatever billed it (the span to a trap,
    /// service time kept in `keep_running`, a forwarded call's `bill_service`): `total` is `Meter::cycles()`. Every
    /// billed cycle counts, so work done through service calls cannot slip under the share.
    pub fn account(&mut self, total: u64, contended: bool) {
        let d = total.saturating_sub(self.seen);
        self.seen = self.seen.max(total);
        self.charge(d, contended);
    }
    /// Over its share in the current window. `roll` first.
    pub fn over(&self) -> bool {
        self.limited() && self.used >= WINDOW / 1000 * self.permille as u64
    }
}

/// A trap that blocks its caller (a forwarded syscall, #619): the kernel's work for it up to `now` (trap entry,
/// validation, the copy, the mailbox push) is the caller's, like a syscall that returns at once, and the kernel's own
/// time starts at `now`. Without it a flood of blocking calls would run unmetered in the kernel's time.
pub fn bill_service(caller: &mut Meter, kernel: &mut Meter, now: u32) -> u64 {
    let total = caller.charge(now);
    kernel.resume(now);
    total
}
impl Default for Meter {
    fn default() -> Self {
        Self::new()
    }
}

/// True once `cycles` is past `budget` (None: no budget). The check runs at every trap, so a process that yields
/// before each tick cannot hide from it the way it can from a tick count.
pub fn over_cycles(cycles: u64, budget: Option<u64>) -> bool {
    budget.is_some_and(|b| cycles > b)
}

/// What a terminated process leaves behind in its slot: the loaded image in the text region and the whole data region
/// (data, bss, heap, stack). Both ranges are `(address, length)`, always inside the slot, so a bad image length can
/// never make the kernel zero a neighbour.
pub fn reclaim_ranges(slot: &Slot, image_len: usize) -> [(usize, usize); 2] {
    [(slot.text, image_len.min(slot.len)), (slot.data, slot.len)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_is_a_slice_of_each_window_and_only_contended_time_counts() {
        let mut s = Share::new(250);
        s.roll(100);
        assert!(!s.over());
        s.charge(WINDOW / 4 - WINDOW / 1000, true);
        assert!(!s.over(), "just under 250 permille");
        s.charge(WINDOW, false);
        assert!(!s.over(), "time nobody else wanted is free");
        s.charge(WINDOW / 1000, true);
        assert!(s.over(), "at it");
        // a new window forgives what the last one used
        s.roll(WINDOW + 5);
        assert!(!s.over());
        s.roll(WINDOW + 9);
        s.charge(WINDOW / 2, true);
        assert!(s.over());
        // 0 (none set) and 1000 are never over, and a window skipped entirely still rolls
        for p in [0, 1000] {
            let mut u = Share::new(p);
            u.roll(5 * WINDOW);
            u.charge(u64::MAX, true);
            assert!(!u.over(), "{p}");
        }
        assert!(!Share::UNLIMITED.limited() && Share::new(500).limited());
        s.roll(9 * WINDOW + 1);
        assert!(!s.over());
    }
}

#[cfg(test)]
mod spin_repro {
    //! The hostile.sched.spin shape (bench, 9a8100e3): a victim that ran alone for a long time, then a spinner arrives.
    //! The victim must keep getting turns; a share that counts uncontended time starves it for the rest of the window.
    use super::*;
    use crate::sched::pick_shared;

    const TICK: u64 = WINDOW / 46; // about 1 ms of a 360 MHz core against a 2^24-cycle window

    /// Drive `pick_shared` and `Share` like the kernel's trap path: charge the span to the running process, but only
    /// as contended when another process is Ready; roll every tick.
    fn run(sh: &mut [Share; 2], arrive: u64, until: u64, mut now: u64, mut cur: usize) -> [u32; 2] {
        let mut ticks = [0u32; 2];
        while now < until {
            now += TICK;
            let others = (0..2).any(|i| i != cur && (i == 0 || now >= arrive));
            sh[cur].charge(TICK, others);
            sh.iter_mut().for_each(|s| s.roll(now));
            let ready = |i: usize| i == 0 || now >= arrive;
            cur = pick_shared(2, cur, None, ready, |i| sh[i].over()).unwrap();
            ticks[cur] += 1;
        }
        ticks
    }

    #[test]
    fn a_victim_that_ran_alone_still_gets_turns_when_a_spinner_arrives() {
        let mut sh = [Share::new(500), Share::new(500)];
        let arrive = 3 * WINDOW + WINDOW / 2; // mid-window, after a long solo run
        let _ = run(&mut sh, arrive, arrive, 0, 0);
        let t = run(&mut sh, arrive, arrive + WINDOW / 2, arrive, 0);
        assert!(t[0] * 10 >= (t[0] + t[1]) * 3, "the victim got {} of {} ticks", t[0], t[0] + t[1]);
        assert!(t[1] > 0, "and the spinner runs too");
    }

    #[test]
    fn service_billed_time_counts_against_the_share() {
        // a process whose cycles are mostly billed outside the trap entry span (keep_running, bill_service): the
        // meter total is what counts, however it grew
        let mut s = Share::new(250);
        s.roll(0);
        let mut meter = Meter::new();
        meter.resume(0);
        meter.charge((WINDOW / 100) as u32); // a short trap span
        s.account(meter.cycles(), true);
        assert!(!s.over());
        meter.keep_running((WINDOW / 100 + WINDOW / 5) as u32); // the syscall's service time
        let mut k = Meter::new();
        let total = bill_service(&mut meter, &mut k, (WINDOW / 2) as u32); // and a forwarded call's work
        assert!(total > WINDOW / 4);
        s.account(meter.cycles(), true);
        assert!(s.over(), "service time is the process's: {} of {}", meter.cycles(), WINDOW / 4);
        // accounting twice adds nothing, and uncontended time is still free
        let again = s;
        s.account(meter.cycles(), true);
        assert_eq!(s, again);
        let mut free = Share::new(250);
        free.roll(0);
        free.account(meter.cycles(), false);
        assert!(!free.over());
    }

    #[test]
    fn a_hog_among_two_gets_half_not_all() {
        // both always want the CPU: over a few windows each ends near 500 permille
        let mut sh = [Share::new(500), Share::new(500)];
        let t = run(&mut sh, 0, 8 * WINDOW, 0, 0);
        let (a, b) = (t[0] as i64, t[1] as i64);
        assert!((a - b).abs() * 10 <= a + b, "{a} against {b}");
    }

    #[test]
    fn a_process_with_a_small_share_is_demoted_but_never_starved_alone() {
        // 100 permille hog next to a 900 permille worker: the hog runs behind the worker in a window's second part,
        // and when the worker is not Ready the hog has the whole CPU
        let mut sh = [Share::new(900), Share::new(100)];
        let t = run(&mut sh, 0, 4 * WINDOW, 0, 0);
        assert!(t[1] > 0 && t[0] > t[1] * 4, "{t:?}");
    }
}
