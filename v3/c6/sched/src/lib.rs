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

pub mod wdt;

pub const MAX_THREADS: usize = 8;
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
}

const FREE: Slot = Slot { state: State::Free, prio: 0, last_run: 0 };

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
    pub stats: Stats,
}

impl Default for Sched {
    fn default() -> Self {
        Self::new()
    }
}

impl Sched {
    /// The idle thread is slot 0 and current.
    pub const fn new() -> Self {
        let mut slots = [FREE; MAX_THREADS];
        slots[0] = Slot { state: State::Ready, prio: PRIO_IDLE, last_run: 0 };
        Sched {
            slots,
            current: IDLE,
            ran: 0,
            seq: 0,
            pending: false,
            stats: Stats { ticks: 0, idle_ticks: 0, switches: 0, preemptions: 0 },
        }
    }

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
        self.slots[i] = Slot { state: State::Ready, prio, last_run: self.seq };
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
        if matches!(self.slots[i].state, State::Blocked | State::Sleeping(_)) {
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
            if matches!(s.state, State::Sleeping(t) if t <= now) {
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

    /// The earliest sleeper's wake tick (tickless idle, later).
    pub fn next_wake(&self) -> Option<u64> {
        self.slots.iter().filter_map(|s| if let State::Sleeping(t) = s.state { Some(t) } else { None }).min()
    }
}

/// Bytes of a stack never written, from its low end: the stack is filled with `fill` at creation and grows down.
pub fn stack_unused(words: &[u32], fill: u32) -> usize {
    words.iter().take_while(|&&w| w == fill).count() * 4
}

pub const STACK_FILL: u32 = 0xC6C6_5A5A;

#[cfg(test)]
mod tests;
