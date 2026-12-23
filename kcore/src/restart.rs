//! The restart policy of a system process (ADR-001 section 6, #782): when it ends the kernel starts it again after a
//! backoff of 1, 4 and 16 s, at most 3 times, then marks it failed for this boot (its clients get EPIPE, the kernel stays
//! up). Once the boot's GOOD is written, a process that ran for `WELL_MS` has its three restarts back when it ends
//! (#965): a cause from outside, now and then, cannot use them up for good. Before GOOD they are per boot, so an image on
//! trial gets nothing extra. Pure state machine driven by the time the caller passes in; nothing here waits (invariant 12), the kernel's
//! poll asks `poll(now)` and starts the process when it says so.
//!
//! The kernel reports every end of the process with `ended` (also a start that failed: `ended` again) and every start
//! it completes with `started`. A role with `Restart::Never` is gone for good after its first end.
use crate::sysimg::Restart;

/// The waits before restart 1, 2 and 3, in ms.
pub const BACKOFF_MS: [u64; 3] = [1_000, 4_000, 16_000];
/// Restarts at most, without a life of `WELL_MS` in between.
pub const MAX_RESTARTS: usize = BACKOFF_MS.len();
/// How long a process must have run to count as well again, in ms: far above the 21 s its restarts take together.
pub const WELL_MS: u64 = 5 * 60 * 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Not started yet.
    Idle,
    Running,
    /// Ended; due again at `at` (ms).
    Waiting {
        at: u64,
    },
    /// `poll` said start; waiting for `started` or `ended`.
    Starting,
    /// Ended and never restarted (`Restart::Never`).
    Gone,
    /// Out of restarts: the service stays down until the next boot.
    Failed,
}

#[derive(Clone, Copy, Debug)]
pub struct Restarter {
    policy: Restart,
    state: State,
    restarts: u8,
    /// A life of `WELL_MS` gives the restarts back.
    refunds: bool,
    /// When the start of the current life was handed out.
    since: u64,
}

impl Restarter {
    pub const fn new(policy: Restart) -> Self {
        Restarter { policy, state: State::Idle, restarts: 0, refunds: false, since: 0 }
    }

    pub const fn state(&self) -> State {
        self.state
    }

    /// Restarts handed out so far (the first start is not one), since the last life that gave them back.
    pub const fn restarts(&self) -> usize {
        self.restarts as usize
    }

    /// Whether the process is down for good (clients get EPIPE).
    pub const fn is_failed(&self) -> bool {
        matches!(self.state, State::Failed | State::Gone)
    }

    /// A `Never` role that has not ended yet gets the backoff policy (#863: Home after the boot's GOOD, so a Home that
    /// ends later comes back instead of leaving a dead screen). One that already ended, or is out of restarts, stays so.
    pub fn allow_restarts(&mut self) {
        if self.policy == Restart::Never && !self.is_failed() {
            self.policy = Restart::Backoff;
        }
    }

    /// From now on a life of `WELL_MS` gives the restarts back.
    pub fn allow_refunds(&mut self) {
        self.refunds = true;
    }

    /// A life that ran well ends without a restart being counted (`wait_until`): the restarts come back here.
    pub fn refund(&mut self) {
        self.restarts = 0;
    }

    /// Whether the process runs, and has for `WELL_MS` at `now`. Always false before `allow_refunds`.
    pub const fn ran_well(&self, now: u64) -> bool {
        self.refunds && matches!(self.state, State::Running) && now.saturating_sub(self.since) >= WELL_MS
    }

    /// The process is running (the first start, or a restart `poll` asked for).
    pub fn started(&mut self) {
        if matches!(self.state, State::Idle | State::Starting) {
            self.state = State::Running;
        }
    }

    /// The process ended at `now`, or a start failed. Schedules the next restart, or gives up.
    pub fn ended(&mut self, now: u64) {
        if matches!(self.state, State::Failed | State::Gone | State::Waiting { .. }) {
            return;
        }
        if self.ran_well(now) {
            self.restarts = 0;
        }
        self.state = match (self.policy, BACKOFF_MS.get(self.restarts as usize)) {
            (Restart::Never, _) => State::Gone,
            (Restart::Backoff, Some(w)) => {
                self.restarts += 1;
                State::Waiting { at: now.saturating_add(*w) }
            }
            (Restart::Backoff, None) => State::Failed,
        };
    }

    /// True once, when the restart is due at `now`: the caller starts the process and answers `started` or `ended`.
    pub fn poll(&mut self, now: u64) -> bool {
        match self.state {
            State::Waiting { at } if now >= at => {
                self.state = State::Starting;
                self.since = now;
                true
            }
            _ => false,
        }
    }

    /// The first start of an `Idle` role is under way at `now`: true once, then `started` or `ended` follows.
    pub fn begin(&mut self, now: u64) -> bool {
        match self.state {
            State::Idle => {
                self.state = State::Starting;
                self.since = now;
                true
            }
            _ => false,
        }
    }

    /// A start `poll` or `begin` asked for cannot be tried yet (the place is not reaped, the flash or the allocator is
    /// busy): try again at `at`, and it costs no restart. Only from `Starting`.
    pub fn defer(&mut self, at: u64) {
        if self.state == State::Starting {
            self.state = State::Waiting { at };
        }
    }

    /// A running (or starting) process ended for a reason that is not its own fault, so it costs no restart: again at `at`.
    /// Whatever the policy: the caller (`Supervisor::ended`) bounds how often.
    pub fn wait_until(&mut self, at: u64) {
        if matches!(self.state, State::Running | State::Starting) {
            self.state = State::Waiting { at };
        }
    }

    /// This role cannot start in this boot (its image is refused for good): `Failed` now, no restart spent on it.
    pub fn give_up(&mut self) {
        if self.state != State::Gone {
            self.state = State::Failed;
        }
    }

    /// When the next restart is due, for a timer.
    pub const fn due(&self) -> Option<u64> {
        match self.state {
            State::Waiting { at } => Some(at),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
