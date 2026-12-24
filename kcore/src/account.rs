//! Per-process CPU accounting and what termination gives back (#618). Pure logic: the kernel feeds it the low word of
//! mcycle at the points where a process starts and stops running, and zeroes the ranges `reclaim_ranges` names.
//!
//! The cycle counter is the low 32 bits of mcycle, so a span is measured with a wrapping subtraction and is only
//! right while it is shorter than 2^32 cycles (107 s at 40 MHz). A process cannot run that long between two traps:
//! the 1 ms tick ends every span.
use crate::image::Slot;
use lichen_abi::manifest::Origin;

/// The CPU an SD app may burn without ever waiting before it is ended as a runaway (#708): 10 s of core 1 at 360 MHz.
pub const RUNAWAY_CYCLES: u64 = 3_600_000_000;

/// The runaway watchdog (#708) as a cycle budget: `Share` only orders a spinner behind the others; this ends it. For an SD
/// app, the meter total at which it is over, `RUNAWAY_CYCLES` past `waited` (the total when it last **waited**; 0 at its
/// start). The kernel sets it at the start and again each time the process blocks, so it counts the process's own
/// cycles (time spent preempted costs nothing) since the last wait: a yield or a wait that returns at once is not a
/// wait, so a polling loop cannot reset it, while an event loop that blocks in its wait never gets near it, however
/// long it lives. None for the system's processes: they are flash images, and ending one (Home, a service) does more
/// harm than a spin that `Share` already demotes. It takes no memory of its own (`Pcb::cycle_budget`).
pub const fn runaway_budget(origin: Origin, waited: u64) -> Option<u64> {
    match origin {
        Origin::Sd => Some(waited.saturating_add(RUNAWAY_CYCLES)),
        Origin::System => None,
    }
}

/// What the runaway watchdog decides at the end of a trap (#708): the process's budget afterwards and whether it is over.
/// `waited` is true when the process blocked in this trap or an EVENT_WAIT with a timeout consumed an event
/// (`event_wait_restarts`); `spent` is its meter total including this trap. Only an SD app has a budget to restart.
pub fn after_trap(
    alive: bool,
    is_idle: bool,
    origin: Origin,
    waited: bool,
    spent: u64,
    budget: Option<u64>,
) -> (Option<u64>, bool) {
    let budget = if waited && origin == Origin::Sd { runaway_budget(origin, spent) } else { budget };
    (budget, alive && !is_idle && over_cycles(spent, budget))
}

/// An EVENT_WAIT that did not block still counts as waiting when it had a real timeout and found its event pending
/// (`result` = the bits taken): an app that sleeps on a periodic timer between long computations is an event loop, and a
/// zero-timeout poll is not a wait (#708, review M2). `TIMEOUT_POLL` is 0. Nor is taking only events the app raised
/// itself (`others` false, `Objects::from_others`): it waited for nobody (#903).
pub const fn event_wait_restarts(timeout_us: u32, result: isize, others: bool) -> bool {
    timeout_us != lichen_abi::calls::TIMEOUT_POLL && result > 0 && others
}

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
    /// A new share (#880: focus changed) over the same window: what was used stays used.
    pub fn set_permille(&mut self, permille: u16) {
        self.permille = permille;
    }
    /// Note the meter total without charging it: a process that is unlimited is never charged, so when its share becomes
    /// limited (focus lost, #880) only what it uses from then on counts, not its whole lifetime.
    pub fn skip_to(&mut self, total: u64) {
        self.seen = self.seen.max(total);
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
    [(slot.text, image_len.min(slot.len)), (slot.data, slot.data_len)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_span_is_the_distance_from_resume_to_entry() {
        let mut m = Meter::new();
        m.resume(1000);
        assert_eq!(m.charge(41_000), 40_000);
        m.resume(50_000);
        assert_eq!(m.charge(50_100), 40_100);
    }

    #[test]
    fn a_span_across_the_32_bit_wrap_is_still_right() {
        let mut m = Meter::new();
        m.resume(u32::MAX - 9);
        assert_eq!(m.charge(30), 40);
    }

    #[test]
    fn charging_twice_without_a_resume_counts_once() {
        let mut m = Meter::new();
        m.resume(0);
        m.charge(500);
        assert_eq!(m.charge(500), 500);
    }

    /// The scheduler's bookkeeping: each process meter is charged from its resume to the trap entry, the kernel's
    /// from the entry to the next resume. Over a run they add up to the clock.
    #[test]
    fn processes_and_kernel_add_up_to_the_clock() {
        let (mut a, mut b, mut kernel) = (Meter::new(), Meter::new(), Meter::new());
        let mut now = 5_000u32;
        let start = now;
        a.resume(now);
        let mut cur = 0;
        for (run, trap) in [(40_000u32, 1_900u32), (39_000, 2_100), (41_000, 1_950), (40_500, 2_000)] {
            now = now.wrapping_add(run);
            let m = if cur == 0 { &mut a } else { &mut b };
            m.charge(now);
            kernel.resume(now);
            now = now.wrapping_add(trap);
            kernel.charge(now);
            cur ^= 1;
            let next = if cur == 0 { &mut a } else { &mut b };
            next.resume(now);
        }
        assert_eq!(a.cycles() + b.cycles() + kernel.cycles(), now.wrapping_sub(start) as u64);
        assert_eq!(a.cycles(), 40_000 + 41_000);
        assert_eq!(kernel.cycles(), 1_900 + 2_100 + 1_950 + 2_000);
    }

    /// A process looping on a slow syscall (the trap's service time dwarfs its own run) is charged for the service, so
    /// its cycle budget ends it.
    #[test]
    fn service_time_of_a_syscall_loop_is_charged_to_the_caller() {
        let mut m = Meter::new();
        let mut now = 0u32;
        m.resume(now);
        let mut ended_at = None;
        for round in 0..100u32 {
            now += 50; // the process: a few instructions
            m.charge(now); // trap entry
            now += 900_000; // the kernel's service (a busy-wait UART write)
            let total = m.keep_running(now);
            if over_cycles(total, Some(2_000_000)) {
                ended_at = Some(round);
                break;
            }
        }
        assert_eq!(ended_at, Some(2), "three slow calls pass a 2M budget");
        assert_eq!(m.cycles(), 3 * 900_050);
    }

    /// A blocking call's service time is the caller's, the switch after it the kernel's: still adds up to the clock.
    #[test]
    fn a_blocking_calls_service_is_the_callers() {
        let (mut caller, mut kernel) = (Meter::new(), Meter::new());
        caller.resume(1_000);
        let entry = 1_500u32;
        caller.charge(entry);
        kernel.resume(entry);
        let total = bill_service(&mut caller, &mut kernel, 2_300);
        assert_eq!(total, 500 + 800, "run plus service");
        assert_eq!(kernel.charge(2_900), 600, "only the switch after the service");
        assert_eq!(caller.cycles() + kernel.cycles(), 2_900 - 1_000);
    }

    #[test]
    fn the_total_outgrows_32_bits() {
        let mut m = Meter::new();
        for _ in 0..3 {
            m.resume(0);
            m.charge(u32::MAX);
        }
        assert_eq!(m.cycles(), 3 * u32::MAX as u64);
    }

    #[test]
    fn budget_is_exceeded_only_past_it() {
        assert!(!over_cycles(400_000, Some(400_000)));
        assert!(over_cycles(400_001, Some(400_000)));
        assert!(!over_cycles(u64::MAX, None));
    }

    #[test]
    fn reclaim_covers_the_whole_data_region_and_the_image() {
        let s = Slot::new(0x4FF6_0000, 0x4FF7_0000, 0x8000);
        assert_eq!(reclaim_ranges(&s, 900), [(0x4FF6_0000, 900), (0x4FF7_0000, 0x8000)]);
    }

    #[test]
    fn reclaim_never_leaves_the_slot_whatever_the_image_length() {
        let s = Slot::new(0x4FF6_0000, 0x4FF7_0000, 0x8000);
        for len in [0, 1, 0x8000, 0x8001, usize::MAX] {
            let [t, d] = reclaim_ranges(&s, len);
            assert_eq!(t.0, s.text);
            assert!(t.1 <= s.len, "text range {len:#x}");
            assert_eq!(d, (s.data, s.len));
        }
    }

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
            cur = pick_shared(2, cur, None, ready, |i| sh[i].over(), |i| i == 0).unwrap();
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

    /// #708: an SD app that never waits is ended after `RUNAWAY_CYCLES` of CPU; waiting starts the count again.
    #[test]
    fn a_runaway_ends_and_a_waiting_app_never_does() {
        use lichen_abi::manifest::Origin;
        let budget = |waited| runaway_budget(Origin::Sd, waited);
        // a spinner: any number of traps and yields, never a wait
        assert!(!over_cycles(RUNAWAY_CYCLES, budget(0)));
        assert!(over_cycles(RUNAWAY_CYCLES + 1, budget(0)));
        // an event loop: it uses most of the allowance, waits, and starts again from there
        let b = budget(RUNAWAY_CYCLES - 1);
        assert!(!over_cycles(2 * RUNAWAY_CYCLES - 1, b));
        assert!(over_cycles(2 * RUNAWAY_CYCLES, b));
        // a long-lived app that waits now and then is never over, however much it has used in total
        for round in 1..1000u64 {
            let total = round * RUNAWAY_CYCLES;
            assert!(!over_cycles(total + RUNAWAY_CYCLES, budget(total)));
        }
        // the system's own processes are trusted: no watchdog
        assert_eq!(runaway_budget(Origin::System, 0), None);
        assert_eq!(budget(u64::MAX), Some(u64::MAX), "no wrap");
    }

    /// #708 over a sequence of traps (the wiring the kernel does at every trap): a spinner is ended, a process that
    /// blocks, or whose timed EVENT_WAIT consumes an event, starts again, a poll does not, the system is never watched.
    #[test]
    fn the_watchdog_over_a_sequence_of_traps() {
        use lichen_abi::manifest::Origin::{Sd, System};
        let mut budget = runaway_budget(Sd, 0);
        let at = |spent: u64, waited: bool, b: &mut Option<u64>| {
            let (nb, ends) = after_trap(true, false, Sd, waited, spent, *b);
            *b = nb;
            ends
        };
        // yields and polls (not waits) for 9 s: alive
        assert!(!at(RUNAWAY_CYCLES * 9 / 10, event_wait_restarts(0, 1, true), &mut budget));
        // a timed wait that consumed an event: the count restarts there
        assert!(!at(RUNAWAY_CYCLES * 9 / 10 + 1, event_wait_restarts(20_000, 1, true), &mut budget));
        assert!(!at(RUNAWAY_CYCLES * 17 / 10, false, &mut budget), "8 s since the restart");
        assert!(at(RUNAWAY_CYCLES * 19 / 10 + 2, false, &mut budget), "10 s since the restart: ended");
        // blocking restarts it too
        let mut b = runaway_budget(Sd, 0);
        assert!(!at(RUNAWAY_CYCLES, true, &mut b));
        assert!(!at(RUNAWAY_CYCLES * 19 / 10, false, &mut b));
        // a timed wait that timed out or a poll is no wait
        assert!(!event_wait_restarts(20_000, -62, true) && !event_wait_restarts(0, 4, true));
        // the system and the idle process are not watched; a dead process is not ended again
        assert_eq!(after_trap(true, false, System, true, u64::MAX, None), (None, false));
        assert!(!after_trap(true, true, Sd, false, RUNAWAY_CYCLES + 1, runaway_budget(Sd, 0)).1);
        assert!(!after_trap(false, false, Sd, false, RUNAWAY_CYCLES + 1, runaway_budget(Sd, 0)).1);
    }

    /// Review L3: a share that was unlimited and becomes limited does not owe the cycles it used before.
    #[test]
    fn a_share_that_becomes_limited_starts_from_now() {
        let mut s = Share::UNLIMITED;
        s.skip_to(WINDOW * 3);
        s.set_permille(250);
        s.roll(0);
        s.account(WINDOW * 3 + 10, true);
        assert!(!s.over());
    }

    /// #880: the share changes with focus and keeps what it has used in this window, so a focus flap is no way to a fresh
    /// window.
    #[test]
    fn a_changed_share_keeps_its_window() {
        let mut s = Share::new(1000);
        s.set_permille(500);
        s.charge(WINDOW / 1000 * 300, true);
        assert!(!s.over());
        s.set_permille(250);
        assert!(s.over(), "what was used counts against the new share");
        s.set_permille(1000);
        assert!(!s.over() && !s.limited());
        s.set_permille(250);
        assert!(s.over(), "and is still there");
    }
}
