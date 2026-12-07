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
/// `permille / 1000` of them; past that it is *over* until the window ends. Over only demotes it behind the processes
/// that are within their share (`sched::pick_shared`): it is the order, not a cap on a machine with nothing else to
/// run, so a runaway SD app cannot starve a system app yet a lone app keeps the whole CPU. `permille` 1000 or 0 (none
/// set) is never over.
pub const WINDOW: u64 = 1 << 24;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Share {
    permille: u16,
    start: u64,
    base: u64,
}
impl Share {
    pub const UNLIMITED: Share = Share { permille: 1000, start: 0, base: 0 };
    pub const fn new(permille: u16) -> Share {
        Share { permille, start: 0, base: 0 }
    }
    /// Move the window on to `now` (wall cycles, a 64-bit count that does not wrap in practice) with the process's
    /// cycles so far: a new window starts at the multiple of `WINDOW` `now` is in, with nothing used.
    pub fn roll(&mut self, now: u64, used: u64) {
        let start = now - now % WINDOW;
        if start != self.start {
            (self.start, self.base) = (start, used);
        }
    }
    /// Over its share in the current window. `roll` first.
    pub fn over(&self, used: u64) -> bool {
        self.permille != 0
            && self.permille < 1000
            && used.saturating_sub(self.base) >= WINDOW / 1000 * self.permille as u64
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
    fn a_share_is_a_slice_of_each_window() {
        let mut s = Share::new(250);
        s.roll(100, 0);
        assert!(!s.over(0));
        assert!(!s.over(WINDOW / 4 - WINDOW / 1000), "just under 250 permille");
        assert!(s.over(WINDOW / 4), "at it");
        // a new window forgives what the last one used; the counter keeps running
        s.roll(WINDOW + 5, WINDOW / 2);
        assert!(!s.over(WINDOW / 2));
        assert!(s.over(WINDOW / 2 + WINDOW / 4));
        // 1000 permille and "unlimited" are never over; a window skipped entirely still rolls
        assert!(!Share::new(0).over(u64::MAX), "0 means none set");
        let mut u = Share::UNLIMITED;
        u.roll(5 * WINDOW, 1 << 40);
        assert!(!u.over(u64::MAX));
        s.roll(9 * WINDOW + 1, 1 << 30);
        assert!(!s.over(1 << 30));
    }

    #[test]
    fn a_hog_loses_the_cpu_to_a_process_within_its_share() {
        // two processes, 500 permille each, one always wants the CPU: a share ends up near 500, not 1000
        let (mut a, mut b) = (Share::new(500), Share::new(500));
        let (mut ua, mut ub, mut now) = (0u64, 0u64, 0u64);
        // a wants every cycle, b only a quarter of them
        for _ in 0..4000 {
            now += WINDOW / 100;
            a.roll(now, ua);
            b.roll(now, ub);
            if !a.over(ua) || b.over(ub) {
                ua += WINDOW / 100;
            } else {
                ub += WINDOW / 400;
                ua += WINDOW / 100 - WINDOW / 400;
            }
        }
        assert!(ub > 0 && ua > 0);
        assert!(ua < now, "the hog never gets all of it: {ua} of {now}");
    }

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
        let s = Slot { text: 0x4FF6_0000, data: 0x4FF7_0000, len: 0x8000 };
        assert_eq!(reclaim_ranges(&s, 900), [(0x4FF6_0000, 900), (0x4FF7_0000, 0x8000)]);
    }

    #[test]
    fn reclaim_never_leaves_the_slot_whatever_the_image_length() {
        let s = Slot { text: 0x4FF6_0000, data: 0x4FF7_0000, len: 0x8000 };
        for len in [0, 1, 0x8000, 0x8001, usize::MAX] {
            let [t, d] = reclaim_ranges(&s, len);
            assert_eq!(t.0, s.text);
            assert!(t.1 <= s.len, "text range {len:#x}");
            assert_eq!(d, (s.data, s.len));
        }
    }
}
