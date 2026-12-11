//! The wall clock's userspace half (#764). The kernel keeps UTC apart from the monotonic clock and says how far it can be
//! believed (`system::WallTime`); this module adds what a program does with that:
//!
//! - **Validity for a purpose** (`Need`, `WallTime::suitable`): display and logs take any known time, TLS certificate checks
//!   an estimate within an hour, one-time passwords only a `Trusted` reading within 10 s. An unknown clock is never suitable
//!   and uptime is never offered in its place. The limits mirror `kcore::clock`; the two are pinned by a test of the
//!   documented values.
//! - **A cached reading** (`Cached`): one `TIME_GET` serves many reads. Between refreshes the reading advances by the
//!   monotonic clock and its uncertainty grows by the worst-case slew rate (1/2048), so a cached value never claims more
//!   than the kernel's own would.
//! - **Calendar and zones** (`civil`, `zone`): UTC to a date, ISO 8601 text, POSIX `TZ` rule strings with daylight time.
//! - **Alarms** (`alarm`): the next UTC instant a time of day on chosen weekdays fires in a zone, across daylight changes.
//!   Timezones are userspace; the `time.zone` setting holds the string.
pub mod alarm;
pub mod civil;
pub mod zone;

use crate::abi::svc::system::ClockState;
use crate::os::{Os, Result};
use crate::system::{System, WallTime};
use crate::time::Clock;

/// What a reading is needed for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    Display,
    Tls,
    Totp,
}

/// An estimate this good (microseconds) is enough for a certificate's validity window.
pub const TLS_MAX_US: u64 = 3_600_000_000;
/// One-time passwords: 10 s.
pub const TOTP_MAX_US: u64 = 10_000_000;
/// A cached reading older than this is read again.
pub const REFRESH_US: u64 = 30_000_000;
/// An unknown clock is asked again after this (it may have been set meanwhile), no more often.
pub const UNKNOWN_RETRY_US: u64 = 1_000_000;

impl WallTime {
    /// Whether this reading is good enough for `need` (unknown is never suitable).
    pub fn suitable(&self, need: Need) -> bool {
        match need {
            Need::Display => self.state != ClockState::Unknown,
            Need::Tls => self.state != ClockState::Unknown && self.uncertainty_us <= TLS_MAX_US,
            Need::Totp => self.state == ClockState::Trusted && self.uncertainty_us <= TOTP_MAX_US,
        }
    }

    /// The reading `dt_us` of monotonic time later, without asking the kernel: UTC moves on, the uncertainty grows by
    /// 1/2048 of the elapsed time (the slew rate bounds how far the kernel's own clock can drift from this one).
    pub fn advanced(&self, dt_us: u64) -> WallTime {
        if self.state == ClockState::Unknown {
            return *self;
        }
        let mut w = *self;
        w.utc_us = w.utc_us.saturating_add(dt_us);
        w.uncertainty_us = w.uncertainty_us.saturating_add(dt_us / 2048 + 1);
        // an estimate that has aged past the trust bound is no longer trusted
        if w.state == ClockState::Trusted && w.uncertainty_us > 2_000_000 {
            w.state = ClockState::Estimated;
        }
        w
    }
}

/// A `TIME_GET` result kept with the monotonic instant it was read at.
pub struct Cached<O: Os> {
    clock: Clock<O>,
    last: Option<(WallTime, u64)>,
}

impl<O: Os> Cached<O> {
    pub fn new(os: O) -> Self {
        Cached { clock: Clock(os), last: None }
    }

    /// The wall clock now: the cached reading advanced, or a fresh `TIME_GET` when there is none, it is older than
    /// `REFRESH_US`, or it was unknown a moment ago.
    pub fn now(&mut self, sys: &mut System<O>) -> Result<WallTime> {
        let mono = self.clock.now()?.as_micros();
        if let Some((w, at)) = &self.last {
            let age = mono.saturating_sub(*at);
            let limit = if w.state == ClockState::Unknown { UNKNOWN_RETRY_US } else { REFRESH_US };
            if age < limit {
                return Ok(w.advanced(age));
            }
        }
        let w = sys.time()?;
        self.last = Some((w, mono));
        Ok(w)
    }

    /// Forgets the cached reading (after this program set the clock itself).
    pub fn invalidate(&mut self) {
        self.last = None;
    }

    /// Whether the clock is good enough for `need` right now; an error from the kernel is "no".
    pub fn suitable(&mut self, sys: &mut System<O>, need: Need) -> bool {
        self.now(sys).is_ok_and(|w| w.suitable(need))
    }
}

#[cfg(test)]
mod tests;
