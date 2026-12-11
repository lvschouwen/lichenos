//! The C6 kernel's scheduler as pure state (#735): which thread runs, never how. The kernel calls it only from trap
//! context (the timer interrupt and `ecall`), with interrupts off on the single HP core, so nothing here locks.
//!
//! - A fixed table of `MAX_THREADS`; slot 0 is the idle thread (priority 0, always ready, never exits).
//! - The highest-priority ready thread runs. Among equals, the one that ran least recently (round robin), and a
//!   thread that used up its `SLICE_TICKS` gives way to an equal one at the next tick (timer preemption).
//! - A thread becoming ready at a higher priority than the current one preempts it at once (`wake`, `tick`).
//! - Sleep is by absolute tick; `next_wake` is there for tickless idle later (directive §4).
//!
//! Shaped for esp-radio's scheduler interface (task create with a priority, yield, yield from an ISR, current task,
//! usleep, task deletion) without depending on it: the kernel adapter comes with the esp-radio dependency.
#![no_std]
#![forbid(unsafe_code)]

pub mod guard;
pub mod pool;
pub mod wdt;

/// Six kernel threads (seven in the bench builds), the radio thread and esp-radio's runtime threads (`pool::RADIO_SLOTS`).
pub const MAX_THREADS: usize = 12;
pub const PRIO_IDLE: u8 = 0;
pub const MAX_PRIO: u8 = 15;
/// Ticks a thread runs before an equal-priority ready thread gets the CPU (10 ms at the 1 kHz tick).
pub const SLICE_TICKS: u32 = 10;
pub const IDLE: Tid = Tid(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Tid(pub u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Free,
    Ready,
    /// Until this tick (absolute).
    Sleeping(u64),
    /// Until `wake`.
    Blocked,
    /// On wait queue `queue` until a `notify` picks it, or until tick `until` (esp-radio's wait queues).
    Waiting {
        queue: u16,
        until: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedError {
    /// No free slot.
    Full,
    /// Priority 0 is the idle thread's; above `MAX_PRIO` is refused.
    Priority,
    /// Not a live thread, or the idle thread where that is not allowed.
    BadThread,
}

#[derive(Debug, Clone, Copy)]
struct Slot {
    state: State,
    prio: u8,
    /// `Sched::seq` when it last got the CPU: the least recent wins among equals.
    last_run: u32,
    /// `Sched::seq` when it started waiting: among equal priorities `notify` wakes the longest waiter.
    since: u32,
}

const FREE: Slot = Slot { state: State::Free, prio: 0, last_run: 0, since: 0 };

/// Counters for the diag line (directive §7: CPU load, scheduler activity).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub ticks: u64,
    /// Ticks at which the idle thread was the current one (sampled load: 1 - idle / ticks).
    pub idle_ticks: u64,
    pub switches: u32,
    /// Switches forced by the tick or a wake (not a yield, sleep, block or exit).
    pub preemptions: u32,
}

impl Stats {
    /// CPU load in per mille from the sampled idle share; 0 before the first tick.
    pub fn load_permille(&self) -> u32 {
        if self.ticks == 0 {
            return 0;
        }
        let busy = self.ticks - self.idle_ticks.min(self.ticks);
        (busy * 1000 / self.ticks) as u32
    }
}

pub struct Sched {
    slots: [Slot; MAX_THREADS],
    current: Tid,
    /// Ticks the current thread has run since it got the CPU.
    ran: u32,
    seq: u32,
    /// Set by tick/wake when a switch is due; `schedule` acts on it.
    pending: bool,
    /// One bit per wait queue (`MAX_QUEUES`): a `notify` that found no waiter, kept for the next `wait` on that queue
    /// (rev-735-r2 M1: the caller's condition check and its wait `ecall` are not atomic, so a notify in between, from
    /// an ISR or a preempting thread, must not be lost).
    notified: u128,
    pub stats: Stats,
}

/// Wait queue ids are 0..MAX_QUEUES (the kernel's are fixed; esp-radio's, one per semaphore, come from
/// `pool::Ids` at run time).
pub const MAX_QUEUES: u16 = 128;

impl Default for Sched {
    fn default() -> Self {
        Self::new()
    }
}

impl Sched {
    /// The idle thread is slot 0 and current.
    pub const fn new() -> Self {
        let mut slots = [FREE; MAX_THREADS];
        slots[0] = Slot { state: State::Ready, prio: PRIO_IDLE, last_run: 0, since: 0 };
        Sched {
            slots,
            current: IDLE,
            ran: 0,
            seq: 0,
            pending: false,
            notified: 0,
            stats: Stats { ticks: 0, idle_ticks: 0, switches: 0, preemptions: 0 },
        }
    }

    /// Where `current` lies in a `Sched`, for a reader that must not form a reference to it (the kernel's access-fault
    /// path may run while the trap handler holds `&mut`): it reads the one `Tid` through a raw pointer (rev-754f L1).
    pub const CURRENT_OFFSET: usize = core::mem::offset_of!(Sched, current);

    pub fn current(&self) -> Tid {
        self.current
    }

    pub fn state(&self, t: Tid) -> State {
        self.slots.get(t.0 as usize).map_or(State::Free, |s| s.state)
    }

    pub fn priority(&self, t: Tid) -> Option<u8> {
        let s = self.slots.get(t.0 as usize)?;
        (s.state != State::Free).then_some(s.prio)
    }

    /// A new ready thread; it runs at the next `schedule` if it outranks the current one.
    pub fn spawn(&mut self, prio: u8) -> Result<Tid, SchedError> {
        if prio == PRIO_IDLE || prio > MAX_PRIO {
            return Err(SchedError::Priority);
        }
        let i = (1..MAX_THREADS).find(|&i| self.slots[i].state == State::Free).ok_or(SchedError::Full)?;
        self.slots[i] = Slot { state: State::Ready, prio, last_run: self.seq, since: 0 };
        if prio > self.slots[self.current.0 as usize].prio {
            self.pending = true;
        }
        Ok(Tid(i as u8))
    }

    fn live(&self, t: Tid) -> Result<usize, SchedError> {
        let i = t.0 as usize;
        match self.slots.get(i) {
            Some(s) if s.state != State::Free && i != 0 => Ok(i),
            _ => Err(SchedError::BadThread),
        }
    }

    /// End a thread (the current one, or another). Its slot is free at once; the kernel reclaims its stack.
    pub fn exit(&mut self, t: Tid) -> Result<(), SchedError> {
        let i = self.live(t)?;
        self.slots[i] = FREE;
        if t == self.current {
            self.pending = true;
        }
        Ok(())
    }

    /// The current thread sleeps until tick `until`; an `until` not in the future is a yield.
    pub fn sleep_until(&mut self, now: u64, until: u64) {
        if self.current == IDLE {
            return;
        }
        if until > now {
            self.slots[self.current.0 as usize].state = State::Sleeping(until);
        } else {
            self.seq_bump_current();
        }
        self.pending = true;
    }

    /// The current thread blocks until `wake`.
    pub fn block(&mut self) {
        if self.current == IDLE {
            return;
        }
        self.slots[self.current.0 as usize].state = State::Blocked;
        self.pending = true;
    }

    /// Give way to equal-priority ready threads (a higher one would already run).
    pub fn yield_now(&mut self) {
        self.seq_bump_current();
        self.pending = true;
    }

    fn seq_bump_current(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        self.slots[self.current.0 as usize].last_run = self.seq;
    }

    /// Make a blocked or sleeping thread ready (an ISR's wake). True when it outranks the current thread, i.e. the
    /// caller should switch at the end of the ISR (esp-radio's yield_task_from_isr).
    pub fn wake(&mut self, t: Tid) -> Result<bool, SchedError> {
        let i = self.live(t)?;
        if matches!(self.slots[i].state, State::Blocked | State::Sleeping(_) | State::Waiting { .. }) {
            self.slots[i].state = State::Ready;
        }
        let preempt = self.slots[i].state == State::Ready && self.slots[i].prio > self.cur_prio();
        if preempt {
            self.pending = true;
        }
        Ok(preempt)
    }

    fn cur_prio(&self) -> u8 {
        self.slots[self.current.0 as usize].prio
    }

    /// One timer tick at absolute tick `now`: wake due sleepers, count, and decide on preemption. True when a switch is
    /// due (the caller then calls `schedule`).
    pub fn tick(&mut self, now: u64) -> bool {
        self.stats.ticks += 1;
        if self.current == IDLE {
            self.stats.idle_ticks += 1;
        }
        for s in self.slots.iter_mut() {
            if matches!(s.state, State::Sleeping(t) if t <= now)
                || matches!(s.state, State::Waiting { until: Some(t), .. } if t <= now)
            {
                s.state = State::Ready;
            }
        }
        self.ran = self.ran.saturating_add(1);
        let cur = self.cur_prio();
        let higher = self.slots.iter().any(|s| s.state == State::Ready && s.prio > cur);
        let equal_waiting = self.ran >= SLICE_TICKS
            && self
                .slots
                .iter()
                .enumerate()
                .any(|(i, s)| i != self.current.0 as usize && s.state == State::Ready && s.prio == cur);
        if higher || equal_waiting {
            if equal_waiting && !higher {
                self.seq_bump_current();
            }
            self.pending = true;
        }
        self.pending
    }

    /// The thread that should run now: the highest ready priority, least recently run first. Idle is always ready.
    pub fn pick(&self) -> Tid {
        let mut best = IDLE;
        for (i, s) in self.slots.iter().enumerate() {
            if s.state != State::Ready {
                continue;
            }
            let b = &self.slots[best.0 as usize];
            // equal priority: `s` ran less recently than `b` (wrapping sequence numbers); ties keep the lower slot
            let older = (b.last_run.wrapping_sub(s.last_run) as i32) > 0;
            if s.prio > b.prio || (s.prio == b.prio && older) {
                best = Tid(i as u8);
            }
        }
        best
    }

    /// Act on a pending decision: returns `Some((from, to))` when the current thread changes. `preempted` counts the
    /// switch as a preemption (the tick or a wake forced it).
    pub fn schedule(&mut self, preempted: bool) -> Option<(Tid, Tid)> {
        if !self.pending {
            return None;
        }
        self.pending = false;
        let next = self.pick();
        if next == self.current {
            return None;
        }
        let from = self.current;
        self.current = next;
        self.ran = 0;
        self.seq_bump_current();
        self.stats.switches = self.stats.switches.wrapping_add(1);
        if preempted && self.slots[from.0 as usize].state == State::Ready {
            self.stats.preemptions = self.stats.preemptions.wrapping_add(1);
        }
        Some((from, next))
    }

    /// The earliest sleeper's or waiter's wake tick (tickless idle, later).
    pub fn next_wake(&self) -> Option<u64> {
        self.slots
            .iter()
            .filter_map(|s| match s.state {
                State::Sleeping(t) | State::Waiting { until: Some(t), .. } => Some(t),
                _ => None,
            })
            .min()
    }

    /// The current thread waits on `queue` until a `notify` or tick `until` (`None`: no deadline). A notify that came
    /// while nobody waited is consumed here and makes this a yield; so is a deadline not in the future. Either way the
    /// caller re-checks its condition, as after any wake (esp-radio's Compat types loop). A queue id out of range is a
    /// yield too (a caller bug must not block forever).
    pub fn wait(&mut self, now: u64, queue: u16, until: Option<u64>) {
        if self.current == IDLE {
            return;
        }
        if queue >= MAX_QUEUES || self.notified & (1 << queue) != 0 || until.is_some_and(|t| t <= now) {
            if queue < MAX_QUEUES {
                self.notified &= !(1 << queue);
            }
            self.yield_now();
            return;
        }
        self.seq = self.seq.wrapping_add(1);
        let i = self.current.0 as usize;
        self.slots[i].state = State::Waiting { queue, until };
        self.slots[i].since = self.seq;
        self.pending = true;
    }

    /// Wake the highest-priority waiter on `queue` (the longest waiting among equals). `Some(true)` when it outranks
    /// the current thread (switch at the end of the ISR: esp-radio's higher_prio_task_waken), `None` when nobody waits:
    /// then the notify is kept for the queue's next `wait` (a spurious wake at worst, never a lost one).
    pub fn notify(&mut self, queue: u16) -> Option<bool> {
        let mut best: Option<usize> = None;
        for (i, s) in self.slots.iter().enumerate() {
            if !matches!(s.state, State::Waiting { queue: q, .. } if q == queue) {
                continue;
            }
            let better = match best {
                None => true,
                Some(b) => {
                    let b = &self.slots[b];
                    s.prio > b.prio || (s.prio == b.prio && (b.since.wrapping_sub(s.since) as i32) > 0)
                }
            };
            if better {
                best = Some(i);
            }
        }
        let Some(i) = best else {
            if queue < MAX_QUEUES {
                self.notified |= 1 << queue;
            }
            return None;
        };
        self.slots[i].state = State::Ready;
        let preempt = self.slots[i].prio > self.cur_prio();
        if preempt {
            self.pending = true;
        }
        Some(preempt)
    }

    /// Drop a queue's kept notify (esp-radio deleted the queue: its id may be handed out again, and the next owner
    /// must not inherit a wake meant for the old one).
    pub fn forget(&mut self, queue: u16) {
        if queue < MAX_QUEUES {
            self.notified &= !(1 << queue);
        }
    }

    /// Threads waiting on `queue` (a queue may only be deleted when this is 0).
    pub fn waiters(&self, queue: u16) -> usize {
        self.slots.iter().filter(|s| matches!(s.state, State::Waiting { queue: q, .. } if q == queue)).count()
    }

    /// Change a thread's priority (esp-radio's set_task_priority). True when a switch is due: the current thread fell
    /// below a ready one, or a ready one rose above it.
    pub fn set_priority(&mut self, t: Tid, prio: u8) -> Result<bool, SchedError> {
        if prio == PRIO_IDLE || prio > MAX_PRIO {
            return Err(SchedError::Priority);
        }
        let i = self.live(t)?;
        self.slots[i].prio = prio;
        let cur = self.cur_prio();
        let due = self
            .slots
            .iter()
            .enumerate()
            .any(|(j, s)| s.state == State::Ready && j != self.current.0 as usize && s.prio > cur);
        if due {
            self.pending = true;
        }
        Ok(due)
    }
}

/// Bytes of a stack never written, from its low end: the stack is filled with `fill` at creation and grows down.
pub fn stack_unused(words: &[u32], fill: u32) -> usize {
    words.iter().take_while(|&&w| w == fill).count() * 4
}

pub const STACK_FILL: u32 = 0xC6C6_5A5A;

/// The tick deadline for a wait of `us` microseconds from tick `now` at `hz`, never early: ticks are counted from the
/// interrupt, and the current tick may be nearly over, so one tick is added to the rounded-up count.
pub const fn deadline_after_us(now: u64, us: u64, hz: u32) -> u64 {
    let per_tick = 1_000_000 / hz as u64;
    now + us.div_ceil(per_tick) + 1
}

/// The tick deadline for an absolute time `target_us` when tick `now` began at `now_us` (both on SYSTIMER, the clock
/// esp-radio's `now()` must share with its wake-ups); a target in the past is `now` (a yield).
pub const fn deadline_at_us(now: u64, now_us: u64, target_us: u64, hz: u32) -> u64 {
    if target_us <= now_us {
        now
    } else {
        deadline_after_us(now, target_us - now_us, hz)
    }
}

#[cfg(test)]
mod tests;
