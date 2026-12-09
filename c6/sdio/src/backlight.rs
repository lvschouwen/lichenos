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
    fn every_driven_level_reads_back_as_itself() {
        for p in 0..=100u8 {
            assert_eq!(percent(duty(p)), held(p), "request {p}");
        }
        assert_eq!(percent(256), 100);
        assert_eq!(percent(u32::MAX), 100);
    }
}
