//! The wall clock (#764): UTC as the monotonic clock plus a correction, kept apart from the monotonic clock itself.
//!
//! TIME_MONO (µs since boot) and every timer deadline never see this module: a correction changes only what
//! `read` reports, so no deadline can move backwards. The clock starts `Unknown` at every cold boot and warm reset
//! (the monotonic epoch restarts too) and is never faked from uptime; only `set` (owner, network) or `restore`
//! (retained evidence, none on this board yet) make it known. All inputs are the caller's monotonic `now` in µs.
//!
//! Corrections: a first set, a manual set or a difference over `SLEW_MAX_US` is a **step** (UTC jumps, possibly
//! backwards); a smaller difference from a network source is **slewed** at 1/2048, so UTC keeps running forward
//! (at 0.9995 of real time at worst) while the error shrinks. Uncertainty is the source's own, plus what is still to
//! slew, plus 1/16384 of the time since the last set (the crystal's worst case).
//!
//! Trust: only an authenticated source gives `Trusted`, and only while its uncertainty stays within
//! `TRUST_MAX_US`; everything else is `Estimated`. An unauthenticated network source never overrides a still-valid
//! `Trusted` reading (it could be spoofed); the owner's manual set always may.
pub use lichen_abi::svc::system::{ClockState, TimeInfo, TimeSource};

/// Slew rate 1/2048 (488 ppm, close to the 500 ppm NTP daemons use): 100 ms takes about 205 s. A shift, not a divide:
/// the kernel image has no room for a 64-bit division libcall per use.
pub const SLEW_SHIFT: u32 = 11;
/// Assumed worst-case drift between two sets: 1/16384 (61 ppm; the crystal is rated 10 to 40).
pub const DRIFT_SHIFT: u32 = 14;
/// A difference above this is stepped, not slewed.
pub const SLEW_MAX_US: u64 = 500_000;
/// `Trusted` lasts while the uncertainty is at most this (2 s).
pub const TRUST_MAX_US: u64 = 2_000_000;
/// Earliest and latest UTC a source may set (2025-01-01 and 2100-01-01, in µs): a value outside is a broken source.
pub const MIN_UTC_US: u64 = 1_735_689_600_000_000;
pub const MAX_UTC_US: u64 = 4_102_444_800_000_000;

/// A `now` earlier than the clock's anchor by more than this (5 ms: two harts read the tick apart) means the monotonic
/// input went backwards; the clock then reads `Unknown` rather than guess.
pub const BACKWARD_TOLERANCE_US: u64 = 5_000;

/// What a reading is needed for; `Clock::suitable` is the one policy (fail safely: unknown is never suitable).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// Display and log timestamps: any known time.
    Display,
    /// Certificate validity windows are days wide: an estimate within an hour will do, never an unknown clock.
    Tls,
    /// One-time passwords: within 10 s, and a `Trusted` source (an owner-typed time is too coarse to rely on).
    Totp,
}

const TLS_MAX_US: u64 = 3_600_000_000;
const TOTP_MAX_US: u64 = 10_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockError {
    /// The time is outside `MIN_UTC_US..=MAX_UTC_US`.
    BadTime,
    /// The source cannot be named by a setter (`None`, or `Rtc` outside `restore`).
    BadSource,
    /// A weaker source than the current reading's; try again once that one has aged.
    Outranked,
}

/// What a `set` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Correction {
    /// UTC jumped by this many µs (first set: the distance from nothing, reported as 0).
    Stepped(i64),
    /// UTC keeps running and absorbs this many µs at 1/2048.
    Slewing(i64),
}

#[derive(Clone, Copy, Debug)]
struct Synced {
    /// UTC at `anchor`, with everything slewed before `anchor` folded in.
    utc: u64,
    anchor: u64,
    /// What is left to slew after `anchor` (signed).
    slew_left: i64,
    sync: u64,
    uncertainty: u64,
    source: TimeSource,
}

#[derive(Clone, Copy, Debug)]
pub struct Clock {
    synced: Option<Synced>,
}

const fn slewed(us: u64) -> u64 {
    us >> SLEW_SHIFT
}
const fn drifted(us: u64) -> u64 {
    us >> DRIFT_SHIFT
}

impl Synced {
    /// A clock stepped to `utc` at `now`.
    fn fresh(now: u64, utc: u64, uncertainty: u64, source: TimeSource) -> Self {
        Synced { utc, anchor: now, slew_left: 0, sync: now, uncertainty, source }
    }
    /// UTC at `now` and what is still to slew then: one evaluation serves the reading, the uncertainty and a fold.
    #[inline(never)]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn eval(&self, now: u64) -> (u64, u64) {
        let d = now.saturating_sub(self.anchor);
        let left = self.slew_left.unsigned_abs();
        let applied = slewed(d).min(left);
        // utc < 2^52 (MAX_UTC_US), d and applied < 2^63 (µs since boot): the sums cannot wrap, so plain 64-bit adds.
        let base = self.utc.wrapping_add(d);
        let utc = if self.slew_left >= 0 { base.wrapping_add(applied) } else { base.wrapping_sub(applied) };
        (utc, left - applied)
    }
    #[inline(never)]
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn info(&self, now: u64) -> TimeInfo {
        let (utc_us, left) = self.eval(now);
        let aged = drifted(now.saturating_sub(self.sync)) + 1;
        let uncertainty_us = self.uncertainty.saturating_add(left + aged);
        let trusted = self.source == TimeSource::NetworkAuth && uncertainty_us <= TRUST_MAX_US;
        let state = if trusted { ClockState::Trusted } else { ClockState::Estimated };
        TimeInfo { state, source: self.source, utc_us, uncertainty_us }
    }
    /// Fold the slew done so far into the anchor, so a new correction starts from what UTC reads now.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn settle(&mut self, now: u64) {
        let (utc, left) = self.eval(now);
        self.slew_left = if self.slew_left >= 0 { left as i64 } else { -(left as i64) };
        self.utc = utc;
        self.anchor = self.anchor.max(now);
    }
}

impl Clock {
    /// Unknown: the state at every boot.
    pub const fn new() -> Self {
        Clock { synced: None }
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn read(&self, now: u64) -> TimeInfo {
        match &self.synced {
            Some(s) if now.saturating_add(BACKWARD_TOLERANCE_US) >= s.anchor => s.info(now),
            _ => TimeInfo { state: ClockState::Unknown, source: TimeSource::None, utc_us: 0, uncertainty_us: u64::MAX },
        }
    }

    /// Whether the current reading is good enough for `need`.
    pub fn suitable(&self, now: u64, need: Need) -> bool {
        let t = self.read(now);
        match need {
            Need::Display => t.state != ClockState::Unknown,
            Need::Tls => t.state != ClockState::Unknown && t.uncertainty_us <= TLS_MAX_US,
            Need::Totp => t.state == ClockState::Trusted && t.uncertainty_us <= TOTP_MAX_US,
        }
    }

    /// Retained evidence (a battery-backed RTC, if the board ever has one) at boot: only while still unknown, and only
    /// ever `Estimated`. The caller states how stale the evidence can be in `uncertainty_us`.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn restore(&mut self, now: u64, utc_us: u64, uncertainty_us: u64) -> Result<(), ClockError> {
        if !(MIN_UTC_US..=MAX_UTC_US).contains(&utc_us) {
            return Err(ClockError::BadTime);
        }
        if self.synced.is_none() {
            self.synced = Some(Synced::fresh(now, utc_us, uncertainty_us, TimeSource::Rtc));
        }
        Ok(())
    }

    /// Set or correct UTC to `utc_us` (as of `now`) from `source` with the source's own `uncertainty_us`.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn set(
        &mut self,
        now: u64,
        utc_us: u64,
        source: TimeSource,
        uncertainty_us: u64,
    ) -> Result<Correction, ClockError> {
        if !matches!(source, TimeSource::Manual | TimeSource::Network | TimeSource::NetworkAuth) {
            return Err(ClockError::BadSource);
        }
        if !(MIN_UTC_US..=MAX_UTC_US).contains(&utc_us) {
            return Err(ClockError::BadTime);
        }
        let Some(cur) = self.synced.as_mut() else {
            self.synced = Some(Synced::fresh(now, utc_us, uncertainty_us, source));
            return Ok(Correction::Stepped(0));
        };
        let was = cur.info(now);
        if source == TimeSource::Network && was.state == ClockState::Trusted {
            return Err(ClockError::Outranked);
        }
        let delta = utc_us as i64 - was.utc_us as i64;
        let step = source == TimeSource::Manual || delta.unsigned_abs() > SLEW_MAX_US;
        if step {
            *cur = Synced::fresh(now, utc_us, uncertainty_us, source);
            return Ok(Correction::Stepped(delta));
        }
        cur.settle(now);
        cur.slew_left = delta;
        cur.sync = now;
        cur.uncertainty = uncertainty_us;
        cur.source = source;
        Ok(Correction::Slewing(delta))
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
