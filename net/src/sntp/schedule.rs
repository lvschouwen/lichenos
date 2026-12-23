//! When the time-sync process asks again (#872): pure scheduling over the monotonic clock, so the loop around it is glue.
//!
//! - Start: the first try comes `FIRST_US` after boot (the network needs a lease first).
//! - No network yet: ask again in `IDLE_US` (a cheap check, nothing sent).
//! - A failure (no answer, refusal, DNS): back off 10 s, 20 s, 40 s ... up to `FAIL_MAX_US`; the count resets on a success
//!   and on a new network, the latter once in `RESET_US`. While the clock is not known at all the pause after a failure
//!   stops at `UNKNOWN_MAX_US`.
//! - A far sample that waits for a second opinion is followed up once after `FAIL_MIN_US`. If that does not settle it, the
//!   servers disagree, and the pause grows like a failure's (#965: they are not to be asked every 10 s for ever).
//! - Kiss-o'-Death: the server asked us to go away: wait at least `KOD_US`.
//! - A success (set, or kept because the clock agreed): ask again after `OK_US`; an unknown clock never reaches this state
//!   from a keep, so a clock that is still unknown keeps retrying fast.
//!
//! The outcome and its age are what the system service's `TIME_SYNC` op reports to Status (no server name, no address).

/// Microseconds from boot to the first try.
pub const FIRST_US: u64 = 5_000_000;
/// Between checks while the network has no address.
pub const IDLE_US: u64 = 5_000_000;
/// First failure back-off, doubled per failure up to `FAIL_MAX_US`.
pub const FAIL_MIN_US: u64 = 10_000_000;
pub const FAIL_MAX_US: u64 = 60 * 60 * 1_000_000;
/// The longest pause after a failure while the clock is not known.
pub const UNKNOWN_MAX_US: u64 = 15 * 60 * 1_000_000;
/// A network that comes back shortens the pause at most this often: a link that drops all the time is no new network.
pub const RESET_US: u64 = 15 * 60 * 1_000_000;
pub const KOD_US: u64 = 30 * 60 * 1_000_000;
/// Between successful syncs: the slew allowance (1/2048) keeps an hour's drift well inside a second.
pub const OK_US: u64 = 60 * 60 * 1_000_000;

/// How the last attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Not tried yet.
    None,
    /// The clock was set.
    Set,
    /// The clock already agreed (within its own uncertainty), or a second opinion is awaited.
    Kept,
    /// No address on the network yet.
    NoNetwork,
    /// No server answered, or none sent a believable answer.
    Failed,
    /// A server told us to stop (stratum 0).
    Kod,
}

#[derive(Clone, Copy, Debug)]
pub struct Schedule {
    next_us: u64,
    fails: u32,
    /// The quick follow-up for a second opinion is used up.
    followed_up: bool,
    /// When a new network last shortened the pause.
    reset_at_us: Option<u64>,
    last: Outcome,
    last_at_us: u64,
}

impl Schedule {
    pub const fn new() -> Self {
        Schedule {
            next_us: FIRST_US,
            fails: 0,
            followed_up: false,
            reset_at_us: None,
            last: Outcome::None,
            last_at_us: 0,
        }
    }

    pub fn due(&self, now_us: u64) -> bool {
        now_us >= self.next_us
    }

    /// Microseconds until the next try (0 when due).
    pub fn wait_us(&self, now_us: u64) -> u64 {
        self.next_us.saturating_sub(now_us)
    }

    pub fn last(&self) -> (Outcome, u64) {
        (self.last, self.last_at_us)
    }

    /// A far sample waits for a second opinion: ask again soon (another server). A second time in a row the servers
    /// disagree, and that pause grows.
    pub fn again_soon(&mut self, now_us: u64) {
        self.last = Outcome::Kept;
        self.last_at_us = now_us;
        let wait = if self.followed_up { self.back_off() } else { FAIL_MIN_US };
        self.followed_up = !self.followed_up;
        self.next_us = now_us.saturating_add(wait);
    }

    /// The clock is about to be set: nothing is due until `done` says how that went, and the failures so far still count.
    pub fn hold(&mut self, now_us: u64) {
        self.next_us = now_us.saturating_add(OK_US);
    }

    /// The network is back or another one: what failed on the old one says nothing about this one. A Kiss-o'-Death and
    /// the hour after a success stand.
    pub fn new_network(&mut self, now_us: u64) {
        let lately = self.reset_at_us.is_some_and(|at| now_us.saturating_sub(at) < RESET_US);
        if self.fails == 0 || self.last == Outcome::Kod || lately {
            return;
        }
        self.reset_at_us = Some(now_us);
        self.fails = 0;
        self.followed_up = false;
        self.next_us = self.next_us.min(now_us.saturating_add(IDLE_US));
    }

    /// The attempt that just failed left the clock unknown: nothing else gives the badge the time, so ask again sooner.
    pub fn clock_unknown(&mut self, now_us: u64) {
        self.next_us = self.next_us.min(now_us.saturating_add(UNKNOWN_MAX_US));
    }

    fn back_off(&mut self) -> u64 {
        let w = FAIL_MIN_US.saturating_mul(1u64 << self.fails.min(20)).min(FAIL_MAX_US);
        self.fails = self.fails.saturating_add(1);
        w
    }

    /// Records how an attempt that started at `now_us` ended and schedules the next one. `known`: the clock has a time.
    pub fn done(&mut self, now_us: u64, outcome: Outcome, known: bool) {
        self.last = outcome;
        self.last_at_us = now_us;
        // no network is no verdict on the servers: a follow-up already spent stays spent
        self.followed_up &= outcome == Outcome::NoNetwork;
        let wait = match outcome {
            Outcome::Set | Outcome::Kept => {
                self.fails = 0;
                if known {
                    OK_US
                } else {
                    // a second opinion is awaited on an unknown clock only after a failure; keep trying soon
                    FAIL_MIN_US
                }
            }
            Outcome::NoNetwork | Outcome::None => IDLE_US,
            Outcome::Kod => {
                self.fails = self.fails.saturating_add(1);
                KOD_US
            }
            Outcome::Failed => self.back_off(),
        };
        self.next_us = now_us.saturating_add(wait);
    }
}

impl Default for Schedule {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_try_waits_for_the_network_then_a_sync_waits_an_hour() {
        let mut s = Schedule::new();
        assert!(!s.due(1_000_000) && s.due(FIRST_US));
        s.done(FIRST_US, Outcome::NoNetwork, false);
        assert!(!s.due(FIRST_US + IDLE_US - 1) && s.due(FIRST_US + IDLE_US));
        s.done(20_000_000, Outcome::Set, true);
        assert_eq!(s.wait_us(20_000_000), OK_US);
        assert_eq!(s.last(), (Outcome::Set, 20_000_000));
    }

    #[test]
    fn failures_back_off_by_doubling_to_a_cap_and_a_success_resets() {
        let mut s = Schedule::new();
        let mut now = 0u64;
        let mut waits = std::vec::Vec::new();
        for _ in 0..12 {
            s.done(now, Outcome::Failed, false);
            waits.push(s.wait_us(now));
            now = s.next_us;
        }
        assert_eq!(&waits[..4], &[10_000_000, 20_000_000, 40_000_000, 80_000_000]);
        assert!(waits.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(*waits.last().unwrap(), FAIL_MAX_US);
        s.done(now, Outcome::Set, true);
        s.done(now, Outcome::Failed, true);
        assert_eq!(s.wait_us(now), FAIL_MIN_US, "the count started over");
    }

    #[test]
    fn a_kiss_of_death_waits_half_an_hour_and_an_unknown_clock_never_idles_for_an_hour() {
        let mut s = Schedule::new();
        s.done(0, Outcome::Kod, false);
        assert_eq!(s.wait_us(0), KOD_US);
        s.done(0, Outcome::Kept, false);
        assert_eq!(s.wait_us(0), FAIL_MIN_US);
    }

    #[test]
    fn a_link_that_is_away_at_every_follow_up_does_not_keep_the_pause_short() {
        let mut s = Schedule::new();
        let mut now = 0;
        for _ in 0..12 {
            s.again_soon(now);
            now = s.next_us;
            s.done(now, Outcome::NoNetwork, false);
            now = s.next_us;
        }
        s.again_soon(now);
        let first = s.wait_us(now);
        s.again_soon(now);
        assert!(first.max(s.wait_us(now)) > 30 * FAIL_MIN_US, "the pause has grown");
    }

    #[test]
    fn the_clock_wrapping_far_ahead_does_not_overflow() {
        let mut s = Schedule::new();
        s.done(u64::MAX - 5, Outcome::Failed, false);
        assert!(!s.due(u64::MAX - 5) || s.wait_us(u64::MAX - 5) == 0);
    }
}
