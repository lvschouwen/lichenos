//! The status LED (#949): what the blue LED does at a moment, from what there is to say. Pure: the kernel feeds it the
//! setting, the unread and update state and the time, and drives the pin. An update being written blinks fast; unread
//! notices give a short pulse every few seconds; otherwise it is dark.

/// The setting (public): `0` keeps the LED dark. Anything else, unset too, is on.
pub const KEY: &str = "display.status_led";
/// The unread pulse: `PULSE_MS` lit every `PULSE_EVERY_MS`.
pub const PULSE_MS: u32 = 60;
pub const PULSE_EVERY_MS: u32 = 3_000;
/// Half a period of the update blink (5 Hz).
pub const BLINK_MS: u32 = 100;

#[derive(Clone, Copy, Debug, Default)]
pub struct Led {
    off: bool,
}

impl Led {
    pub const fn new() -> Self {
        Led { off: false }
    }

    /// A key was stored with `value` (empty: deleted). False for a key that is not the LED's.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn set(&mut self, key: &str, value: &[u8]) -> bool {
        if key != KEY {
            return false;
        }
        self.off = value.trim_ascii() == b"0";
        true
    }

    /// Whether the LED is lit at `now_ms`. `down`: the badge is on its way to power-off or a restart.
    pub const fn lit(&self, unread: bool, updating: bool, down: bool, now_ms: u32) -> bool {
        if self.off || down {
            false
        } else if updating {
            (now_ms / BLINK_MS).is_multiple_of(2)
        } else {
            unread && now_ms % PULSE_EVERY_MS < PULSE_MS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit_ms(l: &Led, unread: bool, updating: bool, down: bool) -> u32 {
        (0..PULSE_EVERY_MS).filter(|&t| l.lit(unread, updating, down, t)).count() as u32
    }

    #[test]
    fn dark_with_nothing_to_say() {
        assert_eq!(lit_ms(&Led::new(), false, false, false), 0);
    }

    #[test]
    fn unread_gives_a_short_pulse_every_few_seconds() {
        let l = Led::new();
        assert!(l.lit(true, false, false, 0) && !l.lit(true, false, false, PULSE_MS));
        assert!(l.lit(true, false, false, PULSE_EVERY_MS));
        assert_eq!(lit_ms(&l, true, false, false), PULSE_MS);
    }

    #[test]
    fn an_update_blinks_fast_and_wins_over_unread() {
        let l = Led::new();
        assert!(l.lit(true, true, false, 0) && !l.lit(true, true, false, BLINK_MS));
        assert!(l.lit(false, true, false, 2 * BLINK_MS));
        assert_eq!(lit_ms(&l, true, true, false), PULSE_EVERY_MS / 2);
    }

    #[test]
    fn the_setting_at_0_and_power_off_keep_it_dark() {
        let mut l = Led::new();
        assert!(l.set(KEY, b"0"));
        assert_eq!(lit_ms(&l, true, true, false), 0);
        for on in [&b"1"[..], b"", b"junk"] {
            l.set(KEY, on);
            assert!(l.lit(true, false, false, 0), "{on:?}");
        }
        assert_eq!(lit_ms(&l, true, true, true), 0, "going down");
        assert!(!l.set("display.brightness", b"0"));
    }
}
