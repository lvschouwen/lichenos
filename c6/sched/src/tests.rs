extern crate std;

use super::*;
use std::vec::Vec;

/// Run `ticks` ticks from `start`, switching when due; returns who was current at each tick.
fn run(s: &mut Sched, start: u64, ticks: u64) -> Vec<Tid> {
    let mut out = Vec::new();
    for now in start..start + ticks {
        if s.tick(now) {
            s.schedule(true);
        }
        out.push(s.current());
    }
    out
}

#[test]
fn idle_runs_when_nothing_else_does() {
    let mut s = Sched::new();
    assert_eq!(s.current(), IDLE);
    assert_eq!(run(&mut s, 0, 5), [IDLE; 5]);
    assert_eq!(s.stats.idle_ticks, 5);
    assert_eq!(s.stats.load_permille(), 0);
}

#[test]
fn a_higher_priority_thread_preempts_at_once() {
    let mut s = Sched::new();
    let lo = s.spawn(1).unwrap();
    assert_eq!(s.schedule(false), Some((IDLE, lo)));
    let hi = s.spawn(5).unwrap();
    assert_eq!(s.schedule(true), Some((lo, hi)), "spawn of a higher priority is due at once");
    assert_eq!(s.stats.preemptions, 1);
    // hi sleeps: lo runs again; at the wake tick hi takes over again
    s.sleep_until(100, 105);
    assert_eq!(s.schedule(false), Some((hi, lo)));
    let seen = run(&mut s, 101, 6);
    assert_eq!(&seen[..4], &[lo, lo, lo, lo]);
    assert_eq!(seen[4], hi, "tick 105 wakes hi and switches");
}

#[test]
fn equal_priorities_share_by_slice() {
    let mut s = Sched::new();
    let a = s.spawn(3).unwrap();
    let b = s.spawn(3).unwrap();
    s.schedule(false);
    let first = s.current();
    assert!(first == a || first == b);
    let seen = run(&mut s, 0, 4 * SLICE_TICKS as u64);
    let a_ticks = seen.iter().filter(|&&t| t == a).count();
    let b_ticks = seen.iter().filter(|&&t| t == b).count();
    assert_eq!(a_ticks + b_ticks, seen.len(), "idle never runs while two are ready");
    assert!(a_ticks.abs_diff(b_ticks) <= SLICE_TICKS as usize, "{a_ticks} vs {b_ticks}");
    // each run lasts one slice
    let changes = seen.windows(2).filter(|w| w[0] != w[1]).count();
    assert!(changes >= 3, "{changes} switches in 4 slices");
}

#[test]
fn a_lower_priority_thread_waits_for_the_higher_one() {
    let mut s = Sched::new();
    let lo = s.spawn(1).unwrap();
    let hi = s.spawn(2).unwrap();
    s.schedule(false);
    assert_eq!(s.current(), hi);
    assert!(run(&mut s, 0, 50).iter().all(|&t| t == hi), "no slice for a lower priority");
    s.block();
    assert_eq!(s.schedule(false), Some((hi, lo)));
    assert_eq!(s.wake(hi), Ok(true), "the wake of a higher one asks for a switch");
    assert_eq!(s.schedule(true), Some((lo, hi)));
    assert_eq!(s.wake(lo), Ok(false), "a ready lower one: no switch");
}

#[test]
fn yield_goes_round_robin_and_alone_keeps_running() {
    let mut s = Sched::new();
    let a = s.spawn(2).unwrap();
    s.schedule(false);
    s.yield_now();
    assert_eq!(s.schedule(false), None, "nobody else at its priority");
    let b = s.spawn(2).unwrap();
    assert_eq!(s.schedule(false), None, "equal priority does not preempt on spawn");
    s.yield_now();
    assert_eq!(s.schedule(false), Some((a, b)));
    s.yield_now();
    assert_eq!(s.schedule(false), Some((b, a)));
}

#[test]
fn exit_frees_the_slot_and_idle_cannot_be_touched() {
    let mut s = Sched::new();
    let mut tids = Vec::new();
    for p in 1..MAX_THREADS as u8 {
        tids.push(s.spawn(p).unwrap());
    }
    assert_eq!(s.spawn(1), Err(SchedError::Full));
    assert_eq!(s.spawn(0), Err(SchedError::Priority));
    assert_eq!(s.spawn(MAX_PRIO + 1), Err(SchedError::Priority));
    s.schedule(false);
    let top = s.current();
    assert_eq!(s.priority(top), Some(MAX_THREADS as u8 - 1));
    s.exit(top).unwrap();
    assert_eq!(s.state(top), State::Free);
    let next = s.schedule(false).unwrap().1;
    assert_eq!(s.priority(next), Some(MAX_THREADS as u8 - 2));
    assert_eq!(s.exit(IDLE), Err(SchedError::BadThread));
    assert_eq!(s.exit(top), Err(SchedError::BadThread), "already free");
    assert_eq!(s.wake(Tid(99)), Err(SchedError::BadThread));
    assert!(s.spawn(1).is_ok(), "the slot is reusable");
}

#[test]
fn idle_never_sleeps_or_blocks() {
    let mut s = Sched::new();
    s.sleep_until(0, 100);
    s.block();
    assert_eq!(s.state(IDLE), State::Ready);
    assert_eq!(s.schedule(false), None);
}

#[test]
fn next_wake_is_the_earliest_sleeper() {
    let mut s = Sched::new();
    let a = s.spawn(1).unwrap();
    let b = s.spawn(1).unwrap();
    assert_eq!(s.next_wake(), None);
    s.schedule(false);
    let first = s.current();
    s.sleep_until(0, 50);
    s.schedule(false);
    s.sleep_until(0, 30);
    s.schedule(false);
    assert_eq!(s.current(), IDLE);
    assert_eq!(s.next_wake(), Some(30));
    assert!(first == a || first == b);
}

#[test]
fn load_is_sampled_from_idle_ticks() {
    let st = Stats { ticks: 1000, idle_ticks: 250, switches: 0, preemptions: 0 };
    assert_eq!(st.load_permille(), 750);
    assert_eq!(Stats { ticks: 10, idle_ticks: 99, ..Default::default() }.load_permille(), 0);
}

#[test]
fn stack_high_water() {
    let mut st = [STACK_FILL; 64];
    assert_eq!(stack_unused(&st, STACK_FILL), 256);
    for w in st[40..].iter_mut() {
        *w = 0;
    }
    assert_eq!(stack_unused(&st, STACK_FILL), 160);
}

/// Random operations (a small LCG, no dependency): the invariants hold after every step.
#[test]
fn random_operations_keep_the_invariants() {
    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    let mut rnd = |n: u64| {
        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (x >> 33) % n
    };
    let mut s = Sched::new();
    let mut now = 0u64;
    for _ in 0..20_000 {
        match rnd(10) {
            7 => {
                let d = rnd(3);
                s.wait(now, rnd(3) as u16, (d > 0).then(|| now + d * 5));
            }
            8 => {
                let _ = s.notify(rnd(3) as u16);
            }
            9 => {
                let _ = s.set_priority(Tid(1 + rnd(MAX_THREADS as u64 - 1) as u8), 1 + rnd(MAX_PRIO as u64) as u8);
            }
            0 => {
                let _ = s.spawn(1 + rnd(MAX_PRIO as u64) as u8);
            }
            1 => s.sleep_until(now, now + rnd(20)),
            2 => s.block(),
            3 => {
                let _ = s.wake(Tid(rnd(MAX_THREADS as u64) as u8));
            }
            4 => {
                let _ = s.exit(Tid(1 + rnd(MAX_THREADS as u64 - 1) as u8));
            }
            5 => s.yield_now(),
            _ => {
                now += 1;
                s.tick(now);
            }
        }
        s.schedule(true);
        let cur = s.current();
        // the current thread is ready, and nothing ready outranks it
        assert_eq!(s.state(cur), State::Ready, "current {cur:?}");
        let top = (0..MAX_THREADS)
            .filter(|&i| s.state(Tid(i as u8)) == State::Ready)
            .map(|i| s.priority(Tid(i as u8)).unwrap())
            .max();
        assert_eq!(top, s.priority(cur));
        assert_eq!(s.state(IDLE), State::Ready);
    }
}

#[test]
fn notify_wakes_the_highest_priority_waiter_then_the_longest_waiting() {
    let mut s = Sched::new();
    let lo = s.spawn(2).unwrap();
    let hi = s.spawn(4).unwrap();
    let lo2 = s.spawn(2).unwrap();
    // each waits on queue 7 in turn
    for _ in 0..3 {
        s.schedule(false);
        s.wait(0, 7, None);
    }
    s.schedule(false);
    assert_eq!(s.current(), IDLE);
    assert_eq!(s.waiters(7), 3);
    assert_eq!(s.notify(7), Some(true), "hi outranks idle");
    assert_eq!(s.state(hi), State::Ready);
    s.schedule(true);
    assert_eq!(s.current(), hi);
    assert_eq!(s.notify(7), Some(false), "a priority-2 waiter does not outrank hi");
    let first = [lo, lo2].into_iter().find(|&t| s.state(t) == State::Ready).unwrap();
    assert_eq!(s.notify(7), Some(false));
    assert_eq!(s.notify(7), None, "nobody left: a no-op");
    assert_eq!(s.waiters(7), 0);
    // the one that started waiting first was woken first
    assert_eq!(first, lo);
}

#[test]
fn a_wait_deadline_wakes_at_its_tick_and_other_queues_stay() {
    let mut s = Sched::new();
    let a = s.spawn(3).unwrap();
    let b = s.spawn(2).unwrap();
    s.schedule(false);
    assert_eq!(s.current(), a);
    s.wait(10, 1, Some(15));
    s.schedule(false);
    assert_eq!(s.current(), b);
    s.wait(10, 2, None);
    s.schedule(false);
    assert_eq!(s.next_wake(), Some(15));
    assert_eq!(s.notify(9), None, "another queue");
    let seen = run(&mut s, 11, 5);
    assert_eq!(&seen[..3], &[IDLE, IDLE, IDLE]);
    assert_eq!(seen[4], a, "tick 15 times out a's wait");
    assert!(matches!(s.state(b), State::Waiting { queue: 2, until: None }));
    // a deadline in the past is a yield
    s.wait(20, 3, Some(20));
    assert_eq!(s.state(a), State::Ready);
    // wake() also ends a wait
    assert_eq!(s.wake(b), Ok(false));
    assert_eq!(s.state(b), State::Ready);
}

#[test]
fn set_priority_reevaluates_preemption() {
    let mut s = Sched::new();
    let a = s.spawn(3).unwrap();
    let b = s.spawn(2).unwrap();
    s.schedule(false);
    assert_eq!(s.current(), a);
    assert_eq!(s.set_priority(b, 5), Ok(true), "b now outranks the running a");
    assert_eq!(s.schedule(true), Some((a, b)));
    assert_eq!(s.set_priority(b, 1), Ok(true), "the running b fell below a");
    assert_eq!(s.schedule(true), Some((b, a)));
    assert_eq!(s.set_priority(a, 4), Ok(false));
    assert_eq!(s.priority(a), Some(4));
    assert_eq!(s.set_priority(a, 0), Err(SchedError::Priority));
    assert_eq!(s.set_priority(IDLE, 3), Err(SchedError::BadThread));
}

#[test]
fn us_deadlines_never_wake_early() {
    // 1 kHz: the current tick may be nearly over, so a wait of u us needs ceil(u / 1000) + 1 ticks
    assert_eq!(deadline_after_us(100, 0, 1000), 101);
    assert_eq!(deadline_after_us(100, 1, 1000), 102);
    assert_eq!(deadline_after_us(100, 1000, 1000), 102);
    assert_eq!(deadline_after_us(100, 1001, 1000), 103);
    for us in [1u64, 999, 1000, 1001, 123_456] {
        for into in [0u64, 1, 500, 999] {
            // the tick `now` started `into` us ago; the wake happens at the start of the deadline tick
            let d = deadline_after_us(100, us, 1000);
            let wake_at = (d - 100) * 1000 - into;
            assert!(wake_at >= us, "us {us} into {into}: woke after {wake_at}");
        }
    }
    assert_eq!(deadline_at_us(50, 50_000, 49_000, 1000), 50, "in the past: now");
    assert_eq!(deadline_at_us(50, 50_000, 52_500, 1000), 54);
}

/// rev-735-r2 M1: "check the condition, then wait" is not atomic; a notify in between (an ISR's give()) must not be
/// lost. Before the fix this thread slept forever.
#[test]
fn a_notify_before_the_wait_is_not_lost() {
    let mut s = Sched::new();
    let a = s.spawn(2).unwrap();
    s.schedule(false);
    assert_eq!(s.current(), a);
    // a checked its condition (false); an ISR gives and notifies before a's wait ecall
    assert_eq!(s.notify(5), None, "nobody waits yet");
    s.wait(0, 5, None);
    s.schedule(false);
    assert_eq!(s.state(a), State::Ready, "the kept notify turns the wait into a yield");
    assert_eq!(s.current(), a);
    // consumed: the next wait blocks
    s.wait(0, 5, None);
    s.schedule(false);
    assert!(matches!(s.state(a), State::Waiting { queue: 5, until: None }));
    assert_eq!(s.current(), IDLE);
    // the kept notify is per queue
    assert_eq!(s.notify(6), None);
    assert_eq!(s.notify(5), Some(true));
    s.schedule(true);
    s.wait(0, 5, None);
    s.schedule(false);
    assert!(matches!(s.state(a), State::Waiting { .. }), "queue 6's notify does not wake a wait on 5");
    // an out-of-range queue never blocks
    assert_eq!(s.wake(a), Ok(true));
    s.schedule(true);
    s.wait(0, MAX_QUEUES, None);
    assert_eq!(s.state(a), State::Ready);
}

#[test]
fn the_current_field_offset_lies_inside_the_scheduler() {
    // the kernel's fault path reads one Tid at this offset through a raw pointer (rev-754f L1)
    assert!(Sched::CURRENT_OFFSET + core::mem::size_of::<Tid>() <= core::mem::size_of::<Sched>());
    assert_eq!(core::mem::size_of::<Tid>(), 1);
}

/// The SDIO interrupt (#736) notifies its thread's queue from the trap, with no tick: the waiter outranks the running
/// thread, so the switch is immediate, counted as a preemption, and the interrupted thread keeps its place (still
/// ready) rather than losing its slice rotation.
#[test]
fn a_notify_from_an_interrupt_preempts_a_lower_thread_at_once() {
    let mut s = Sched::new();
    let io = s.spawn(4).unwrap();
    let work = s.spawn(1).unwrap();
    s.schedule(false);
    assert_eq!(s.current(), io);
    s.wait(10, 7, None); // the io thread waits on its queue
    s.schedule(false);
    assert_eq!(s.current(), work);
    let before = s.stats.preemptions;
    assert_eq!(s.notify(7), Some(true), "a waiter was woken");
    assert_eq!(s.schedule(true), Some((work, io)));
    assert_eq!(s.stats.preemptions, before + 1);
    // the io thread waits again: the interrupted thread resumes without waiting for a tick
    s.wait(10, 7, None);
    assert_eq!(s.schedule(false), Some((io, work)));
}

/// esp-radio deletes and re-creates wait queues (#735): a notify kept for a deleted queue must not wake the next
/// owner of its id, and ids above 63 work like the low ones (the kept-notify set is 128 bits wide).
#[test]
fn forgetting_a_queue_drops_its_kept_notify_and_high_ids_keep_theirs() {
    let mut s = Sched::new();
    let a = s.spawn(2).unwrap();
    s.schedule(false);
    let high = MAX_QUEUES - 1;
    assert_eq!(s.notify(high), None);
    assert_eq!(s.notify(9), None);
    s.forget(9);
    s.wait(0, 9, None);
    s.schedule(false);
    assert!(matches!(s.state(a), State::Waiting { queue: 9, .. }), "the forgotten notify is gone");
    assert_eq!(s.notify(9), Some(true));
    s.schedule(true);
    s.wait(0, high, None);
    s.schedule(false);
    assert_eq!(s.state(a), State::Ready, "the kept notify on the highest id turned the wait into a yield");
}

/// The kernel's deferred switch (#735, bench a48f2bac/d1d20c12): a thread inside a critical section calls `wait`, which
/// marks it waiting while it keeps running until the software interrupt's `schedule`. A `notify` in between (its own
/// give, or an interrupt's) must leave it ready and current: the switch then does nothing, and no wake is lost. With
/// no notify the same `schedule` switches away.
#[test]
fn a_wait_whose_switch_is_deferred_is_undone_by_a_notify_before_the_switch() {
    let mut s = Sched::new();
    let a = s.spawn(3).unwrap();
    let b = s.spawn(2).unwrap();
    s.schedule(false);
    assert_eq!(s.current(), a);
    s.wait(5, 20, None);
    assert!(matches!(s.state(a), State::Waiting { queue: 20, .. }));
    assert_eq!(s.current(), a, "still running until the deferred schedule");
    assert_eq!(s.notify(20), Some(false), "a is woken; it does not outrank itself");
    assert_eq!(s.schedule(true), None, "the deferred switch finds a ready again");
    assert_eq!(s.current(), a);
    s.wait(6, 20, None);
    assert_eq!(s.schedule(true), Some((a, b)), "without a notify the deferred switch goes ahead");
}
