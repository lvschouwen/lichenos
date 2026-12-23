//! The service-health window (ADR-001 section 3, #783): on a flash boot GOOD may be written only when every
//! `Service`-role entry of the booted table has been bound and alive for `WINDOW_MS` without a gap in this boot.
//! A restart resets the window of that service, a service marked failed (restart.rs, after its 3 restarts, which no
//! length of running gives back before GOOD) blocks GOOD for the rest of the boot, and a table without services confirms at once, as before.
//!
//! "Alive" means the supervisor says Running: there is no liveness probe (a hung but running service counts as
//! alive; the heartbeat of its own is a later issue). This is a known limit of #783.
//!
//! Pure state machine fed by the kernel's poll with the time it passes in; nothing here waits (invariant 12). A
//! service the caller reports as alive also when fs answers "no card" counts as alive: the caller decides what
//! alive means, this module only sees the ticks. A load-ram boot has no services and so builds `Health::new(0)`.
//!
//! Cadence contract (the kernel's poll, wired in #791): `alive(i, now)` on every poll for each service
//! that is up, with a poll period under `POLL_PERIOD_MAX_MS`; fs answering "no card" still ticks. A kernel that
//! ticks only on events, or polls slower than `MAX_TICK_GAP_MS`, never confirms (fails closed). An index outside
//! the table (a lost `failed`, `bound` or `alive`) poisons the window for the rest of the boot.

use crate::svcsup::Supervisor;

/// The longest poll period the kernel may have; `MAX_TICK_GAP_MS` leaves room for two missed polls.
pub const POLL_PERIOD_MAX_MS: u64 = 1_000;
/// How long every service must have been alive without a gap, in ms.
pub const WINDOW_MS: u64 = 10_000;
/// The longest silence between two alive ticks that is not a gap, in ms. Without ticks within this a service is
/// treated as down, so a hung process cannot ride out the window on its `bound` alone.
pub const MAX_TICK_GAP_MS: u64 = 3 * POLL_PERIOD_MAX_MS;
/// Services tracked at most (the system window holds four places, ADR-001 section 3).
pub const MAX_SERVICES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Svc {
    /// Not bound yet, or down since a restart: no window.
    Down,
    /// Alive since `since`, last seen at `last`.
    Up { since: u64, last: u64 },
    /// Marked failed: never GOOD in this boot.
    Failed,
    /// Out of restarts after reaching the storage medium (#831): a storage failure, which does not hold GOOD back.
    /// Storage is reported degraded instead.
    Degraded,
}

#[derive(Clone, Copy, Debug)]
pub struct Health {
    n: usize,
    /// An out-of-range index was reported: some service's state was lost, so never GOOD.
    poisoned: bool,
    svc: [Svc; MAX_SERVICES],
}

impl Health {
    /// A window over `n` services (indices `0..n`); `n` above `MAX_SERVICES` is clamped by marking the surplus
    /// failed, so an oversized table can never confirm.
    pub const fn new(n: usize) -> Self {
        let mut svc = [Svc::Down; MAX_SERVICES];
        if n > MAX_SERVICES {
            svc[0] = Svc::Failed;
        }
        Health { poisoned: false, n: if n > MAX_SERVICES { MAX_SERVICES } else { n }, svc }
    }

    /// Service `i` is bound and running at `now` (also after a restart): its window starts here.
    pub fn bound(&mut self, i: usize, now: u64) {
        if let Some(s) = self.slot(i)
            && *s != Svc::Failed
        {
            *s = Svc::Up { since: now, last: now };
        }
    }

    /// Service `i` is alive at `now`. A silence longer than `MAX_TICK_GAP_MS` since the last tick is a gap and
    /// restarts the window. Ignored while the service is down or failed (`bound` re-arms it).
    pub fn alive(&mut self, i: usize, now: u64) {
        if let Some(Svc::Up { since, last }) = self.slot(i) {
            if now.saturating_sub(*last) > MAX_TICK_GAP_MS {
                *since = now;
            }
            *last = now;
        }
    }

    /// Service `i` ended and waits for its restart: the window is gone until `bound` again.
    pub fn restarting(&mut self, i: usize) {
        if let Some(s) = self.slot(i)
            && *s != Svc::Failed
        {
            *s = Svc::Down;
        }
    }

    /// Service `i` is out of restarts (or `Gone`): GOOD is never written in this boot.
    pub fn failed(&mut self, i: usize) {
        if let Some(s) = self.slot(i) {
            *s = Svc::Failed;
        }
    }

    /// Service `i` is out of restarts after its last life reached the storage medium: storage is degraded, the OS
    /// goes on and GOOD does not wait for it (#831). A service already `Failed` stays so.
    pub fn degraded(&mut self, i: usize) {
        if let Some(s) = self.slot(i)
            && *s != Svc::Failed
        {
            *s = Svc::Degraded;
        }
    }

    /// Whether some service is down for good because of the storage medium: the status the Status app reads (#822).
    pub fn storage_degraded(&self) -> bool {
        self.svc[..self.n].contains(&Svc::Degraded)
    }

    /// The window of an image whose embedded service table was refused (parse, size or version): no service can be
    /// vouched for, so GOOD is never written (#791). Only an image with no table at all may confirm without services.
    pub const fn refused() -> Self {
        Health { poisoned: true, n: 0, svc: [Svc::Down; MAX_SERVICES] }
    }

    /// A window over the supervisor's services.
    pub fn for_supervisor(sup: &Supervisor) -> Self {
        Health::new(sup.services().count())
    }

    /// One look at the supervisor at `now`: the kernel calls it on every poll and straight after every start or end
    /// it learns of. A failed or gone service is `failed`, a running one is `bound` the first time and `alive` after
    /// that, anything else (waiting for its restart, starting) is `restarting`. This is the whole cadence contract:
    /// a kernel that skips polls shows up as a tick gap (`MAX_TICK_GAP_MS`), never as GOOD.
    pub fn observe(&mut self, sup: &Supervisor, now: u64) {
        for (i, service) in sup.services() {
            if sup.storage_failed(service) {
                self.degraded(i);
            } else if sup.failed(service) {
                self.failed(i);
            } else if !sup.running(service) {
                self.restarting(i);
            } else if self.svc.get(i) == Some(&Svc::Down) {
                self.bound(i, now);
            } else {
                self.alive(i, now);
            }
        }
    }

    /// Whether `confirm_good` may write GOOD at `now`.
    pub fn may_confirm_good(&self, now: u64) -> bool {
        !self.poisoned
            && self.svc[..self.n].iter().all(|s| match *s {
                Svc::Up { since, last } => {
                    now.saturating_sub(last) <= MAX_TICK_GAP_MS && now.saturating_sub(since) >= WINDOW_MS
                }
                Svc::Degraded => true,
                _ => false,
            })
            && !self.svc.contains(&Svc::Failed)
    }

    fn slot(&mut self, i: usize) -> Option<&mut Svc> {
        if i < self.n {
            self.svc.get_mut(i)
        } else {
            self.poisoned = true;
            None
        }
    }
}

/// A `Health` window bound to ONE clock: `observe` and `may_confirm_good` both read it, so no caller can feed the window
/// with one clock and ask it with another (a constant offset between two would break the gap and window checks, #655
/// clock switch). The kernel passes `svc`'s timebase.
#[derive(Clone, Copy, Debug)]
pub struct Gate {
    h: Health,
    clock: fn() -> u64,
}

impl Gate {
    pub const fn new(h: Health, clock: fn() -> u64) -> Self {
        Gate { h, clock }
    }

    pub fn observe(&mut self, sup: &Supervisor) {
        self.h.observe(sup, (self.clock)());
    }

    pub fn may_confirm_good(&self) -> bool {
        self.h.may_confirm_good((self.clock)())
    }

    pub fn storage_degraded(&self) -> bool {
        self.h.storage_degraded()
    }
}

#[cfg(test)]
mod tests;
