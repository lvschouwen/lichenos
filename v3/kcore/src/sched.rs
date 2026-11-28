//! Scheduling decisions for the process table (#617). Pure logic: the kernel's `sched` keeps the PCBs and calls these.

/// The next process to run after `current`: round robin over the runnable ones, the idle process only when nothing
/// else can run, None when nothing (not even an idle process) can. `runnable(i)` is asked for each slot `0..n`; the
/// idle process's own entry is ignored there (it is always runnable).
pub fn pick_next(n: usize, current: usize, idle: Option<usize>, runnable: impl Fn(usize) -> bool) -> Option<usize> {
    (1..=n).map(|step| (current + step) % n).find(|&i| Some(i) != idle && runnable(i)).or(idle)
}

/// One tick charged to a process with `ticks` so far (after this tick) and `budget`: true when it is over budget and
/// must end. No budget means it may run for ever (the idle process, the harness's app B).
pub fn over_budget(ticks: u32, budget: Option<u32>) -> bool {
    budget.is_some_and(|b| ticks > b)
}

/// A whole run's deadline in mtime ticks (`deadline` = None: no deadline): true once `now` has reached it.
pub fn past_deadline(now: u64, deadline: Option<u64>) -> bool {
    deadline.is_some_and(|d| now >= d)
}

/// How a process ended (#617).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End {
    Exit(isize),
    Fault {
        cause: usize,
        tval: usize,
        pc: usize,
    },
    Budget,
    /// Ended by the kernel on core 0's request (#659 W2 A, OP_KILL).
    Killed,
}

const END_EXIT: u32 = 0;
const END_FAULT: u32 = 1;
const END_BUDGET: u32 = 2;
const END_KILLED: u32 = 3;

/// A process end as core 1 reports it to core 0 (#659, OP_END): a = [process, kind, v0, v1, v2, the hart's tick count
/// at the end (low word)]. Exit: v0 = the code; Fault: v0..v2 = cause, tval, pc. The ESP32-P4 is 32-bit, so nothing is
/// cut there; on a 64-bit host the low words travel.
pub fn end_encode(proc: usize, end: End, ticks: u64) -> [u32; 6] {
    let (kind, v) = match end {
        End::Exit(c) => (END_EXIT, [c as u32, 0, 0]),
        End::Fault { cause, tval, pc } => (END_FAULT, [cause as u32, tval as u32, pc as u32]),
        End::Budget => (END_BUDGET, [0; 3]),
        End::Killed => (END_KILLED, [0; 3]),
    };
    [proc as u32, kind, v[0], v[1], v[2], ticks as u32]
}

/// The inverse of `end_encode`: (process, end, ticks), or None for a kind it does not know.
pub fn end_decode(a: [u32; 6]) -> Option<(usize, End, u32)> {
    let end = match a[1] {
        END_EXIT => End::Exit(a[2] as i32 as isize),
        END_FAULT => End::Fault { cause: a[2] as usize, tval: a[3] as usize, pc: a[4] as usize },
        END_BUDGET => End::Budget,
        END_KILLED => End::Killed,
        _ => return None,
    };
    Some((a[0] as usize, end, a[5]))
}

/// The console line for a process end (prod, #659): `app <name> ended: <how> at tick <n>`. The bench judge
/// (tools/v3_bench_report.py --prod) reads it.
pub struct EndLine<'a> {
    pub name: &'a str,
    pub end: End,
    pub ticks: u32,
}
impl core::fmt::Display for EndLine<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "app {} ended: ", self.name)?;
        match self.end {
            End::Exit(c) => write!(f, "exit {c}")?,
            End::Fault { cause, tval, pc } => write!(f, "fault cause {cause} pc {pc:#010x} tval {tval:#010x}")?,
            End::Budget => write!(f, "budget")?,
            End::Killed => write!(f, "killed")?,
        }
        write!(f, " at tick {}", self.ticks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_end_survives_the_mailbox() {
        for end in [
            End::Exit(0),
            End::Exit(-7),
            End::Fault { cause: 7, tval: 0x4FF2_0040, pc: 0x4FF6_0010 },
            End::Budget,
            End::Killed,
        ] {
            assert_eq!(end_decode(end_encode(1, end, 0x1_0000_0005)), Some((1, end, 5)));
        }
    }

    #[test]
    fn an_unknown_end_kind_is_refused() {
        assert_eq!(end_decode([0, 4, 0, 0, 0, 0]), None);
    }

    #[test]
    fn the_end_line_is_what_the_bench_judge_reads() {
        extern crate std;
        use std::string::ToString;
        let line = |end| EndLine { name: "rogue", end, ticks: 42 }.to_string();
        assert_eq!(line(End::Exit(0)), "app rogue ended: exit 0 at tick 42");
        assert_eq!(line(End::Budget), "app rogue ended: budget at tick 42");
        assert_eq!(line(End::Killed), "app rogue ended: killed at tick 42");
        assert_eq!(
            line(End::Fault { cause: 7, tval: 0x10, pc: 0x4FF6_0010 }),
            "app rogue ended: fault cause 7 pc 0x4ff60010 tval 0x00000010 at tick 42"
        );
    }

    #[test]
    fn round_robin_skips_what_cannot_run() {
        let ready = [true, false, true, true];
        assert_eq!(pick_next(4, 0, None, |i| ready[i]), Some(2));
        assert_eq!(pick_next(4, 2, None, |i| ready[i]), Some(3));
        assert_eq!(pick_next(4, 3, None, |i| ready[i]), Some(0));
    }

    #[test]
    fn the_only_runnable_process_runs_again() {
        assert_eq!(pick_next(3, 1, None, |i| i == 1), Some(1));
    }

    #[test]
    fn idle_runs_only_when_nothing_else_can() {
        // Slot 2 is idle: with 0 and 1 runnable it is passed over, even when it is next in the round.
        assert_eq!(pick_next(3, 1, Some(2), |_| true), Some(0));
        assert_eq!(pick_next(3, 0, Some(2), |i| i == 0), Some(0));
        assert_eq!(pick_next(3, 0, Some(2), |_| false), Some(2));
        // The idle process leaves as soon as another one can run.
        assert_eq!(pick_next(3, 2, Some(2), |i| i == 1), Some(1));
    }

    #[test]
    fn nothing_runnable_and_no_idle_is_none() {
        assert_eq!(pick_next(2, 0, None, |_| false), None);
    }

    #[test]
    fn budget_ends_a_process_on_the_tick_past_it() {
        assert!(!over_budget(50, Some(50)));
        assert!(over_budget(51, Some(50)));
        assert!(!over_budget(u32::MAX, None));
    }

    #[test]
    fn deadline_is_reached_at_its_tick() {
        assert!(!past_deadline(99, Some(100)));
        assert!(past_deadline(100, Some(100)));
        assert!(!past_deadline(u64::MAX, None));
    }
}
