//! The backlight settings (#825) as levels for the C6's two PWM channels: the screen and the keyboard. Pure: the
//! kernel feeds it the stored values, key activity and the time, and sends `wanted` to the C6 when it changes. The
//! value formats are in docs/sysdata.md ("Setting values"); a value that is not one of them is the default, so a bad
//! write never leaves a dark screen.

pub const BRIGHTNESS: &str = "display.brightness";
pub const TIMEOUT: &str = "display.timeout";
pub const KEYBOARD: &str = "input.kbd_backlight";
/// The pocket lock (#863, `pocketlock`): `1` locks the badge when a key wakes a screen the timeout put out. Default off.
pub const POCKET_LOCK: &str = "input.pocket_lock";
/// Every key this module reads.
pub const KEYS: [&str; 4] = [BRIGHTNESS, TIMEOUT, KEYBOARD, POCKET_LOCK];

/// The C6 holds a nonzero level to 10..=80 % (`c6/sdio/src/backlight.rs`): below it the boost driver flickers.
pub const SCREEN_MIN: u8 = 10;
pub const SCREEN_MAX: u8 = 80;
/// The keyboard light when it is on (a toggle in Settings).
pub const KEYBOARD_ON: u8 = 40;

/// The screen runs at its lowest level for the last `DIM_MS` of the timeout (at most half of it): the warning that the
/// light is about to go, and the only one a person who looks away gets.
pub const DIM_MS: u32 = 10_000;

const DEFAULT_BRIGHTNESS: u8 = 80;
const DEFAULT_TIMEOUT_S: u16 = 60;

/// What the C6 is to drive, in percent: 0 is off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Levels {
    pub screen: u8,
    pub keyboard: u8,
}

impl Levels {
    pub const OFF: Levels = Levels { screen: 0, keyboard: 0 };
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn number(value: &[u8], max: u16) -> Option<u16> {
    core::str::from_utf8(value).ok()?.trim().parse().ok().filter(|&n| n <= max)
}

#[derive(Clone, Copy, Debug)]
pub struct Backlight {
    brightness: u8,
    timeout_s: u16,
    keyboard: bool,
    pocket_lock: bool,
    /// The last activity, in ms (wrapping).
    active_ms: u32,
    /// The timeout has passed since the last activity. Latched, so the ms counter wrapping cannot light the screen.
    idle: bool,
}

impl Backlight {
    pub const fn new() -> Self {
        Backlight {
            brightness: DEFAULT_BRIGHTNESS,
            timeout_s: DEFAULT_TIMEOUT_S,
            keyboard: false,
            pocket_lock: false,
            active_ms: 0,
            idle: false,
        }
    }

    /// A key was stored with `value` (empty: deleted, so the default again). False for a key that is not ours.
    /// Cold: only the system service (and its boot load) stores.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn set(&mut self, key: &str, value: &[u8]) -> bool {
        match key {
            BRIGHTNESS => self.brightness = number(value, 100).map_or(DEFAULT_BRIGHTNESS, |n| n as u8),
            TIMEOUT => self.timeout_s = number(value, u16::MAX).unwrap_or(DEFAULT_TIMEOUT_S),
            KEYBOARD => self.keyboard = number(value, 1) == Some(1),
            POCKET_LOCK => self.pocket_lock = number(value, 1) == Some(1),
            _ => return false,
        }
        true
    }

    /// Whether the pocket lock is switched on.
    pub const fn pocket_lock(&self) -> bool {
        self.pocket_lock
    }

    /// A key press, or a setting changed. True when the screen was off for the timeout, so the glue can keep the
    /// waking press from acting on a screen nobody saw.
    pub fn activity(&mut self, now_ms: u32) -> bool {
        self.active_ms = now_ms;
        core::mem::replace(&mut self.idle, false)
    }

    /// A setting changed: restarts the timeout, but never wakes a screen the timeout put out. Only a key wakes it, so
    /// the pocket lock sees the press (#863: a remote settings write used to light the screen and skip the lock).
    pub fn touch(&mut self, now_ms: u32) {
        if !self.idle {
            self.active_ms = now_ms;
        }
    }

    /// The levels at `now_ms`. Both go off after the timeout without activity (0: never).
    pub fn wanted(&mut self, now_ms: u32) -> Levels {
        let limit = self.timeout_s as u32 * 1000;
        if limit != 0 && now_ms.wrapping_sub(self.active_ms) >= limit {
            self.idle = true;
        }
        if self.idle && limit != 0 {
            return Levels::OFF;
        }
        let span = (SCREEN_MAX - SCREEN_MIN) as u32;
        let dimming = limit != 0 && now_ms.wrapping_sub(self.active_ms) >= limit - DIM_MS.min(limit / 2);
        Levels {
            screen: if dimming { SCREEN_MIN } else { SCREEN_MIN + (self.brightness as u32 * span / 100) as u8 },
            keyboard: if self.keyboard { KEYBOARD_ON } else { 0 },
        }
    }
}

/// The levels on their way to the C6: what was asked of it, and what it said it drives.
#[derive(Clone, Copy, Debug, Default)]
pub struct Delivery {
    asked: Option<Levels>,
    applied: Option<Levels>,
}

impl Delivery {
    pub const fn new() -> Self {
        Delivery { asked: None, applied: None }
    }
    /// The request to make now, when `want` is not what was last asked.
    pub fn due(&self, want: Levels) -> Option<Levels> {
        (self.asked != Some(want)).then_some(want)
    }
    /// The request for `levels` is on its way.
    pub fn asked(&mut self, levels: Levels) {
        self.asked = Some(levels);
    }
    /// The C6 answered with what its PWM shows.
    pub fn replied(&mut self, levels: Levels) {
        self.applied = Some(levels);
    }
    /// The link went down: the C6 may have restarted at its own levels, so ask again once it is back.
    pub fn lost(&mut self) {
        *self = Delivery::new();
    }
    /// The screen is known to be off: a key pressed now was pressed blind.
    pub fn dark(&self) -> bool {
        self.applied.is_some_and(|l| l.screen == 0)
    }
}

/// The press that woke a dark screen is dropped, and its release with it, so no app sees half a key.
#[derive(Clone, Copy, Debug, Default)]
pub struct Swallow(Option<u8>);

impl Swallow {
    pub const fn new() -> Self {
        Swallow(None)
    }
    /// Whether to drop this edge of key `code`: `blind` is true for an edge that woke a screen that was off (only one
    /// can: it ends the dark).
    pub fn drop_edge(&mut self, code: u8, pressed: bool, blind: bool) -> bool {
        if pressed && blind {
            self.0 = Some(code);
            return true;
        }
        if !pressed && self.0 == Some(code) {
            self.0 = None;
            return true;
        }
        blind
    }
}

impl Default for Backlight {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels(screen: u8, keyboard: u8) -> Levels {
        Levels { screen, keyboard }
    }

    #[test]
    fn a_swallowed_press_takes_its_release_with_it() {
        let mut s = Swallow::new();
        assert!(s.drop_edge(7, true, true), "the waking press");
        assert!(!s.drop_edge(9, true, false), "the next key");
        assert!(s.drop_edge(7, false, false), "its release");
        assert!(!s.drop_edge(7, true, false));
        assert!(!s.drop_edge(7, false, false));
    }

    #[test]
    fn brightness_spans_the_c6s_range_and_never_goes_dark() {
        let mut b = Backlight::new();
        assert_eq!(b.wanted(0), levels(66, 0), "the default, 80 %");
        for (stored, screen) in [(&b"0"[..], 10), (b"50", 45), (b"100", 80), (b" 70 ", 59)] {
            assert!(b.set(BRIGHTNESS, stored));
            assert_eq!(b.wanted(0).screen, screen);
        }
        for bad in [&b"101"[..], b"-1", b"junk", b"", b"\xff"] {
            b.set(BRIGHTNESS, b"0");
            b.set(BRIGHTNESS, bad);
            assert_eq!(b.wanted(0).screen, 66, "{bad:?} is the default");
        }
    }

    #[test]
    fn the_keyboard_light_is_on_only_for_1() {
        let mut b = Backlight::new();
        b.set(KEYBOARD, b"1");
        assert_eq!(b.wanted(0).keyboard, KEYBOARD_ON);
        for off in [&b"0"[..], b"2", b"on", b""] {
            b.set(KEYBOARD, off);
            assert_eq!(b.wanted(0).keyboard, 0, "{off:?}");
        }
    }

    #[test]
    fn both_go_off_after_the_timeout_and_a_key_brings_them_back() {
        let mut b = Backlight::new();
        b.set(KEYBOARD, b"1");
        b.set(TIMEOUT, b"15");
        assert!(!b.activity(1000));
        assert_eq!(b.wanted(8_499), levels(66, KEYBOARD_ON));
        assert_eq!(b.wanted(8_500), levels(SCREEN_MIN, KEYBOARD_ON), "the dim stage: half of a 15 s timeout");
        assert_eq!(b.wanted(15_999), levels(SCREEN_MIN, KEYBOARD_ON));
        assert_eq!(b.wanted(16_000), Levels::OFF);
        assert!(b.activity(20_000), "the waking press is told apart");
        assert_eq!(b.wanted(20_000), levels(66, KEYBOARD_ON));
        assert!(!b.activity(20_001), "the next one is a plain press");
    }

    #[test]
    fn the_dim_stage_is_at_most_half_the_timeout_and_a_key_ends_it() {
        let mut b = Backlight::new();
        b.set(TIMEOUT, b"15");
        b.activity(0);
        assert_eq!(b.wanted(7_500).screen, SCREEN_MIN, "7.5 s of a 15 s timeout");
        assert!(!b.activity(7_501), "a press while dim is a plain press: the screen was seen");
        assert_eq!(b.wanted(7_501).screen, 66);
        b.set(TIMEOUT, b"0");
        assert_eq!(b.wanted(u32::MAX).screen, 66, "never does not dim");
    }

    #[test]
    fn never_stays_on_and_the_clock_wrapping_does_not_light_a_dark_screen() {
        let mut b = Backlight::new();
        b.set(TIMEOUT, b"0");
        assert_eq!(b.wanted(u32::MAX).screen, 66);
        b.set(TIMEOUT, b"15");
        b.activity(0);
        assert_eq!(b.wanted(15_000), Levels::OFF);
        // 49.7 days later the difference to the last activity is small again
        assert_eq!(b.wanted(10), Levels::OFF);
    }

    #[test]
    fn a_level_is_asked_once_and_again_after_the_link_was_lost() {
        let mut d = Delivery::new();
        let on = levels(45, 0);
        assert_eq!(d.due(on), Some(on));
        d.asked(on);
        assert_eq!(d.due(on), None, "waiting for the answer is not asking again");
        assert!(!d.dark(), "nothing answered yet");
        d.replied(on);
        assert_eq!(d.due(Levels::OFF), Some(Levels::OFF));
        d.asked(Levels::OFF);
        assert!(!d.dark(), "asked is not done");
        d.replied(Levels::OFF);
        assert!(d.dark());
        d.lost();
        assert!(!d.dark());
        assert_eq!(d.due(Levels::OFF), Some(Levels::OFF));
    }

    #[test]
    fn a_settings_change_restarts_the_timeout_but_never_wakes_a_dark_screen() {
        let mut b = Backlight::new();
        b.set(TIMEOUT, b"15");
        b.activity(0);
        b.touch(10_000);
        assert_eq!(b.wanted(24_999).screen, SCREEN_MIN, "dim by then, the timeout restarted at 10 s");
        assert_eq!(b.wanted(25_000), Levels::OFF);
        b.touch(26_000);
        assert_eq!(b.wanted(26_001), Levels::OFF, "still dark: a change is not a key");
        assert!(b.activity(27_000), "the next key is the waking press");
    }

    #[test]
    fn the_pocket_lock_is_off_until_stored_as_1() {
        let mut b = Backlight::new();
        assert!(!b.pocket_lock(), "off by default");
        assert!(b.set(POCKET_LOCK, b"1") && b.pocket_lock());
        for off in [&b"0"[..], b"2", b"on", b""] {
            b.set(POCKET_LOCK, b"1");
            b.set(POCKET_LOCK, off);
            assert!(!b.pocket_lock(), "{off:?}");
        }
    }

    #[test]
    fn other_keys_are_not_ours() {
        let mut b = Backlight::new();
        assert!(!b.set("audio.volume", b"10"));
        assert!(!b.set("display.brightness.x", b"10"));
        assert!(KEYS.iter().all(|k| b.set(k, b"1")));
    }
}
