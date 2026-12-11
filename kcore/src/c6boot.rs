//! How prod boot starts the C6 (#818): the level-only release is right only when the whole chip just powered on, so
//! the C6 is still in reset or booting its own flash. After any other P4 reset the C6 may be in ROM download mode or
//! stuck (a bench step), and only an EN pulse brings it back to its own flash (backlight PWM and the TCA8418 depend
//! on it). Never waits on the C6. (Only a trial pair's GOOD depends on the C6, through the manager's verdict: `c6gate`.)

/// `soc/reset_reasons.h`: the chip power-on reset (ROM `rtc_get_reset_reason`).
pub const RESET_CHIP_POWER_ON: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    /// Level-only: the C6 is not running yet.
    Release,
    /// EN pulse with the strap high: the C6 may be running or stuck.
    Pulse,
}

/// Anything but a certain power-on (a read of 0 included) pulses: a needless pulse costs ~100 ms, a missed one a
/// dark screen.
pub fn start(p4_reset_reason: u32) -> Start {
    match p4_reset_reason {
        RESET_CHIP_POWER_ON => Start::Release,
        _ => Start::Pulse,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_on_releases_level_only() {
        assert_eq!(start(1), Start::Release);
    }
    #[test]
    fn every_other_reset_pulses() {
        // 3 software, 9 RWDT, 0 unreadable, 5 deep sleep, a load-ram after a download-mode C6.
        for r in [0, 3, 5, 7, 8, 9, 0xC, 0xFFFF_FFFF] {
            assert_eq!(start(r), Start::Pulse, "reason {r}");
        }
    }
}
