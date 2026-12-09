//! Backlight levels: the percent <-> PWM duty maths, with the v2 rule (the screen's boost driver flickers below 10 %
//! and more than 80 % only draws current): 0 is off, anything else is held to 10..=80 %. Pure; the kernel's `backlight.rs`
//! writes the LEDC with these duties and reads the duty register back, so a reply states what the hardware shows.

/// The LEDC timer's resolution (25 kHz from the 40 MHz crystal).
pub const BITS: u32 = 8;
pub const MIN: u8 = 10;
pub const MAX: u8 = 80;

/// The percent that is actually driven for a request: 0 stays 0, the rest is held to `MIN..=MAX`.
pub const fn held(percent: u8) -> u8 {
    if percent == 0 {
        0
    } else if percent < MIN {
        MIN
    } else if percent > MAX {
        MAX
    } else {
        percent
    }
}

/// The PWM duty for a request (rounded down, as v2 did).
pub const fn duty(percent: u8) -> u32 {
    (1u32 << BITS).saturating_mul(held(percent) as u32) / 100
}

/// The percent a duty stands for, rounded to nearest; a duty at or above full scale reads 100.
pub const fn percent(duty: u32) -> u8 {
    let full = 1u32 << BITS;
    if duty >= full {
        return 100;
    }
    // duty < 256, so the quotient is below 100
    (duty.saturating_mul(100).saturating_add(full / 2) / full) as u8
}

/// The LEDC gamma (fade) RAM word for one range: direction bit 0, cycle [10:1], scale [20:11], step [30:21].
pub const fn gamma_word(dir: u32, cycle: u32, scale: u32, step: u32) -> u32 {
    (dir & 1) | ((cycle & 0x3FF) << 1) | ((scale & 0x3FF) << 11) | ((step & 0x3FF) << 21)
}

/// A plain duty write, not a fade (IDF `ledc_duty_config` with its no-fade arguments): range 0 steps up by 1 every cycle
/// with scale 0, and exactly one range is in use. Without it the RAM holds whatever it powered up with and a duty write
/// can start a random fade.
pub const PLAIN_RANGE0: u32 = gamma_word(1, 1, 0, 1);
pub const GAMMA_RANGES: u32 = 16;
pub const GAMMA_ENTRIES_IN_USE: u32 = 1;

/// The gamma RAM writes of one channel, in order: `(range, word)` pairs, range 0 plain, the left-off ranges zeroed.
pub fn gamma_sequence() -> impl Iterator<Item = (u32, u32)> {
    (0..GAMMA_RANGES).map(|r| (r, if r == 0 { PLAIN_RANGE0 } else { 0 }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_is_off_and_the_rest_is_held_to_10_80() {
        assert_eq!(
            (held(0), held(1), held(9), held(10), held(50), held(80), held(81), held(100)),
            (0, 10, 10, 10, 50, 80, 80, 80)
        );
        assert_eq!((duty(0), duty(5), duty(50), duty(100)), (0, 25, 128, 204));
    }

    #[test]
    fn the_gamma_ram_is_one_plain_range_and_the_rest_cleared() {
        // dir 1, cycle 1 at bit 1, scale 0, step 1 at bit 21
        assert_eq!(PLAIN_RANGE0, 0x0020_0003);
        let seq: std::vec::Vec<(u32, u32)> = gamma_sequence().collect();
        assert_eq!(seq.len(), 16);
        assert_eq!(seq[0], (0, 0x0020_0003));
        assert!(seq[1..].iter().all(|&(r, w)| r >= 1 && w == 0), "left-off ranges are zeroed");
        assert_eq!(GAMMA_ENTRIES_IN_USE, 1);
    }

    #[test]
    fn every_driven_level_reads_back_as_itself() {
        for p in 0..=100u8 {
            assert_eq!(percent(duty(p)), held(p), "request {p}");
        }
        assert_eq!(percent(256), 100);
        assert_eq!(percent(u32::MAX), 100);
    }
}
