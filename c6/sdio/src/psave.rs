//! When the Wi-Fi radio may sleep between beacons (#991). Pure policy, as [`crate::txpower`]: no driver call and no clock
//! read, time is a wrapping count of milliseconds. The kernel's radio thread sets what [`PowerSave`] answers.
//!
//! - The radio sleeps once the screen is off and the P4 has sent no frame for [`QUIET_MS`]. What arrives does not count (a busy
//!   network sends broadcasts all day), and neither do the driver's own frames.
//! - It is awake again at once for a frame of the P4's (which goes out first) or for the screen.
//! - Every start of the radio and every join begins awake, and a lost link ends the sleep. The thread only asks while the
//!   station is up, so nothing changes while a join, a leave or a scan runs.
//! - A driver that refuses is left awake until the next start. One that does not even take "awake" is told again every
//!   [`AGAIN_MS`], because it may sleep on with the screen on.
//!
//! A screen switched on and off cannot flood the driver: every sleep comes [`QUIET_MS`] or more after the screen or a frame
//! was last seen, so there are never two sleeps, and never more than one wake, within that time. A wake is never held back.

/// How long the screen is off and the P4 quiet before the radio sleeps.
pub const QUIET_MS: u32 = 10_000;
/// How long until a driver that did not take "awake" is told again.
pub const AGAIN_MS: u32 = 1_000;

/// What the thread sets in the driver.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// No power save: the receiver stays on.
    Awake,
    /// Modem sleep: the station wakes for every DTIM beacon.
    Sleep,
}

#[derive(Clone, Copy, Debug)]
pub struct PowerSave {
    asleep: bool,
    refused: bool,
    /// When the screen was last on or a frame of the P4's last went out; `None` after a start or a join.
    seen_at: Option<u32>,
    /// The driver did not take "awake": when it is told again.
    wake_at: Option<u32>,
    changes: u32,
}

impl PowerSave {
    pub const fn new() -> PowerSave {
        PowerSave { asleep: false, refused: false, seen_at: None, wake_at: None, changes: 0 }
    }

    /// The radio was started: the driver is set awake, and may be asked again.
    pub fn started(&mut self) {
        self.asleep = false;
        self.refused = false;
        self.seen_at = None;
        self.wake_at = None;
    }

    /// A join begins, or the link is lost: awake. The thread sets [`Mode::Awake`] whatever the radio did before.
    pub fn join(&mut self) {
        if self.asleep {
            self.asleep = false;
            self.changes = self.changes.saturating_add(1);
        }
        self.seen_at = None;
    }

    /// One look while the station is up, after the frames: `sent` says that one of the P4's went to the driver since the last
    /// look. The answer is a change to set in the driver.
    pub fn step(&mut self, screen_on: bool, sent: bool, now: u32) -> Option<Mode> {
        if self.wake_at.is_some_and(|at| now.wrapping_sub(at) as i32 >= 0) {
            self.wake_at = None;
            return Some(Mode::Awake);
        }
        let busy = screen_on || sent;
        let since = match self.seen_at {
            Some(t) if !busy => t,
            _ => now,
        };
        self.seen_at = Some(since);
        let sleep = !busy && !self.refused && (self.asleep || now.wrapping_sub(since) >= QUIET_MS);
        if sleep == self.asleep {
            return None;
        }
        self.asleep = sleep;
        self.changes = self.changes.saturating_add(1);
        Some(if sleep { Mode::Sleep } else { Mode::Awake })
    }

    /// The driver did not take the last change, or reads back something else; `awake` says whether it took "awake" after that.
    /// True the first time since the start: say it.
    pub fn refused(&mut self, awake: bool, now: u32) -> bool {
        self.wake_at = (!awake).then(|| now.wrapping_add(AGAIN_MS));
        if self.asleep {
            // the sleep that was asked for never happened
            self.asleep = false;
            self.changes = self.changes.saturating_sub(1);
        }
        !core::mem::replace(&mut self.refused, true)
    }

    /// For the C6's log line.
    pub fn name(&self) -> &'static str {
        match (self.refused, self.asleep) {
            (true, _) => "refused",
            (false, true) => "sleep",
            (false, false) => "awake",
        }
    }

    /// Changes since the C6 booted.
    pub fn changes(&self) -> u32 {
        self.changes
    }
}

impl Default for PowerSave {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A radio that sleeps: started at 0, the screen off.
    fn asleep() -> PowerSave {
        let mut p = PowerSave::new();
        p.started();
        assert_eq!(p.step(false, false, 0), None);
        assert_eq!(p.step(false, false, QUIET_MS), Some(Mode::Sleep));
        p
    }

    #[test]
    fn it_sleeps_ten_seconds_after_the_screen_went_off() {
        let mut p = PowerSave::new();
        for now in (0..60_000).step_by(10) {
            assert_eq!(p.step(true, false, now), None, "never with the screen on");
        }
        assert_eq!(p.step(false, false, 59_990 + QUIET_MS - 1), None);
        assert_eq!(p.name(), "awake");
        assert_eq!(p.step(false, false, 59_990 + QUIET_MS), Some(Mode::Sleep));
        assert_eq!(p.step(false, false, 59_990 + QUIET_MS + 10), None, "set once");
        assert_eq!((p.name(), p.changes()), ("sleep", 1));
    }

    #[test]
    fn a_frame_of_the_p4_wakes_it_at_once_and_starts_the_ten_seconds_again() {
        let mut p = asleep();
        assert_eq!(p.step(false, true, QUIET_MS + 1), Some(Mode::Awake));
        assert_eq!(p.step(false, true, QUIET_MS + 5_000), None);
        assert_eq!(p.step(false, false, 2 * QUIET_MS + 4_999), None);
        assert_eq!(p.step(false, false, 2 * QUIET_MS + 5_000), Some(Mode::Sleep));
        assert_eq!(p.changes(), 3);
    }

    #[test]
    fn the_screen_wakes_it_at_once() {
        let mut p = asleep();
        assert_eq!(p.step(true, false, QUIET_MS + 1), Some(Mode::Awake));
        assert_eq!((p.name(), p.changes()), ("awake", 2));
    }

    #[test]
    fn a_start_and_a_join_begin_awake_and_wait_the_ten_seconds_anew() {
        let mut p = asleep();
        p.join();
        assert_eq!((p.name(), p.changes()), ("awake", 2), "a lost connection: the next join begins awake");
        assert_eq!(p.step(false, false, 100_000), None);
        assert_eq!(p.step(false, false, 100_000 + QUIET_MS), Some(Mode::Sleep));
        p.started();
        assert_eq!((p.name(), p.changes()), ("awake", 3), "a start sets nothing that counts");
        assert_eq!(p.step(false, false, 200_000), None);
        assert_eq!(p.step(false, false, 200_000 + QUIET_MS - 1), None);
    }

    #[test]
    fn a_driver_that_refuses_is_left_awake_until_the_next_start_and_said_once() {
        let mut p = asleep();
        assert!(p.refused(true, QUIET_MS));
        assert_eq!((p.name(), p.changes()), ("refused", 0));
        assert_eq!(p.step(false, false, 100_000), None);
        p.join();
        assert!(!p.refused(true, 100_000), "said once");
        assert_eq!(p.step(false, false, 200_000), None, "a join does not ask again");
        p.started();
        assert_eq!(p.step(false, false, 300_000), None);
        assert_eq!(p.step(false, false, 300_000 + QUIET_MS), Some(Mode::Sleep));
        assert!(p.refused(true, 400_000));
    }

    #[test]
    fn a_driver_that_does_not_take_awake_is_told_until_it_does() {
        let mut p = asleep();
        let t = QUIET_MS + 1;
        assert_eq!(p.step(true, false, t), Some(Mode::Awake));
        assert!(p.refused(false, t), "the screen is on and the radio sleeps");
        assert_eq!(p.step(true, false, t + AGAIN_MS - 1), None);
        assert_eq!(p.step(true, false, t + AGAIN_MS), Some(Mode::Awake));
        assert!(!p.refused(false, t + AGAIN_MS), "said once");
        assert_eq!(p.step(false, false, t + 2 * AGAIN_MS), Some(Mode::Awake), "whatever the screen does");
        // taken: no more calls, and no sleep before the next start
        assert!((t + 2 * AGAIN_MS..t + 60_000).step_by(10).all(|now| p.step(false, false, now).is_none()));
        assert_eq!(p.changes(), 2);
        // the time is due before the clock wraps
        let mut p = asleep();
        assert!(p.refused(false, u32::MAX - 10));
        assert_eq!(p.step(false, false, u32::MAX), None);
        assert_eq!(p.step(false, false, AGAIN_MS), Some(Mode::Awake));
        p.refused(false, 0);
        p.started();
        assert_eq!(p.step(false, false, AGAIN_MS), None, "a start sets it awake by itself");
    }

    #[test]
    fn a_screen_that_flickers_cannot_flood_the_driver() {
        let mut p = PowerSave::new();
        let mut at = std::vec::Vec::new();
        // the worst screen for it: on for one look, right after the radio went to sleep
        let mut on = false;
        for now in 0..100_000 {
            if let Some(m) = p.step(on, false, now) {
                at.push((now, m));
            }
            on = at.last() == Some(&(now, Mode::Sleep));
        }
        let sleeps: std::vec::Vec<u32> = at.iter().filter(|c| c.1 == Mode::Sleep).map(|c| c.0).collect();
        assert!(sleeps.len() > 5 && sleeps.windows(2).all(|w| w[1] - w[0] >= QUIET_MS), "{sleeps:?}");
        assert!(at.len() <= 2 * sleeps.len(), "one wake for each sleep: {at:?}");
    }

    #[test]
    fn time_wraps() {
        let mut p = PowerSave::new();
        let t0 = u32::MAX - 100;
        assert_eq!(p.step(false, false, t0), None);
        assert_eq!(p.step(false, false, t0.wrapping_add(QUIET_MS - 1)), None);
        assert_eq!(p.step(false, false, t0.wrapping_add(QUIET_MS)), Some(Mode::Sleep));
    }
}
