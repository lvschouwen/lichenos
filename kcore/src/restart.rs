//! The restart policy of a system process (ADR-001 section 6, #782): when it ends the kernel starts it again after a
//! backoff of 1, 4 and 16 s, at most 3 times per boot, then marks it failed (its clients get EPIPE, the kernel stays
//! up). Pure state machine driven by the time the caller passes in; nothing here waits (invariant 12), the kernel's
//! poll asks `poll(now)` and starts the process when it says so.
//!
//! The kernel reports every end of the process with `ended` (also a start that failed: `ended` again) and every start
//! it completes with `started`. A role with `Restart::Never` is gone for good after its first end.
use crate::sysimg::Restart;

/// The waits before restart 1, 2 and 3, in ms.
pub const BACKOFF_MS: [u64; 3] = [1_000, 4_000, 16_000];
/// Restarts at most, per boot.
pub const MAX_RESTARTS: usize = BACKOFF_MS.len();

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
}

impl Restarter {
    pub const fn new(policy: Restart) -> Self {
        Restarter { policy, state: State::Idle, restarts: 0 }
    }

    pub const fn state(&self) -> State {
        self.state
    }

    /// Restarts handed out so far (the first start is not one).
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
                true
            }
            _ => false,
        }
    }

    /// The first start of an `Idle` role is under way: true once, then `started` or `ended` follows.
    pub fn begin(&mut self) -> bool {
        match self.state {
            State::Idle => {
                self.state = State::Starting;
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
