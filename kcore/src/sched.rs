//! Scheduling decisions for the process table (#617). Pure logic: the kernel's `sched` keeps the PCBs and calls these.

use crate::palloc::STACK_STEP;

/// The next process to run after `current`: round robin over the runnable ones, the idle process only when nothing
/// else can run, None when nothing (not even an idle process) can. `runnable(i)` is asked for each slot `0..n`; the
/// idle process's own entry is ignored there (it is always runnable).
pub fn pick_next(n: usize, current: usize, idle: Option<usize>, runnable: impl Fn(usize) -> bool) -> Option<usize> {
    (1..=n).map(|step| (current + step) % n).find(|&i| Some(i) != idle && runnable(i)).or(idle)
}

/// `pick_next` with CPU shares (#626): a process over its share (`over(i)`) runs only when no process within its share
/// is runnable, so a hog cannot starve the others, yet a lone app still gets the whole CPU (work conserving) and the
/// idle process still runs only when nothing else can. When every runnable process is over its share the focused one goes
/// first (#880): the user's app is not left behind a background one, which still got its share while it was within it.
pub fn pick_shared(
    n: usize,
    current: usize,
    idle: Option<usize>,
    runnable: impl Fn(usize) -> bool,
    over: impl Fn(usize) -> bool,
    focused: impl Fn(usize) -> bool,
) -> Option<usize> {
    // idle is always Ready, so it is kept out of the within-share round robin: it runs only when nothing else can
    pick_next(n, current, None, |i| Some(i) != idle && runnable(i) && !over(i))
        .or_else(|| pick_next(n, current, None, |i| Some(i) != idle && runnable(i) && focused(i)))
        .or_else(|| pick_next(n, current, idle, &runnable))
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
        /// `in_frame`
        frame: bool,
    },
    Budget,
    /// Ended by the kernel on core 0's request (#659 W2 A, OP_KILL).
    Killed,
}

const END_EXIT: u32 = 0;
const END_FAULT: u32 = 1;
const END_BUDGET: u32 = 2;
const END_KILLED: u32 = 3;
/// Set in the kind of a fault with `frame`: the message has no word left for it.
const END_FRAME: u32 = 1 << 8;

/// Whether a fault was a load or a store (causes 5 and 7) at the stack pointer or just above it, so in the frame of the
/// function that ran. Where the process has nothing granted, that is a stack that ran over (#978): a wild pointer that
/// lands below a heap block, or below a data place with its stack at the top, is far from the stack pointer.
pub fn in_frame(cause: usize, at: usize, sp: usize) -> bool {
    matches!(cause, 5 | 7) && at.wrapping_sub(sp) < STACK_STEP
}

/// A process end as core 1 reports it to core 0 (#659, OP_END): a = [process, kind, v0, v1, v2, the hart's tick count
/// at the end (low word)]. Exit: v0 = the code; Fault: v0..v2 = cause, tval, pc. The ESP32-P4 is 32-bit, so nothing is
/// cut there; on a 64-bit host the low words travel.
pub fn end_encode(proc: usize, end: End, ticks: u64) -> [u32; 6] {
    let (kind, v) = match end {
        End::Exit(c) => (END_EXIT, [c as u32, 0, 0]),
        End::Fault { cause, tval, pc, frame } => {
            (END_FAULT | if frame { END_FRAME } else { 0 }, [cause as u32, tval as u32, pc as u32])
        }
        End::Budget => (END_BUDGET, [0; 3]),
        End::Killed => (END_KILLED, [0; 3]),
    };
    [proc as u32, kind, v[0], v[1], v[2], ticks as u32]
}

/// The inverse of `end_encode`: (process, end, ticks), or None for a kind it does not know.
pub fn end_decode(a: [u32; 6]) -> Option<(usize, End, u32)> {
    let end = match a[1] & !END_FRAME {
        END_EXIT => End::Exit(a[2] as i32 as isize),
        END_FAULT => {
            End::Fault { cause: a[2] as usize, tval: a[3] as usize, pc: a[4] as usize, frame: a[1] & END_FRAME != 0 }
        }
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
    /// A fault in the running function's frame (`in_frame`), just below a data block (`palloc::below_data`, #978).
    pub stack: bool,
}
impl core::fmt::Display for EndLine<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "app {} ended: ", self.name)?;
        match self.end {
            End::Exit(c) => write!(f, "exit {c}")?,
            End::Fault { cause, tval, pc, .. } => write!(f, "fault cause {cause} pc {pc:#010x} tval {tval:#010x}")?,
            End::Budget => write!(f, "budget")?,
            End::Killed => write!(f, "killed")?,
        }
        if self.stack {
            f.write_str(", probably stack overflow")?;
        }
        write!(f, " at tick {}", self.ticks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_everyone_over_its_share_the_focused_one_goes_first_and_the_other_still_runs_while_within() {
        let ready = |i: usize| i < 2;
        // both over: the focused one (0), whoever ran last
        assert_eq!(pick_shared(3, 1, Some(2), ready, |_| true, |i| i == 0), Some(0));
        assert_eq!(pick_shared(3, 0, Some(2), ready, |_| true, |i| i == 0), Some(0));
        // the one behind is within its share: it runs, the focused one over its own waits
        assert_eq!(pick_shared(3, 0, Some(2), ready, |i| i == 0, |i| i == 0), Some(1));
        // the focused one is not runnable: the other runs, over or not, before idle
        assert_eq!(pick_shared(3, 0, Some(2), |i| i == 1, |_| true, |i| i == 0), Some(1));
        // a window: focus 100 permille, behind 250: the one behind gets its quarter, the focused one the rest
        let (mut used, mut ran) = ([0u32; 2], [0u32; 2]);
        let cap = [100u32, 250];
        for _ in 0..1000 {
            let over = |i: usize| i < 2 && used[i] >= cap[i];
            let at = pick_shared(3, 0, Some(2), ready, over, |i| i == 0).unwrap();
            used[at] += 1;
            ran[at] += 1;
        }
        assert_eq!(ran, [750, 250], "focused 75 %, background its 25 %");
    }

    #[test]
    fn a_process_over_its_share_waits_for_the_others_but_not_for_idle() {
        let ready = |i: usize| i < 3;
        // 0 is over: 1 and 2 run, round robin
        assert_eq!(pick_shared(4, 2, Some(3), ready, |i| i == 0, |_| false), Some(1));
        assert_eq!(pick_shared(4, 1, Some(3), ready, |i| i == 0, |_| false), Some(2));
        assert_eq!(pick_shared(4, 2, Some(3), ready, |i| i == 0, |_| false), Some(1), "never 0 while 1 can run");
        // everyone over: the hogs still run before idle (a lone app keeps the whole CPU)
        assert_eq!(pick_shared(4, 0, Some(3), ready, |_| true, |_| false), Some(1));
        assert_eq!(pick_shared(4, 0, Some(3), |_| false, |_| true, |_| false), Some(3), "nothing ready: idle");
        assert_eq!(pick_shared(4, 0, None, |_| false, |_| false, |_| false), None);
        // rev-626 M1: idle is Ready too, and must not take turns with apps that are within their share
        let all = |_: usize| true;
        let mut at = 0;
        for _ in 0..6 {
            at = pick_shared(4, at, Some(3), all, |_| false, |_| false).unwrap();
            assert_ne!(at, 3, "idle only when nothing else can run");
        }
        assert_eq!(
            pick_shared(4, 0, Some(3), all, |i| i < 3, |_| false),
            Some(1),
            "all over: they still run before idle"
        );
    }

    #[test]
    fn an_end_survives_the_mailbox() {
        for end in [
            End::Exit(0),
            End::Exit(-7),
            End::Fault { cause: 7, tval: 0x4FF2_0040, pc: 0x4FF6_0010, frame: false },
            End::Fault { cause: 7, tval: 0x4FF2_0040, pc: 0x4FF6_0010, frame: true },
            End::Budget,
            End::Killed,
        ] {
            assert_eq!(end_decode(end_encode(1, end, 0x1_0000_0005)), Some((1, end, 5)));
        }
    }

    #[test]
    fn only_an_access_in_the_running_frame_can_be_a_stack_that_ran_over() {
        // the place's data block at 0x4870_0000, a heap block at 0x4900_0000
        let sp = 0x486F_FF70;
        for (cause, at, sp, want) in [
            (7, sp + 0x8C, sp, true), // the first register a function saves
            (5, sp, sp, true),
            (7, sp + STACK_STEP - 1, sp, true),
            (7, sp + STACK_STEP, sp, false),
            (7, sp - 4, sp, false),
            (1, sp + 0x8C, sp, false),            // code, not data
            (7, 0x48FF_FFFC, 0x4870_1F00, false), // a wild pointer below the heap block
            (7, 0x486F_FFFC, 0x4870_FF00, false), // the same below a place with its stack at the top
            (7, usize::MAX, sp, false),
            (7, 0, usize::MAX, true), // it wraps, and no data block lies above address 0
        ] {
            assert_eq!(in_frame(cause, at, sp), want, "cause {cause} at {at:#x} sp {sp:#x}");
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
        let line = |end| EndLine { name: "rogue", end, ticks: 42, stack: false }.to_string();
        assert_eq!(line(End::Exit(0)), "app rogue ended: exit 0 at tick 42");
        assert_eq!(line(End::Budget), "app rogue ended: budget at tick 42");
        assert_eq!(line(End::Killed), "app rogue ended: killed at tick 42");
        assert_eq!(
            line(End::Fault { cause: 7, tval: 0x10, pc: 0x4FF6_0010, frame: false }),
            "app rogue ended: fault cause 7 pc 0x4ff60010 tval 0x00000010 at tick 42"
        );
        let end = End::Fault { cause: 7, tval: 0x485F_5FFC, pc: 0x4828_0010, frame: true };
        assert_eq!(
            EndLine { name: "rogue", end, ticks: 42, stack: true }.to_string(),
            "app rogue ended: fault cause 7 pc 0x48280010 tval 0x485f5ffc, probably stack overflow at tick 42"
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
