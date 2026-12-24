//! The backlight settings (#825) as levels for the C6's two PWM channels: the screen and the keyboard. Pure: the
//! kernel feeds it the stored values, key activity and the time, and sends `wanted` to the C6 when it changes. The
//! value formats are in docs/sysdata.md ("Setting values"); a value that is not one of them is the default, so a bad
//! write never leaves a dark screen.

pub const BRIGHTNESS: &str = "display.brightness";
pub const TIMEOUT: &str = "display.timeout";
pub const KEYBOARD: &str = "input.kbd_backlight";
/// The pocket lock (#863, `pocketlock`): `1` locks the badge when a key wakes a screen the timeout put out. Default off.
pub const POCKET_LOCK: &str = "input.pocket_lock";
/// The clock screensaver (#948): a clock on an idle screen. On unless `0`.
pub const SCREENSAVER: &str = "display.screensaver";
/// Every key this module reads.
pub const KEYS: [&str; 5] = [BRIGHTNESS, TIMEOUT, KEYBOARD, POCKET_LOCK, SCREENSAVER];

/// The C6 holds a nonzero level to 10..=80 % (`c6/sdio/src/backlight.rs`): below it the boost driver flickers.
pub const SCREEN_MIN: u8 = 10;
pub const SCREEN_MAX: u8 = 80;
/// The keyboard light when it is on (a toggle in Settings).
pub const KEYBOARD_ON: u8 = 40;

/// The screen runs at its lowest level for the last `DIM_MS` of the timeout (at most half of it): the warning that the
/// light is about to go, and the only one a person who looks away gets.
pub const DIM_MS: u32 = 10_000;

// When the clock comes on: after half of the screen-off timeout without a key, but
/// never before this,
pub const SAVER_MIN_IDLE_MS: u32 = 30_000;
/// not at all when less than this would be left of it before the screen goes off (today's dim tail stays),
pub const SAVER_MIN_SHOW_MS: u32 = 10_000;
/// and with a timeout of "never" after this long, to stay.
pub const SAVER_NEVER_MS: u32 = 300_000;

/// A screen that changes at least `BUSY_FLIPS` times in a window of `BUSY_WINDOW_MS` is busy (a game, a video): that
/// counts as use for the clock, which never covers it. A change is one flip (#876), so this is two and a half changes a
/// second: a screen that updates once or twice a second stays below it. The window ends with a step of the serve pass, so
/// it runs a little longer, and it may begin just before a change: two a second make nine at most, three at least eleven.
pub const BUSY_WINDOW_MS: u32 = 4_000;
pub const BUSY_FLIPS: u32 = 10;

/// How long without use until the clock comes on, for a timeout of `limit_ms` (0: never). None: the timeout is too
/// short for a clock.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn saver_after(limit_ms: u32) -> Option<u32> {
    if limit_ms == 0 {
        return Some(SAVER_NEVER_MS);
    }
    let after = (limit_ms / 2).max(SAVER_MIN_IDLE_MS);
    (limit_ms >= after + SAVER_MIN_SHOW_MS).then_some(after)
}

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
    screensaver: bool,
    /// The clock is on the screen: from the idle time until a key, or the setting goes off.
    saving: bool,
    /// The last time the screen was found busy, and the frame count at the start of the window being measured.
    busy_ms: u32,
    window_ms: u32,
    window_frames: u32,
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
            screensaver: true,
            saving: false,
            busy_ms: 0,
            window_ms: 0,
            window_frames: 0,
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
            SCREENSAVER => {
                self.screensaver = number(value, 1) != Some(0);
                self.saving &= self.screensaver;
            }
            _ => return false,
        }
        true
    }

    /// Whether the pocket lock is switched on.
    pub const fn pocket_lock(&self) -> bool {
        self.pocket_lock
    }

    /// The clock's turn: `frames` counts the frames the screen has shown (wrapping), `locked` is the pocket lock, under
    /// which it never comes on. True when it came on just now.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn saver_step(&mut self, now_ms: u32, locked: bool, frames: u32) -> bool {
        if now_ms.wrapping_sub(self.window_ms) >= BUSY_WINDOW_MS {
            if frames.wrapping_sub(self.window_frames) >= BUSY_FLIPS {
                self.busy_ms = now_ms;
            }
            (self.window_ms, self.window_frames) = (now_ms, frames);
        }
        if !self.screensaver || self.saving || self.idle || locked {
            return false;
        }
        let limit = self.timeout_s as u32 * 1000;
        let Some(after) = saver_after(limit) else { return false };
        let idle = now_ms.wrapping_sub(self.active_ms);
        let quiet = idle.min(now_ms.wrapping_sub(self.busy_ms));
        // `idle - quiet + after`: how long after the last key the clock's time came, however late this is asked
        self.saving =
            quiet >= after && (limit == 0 || (idle < limit && idle - quiet + after <= limit - SAVER_MIN_SHOW_MS));
        self.saving
    }

    /// Whether the clock is on the screen.
    pub const fn saving(&self) -> bool {
        self.saving
    }

    /// A key was pressed: ends the clock. True when it was on, so the press is the clock's and goes no further.
    pub fn dismiss(&mut self) -> bool {
        core::mem::replace(&mut self.saving, false)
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
            screen: if dimming || self.saving {
                SCREEN_MIN
            } else {
                SCREEN_MIN + (self.brightness as u32 * span / 100) as u8
            },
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

    fn saver(timeout: &[u8]) -> Backlight {
        let mut b = Backlight::new();
        b.set(TIMEOUT, timeout);
        b.set(SCREENSAVER, b"1");
        b.activity(0);
        b
    }

    /// When the clock comes on with no key and a quiet screen, asked every `step` ms up to ten minutes.
    fn comes_on(timeout: &[u8], step: u32) -> Option<u32> {
        let mut b = saver(timeout);
        (1..=600_000 / step).map(|i| i * step).find(|&t| {
            b.wanted(t);
            b.saver_step(t, false, 0)
        })
    }

    #[test]
    fn the_clock_comes_at_half_the_timeout_but_never_before_30_s_and_not_without_10_s_to_show() {
        for short in [&b"15"[..], b"30", b"39"] {
            assert_eq!(comes_on(short, 1), None, "{short:?}: the dim tail, as without the clock");
        }
        assert_eq!(comes_on(b"40", 1), Some(30_000), "the shortest timeout with room for it");
        assert_eq!(comes_on(b"60", 1), Some(30_000));
        assert_eq!(comes_on(b"61", 1), Some(30_500));
        assert_eq!(comes_on(b"120", 1), Some(60_000));
        assert_eq!(comes_on(b"0", 1), Some(300_000), "never: after 5 min");
        // asked only now and then, as the kernel does, it is late by less than a window and never skipped for it
        assert_eq!(comes_on(b"40", BUSY_WINDOW_MS - 1), Some(31_992));
    }

    #[test]
    fn the_clock_stays_at_the_dim_level_until_the_screen_goes_off() {
        let mut b = saver(b"60");
        assert!(b.saver_step(30_000, false, 0), "came on");
        assert!(!b.saver_step(30_001, false, 0), "reported once");
        assert!(b.saving());
        assert_eq!(b.wanted(30_000).screen, SCREEN_MIN);
        assert_eq!(b.wanted(59_999).screen, SCREEN_MIN);
        assert_eq!(b.wanted(60_000), Levels::OFF, "the screen-off timeout still follows");
        assert!(b.dismiss(), "the waking key ends the clock");
        assert!(b.activity(61_000));
        assert_eq!(b.wanted(61_000).screen, 66);
    }

    #[test]
    fn the_screensaver_is_on_until_stored_as_0() {
        let mut b = Backlight::new();
        b.activity(0);
        assert!(b.saver_step(30_000, false, 0), "default on, default timeout 60 s");
        for on in [&b"1"[..], b"", b"junk"] {
            let mut b = saver(b"60");
            b.set(SCREENSAVER, on);
            assert!(b.saver_step(30_000, false, 0), "{on:?}");
        }
    }

    #[test]
    fn a_key_ends_the_clock_and_is_told_apart_and_the_idle_time_starts_over() {
        let mut b = saver(b"60");
        assert!(b.saver_step(30_000, false, 0));
        assert!(b.dismiss());
        assert!(!b.activity(31_000), "dim is not dark: no pocket lock");
        assert!(!b.dismiss(), "the next key is a plain key");
        assert_eq!(b.wanted(31_000).screen, 66);
        assert!(!b.saver_step(60_999, false, 0));
        assert!(b.saver_step(61_000, false, 0));
    }

    #[test]
    fn with_the_setting_off_or_the_badge_locked_there_is_no_clock() {
        let mut b = saver(b"60");
        assert!(!b.saver_step(45_000, true, 0), "locked");
        b.set(SCREENSAVER, b"0");
        assert!(!b.saver_step(45_000, false, 0));
        assert_eq!(b.wanted(45_000).screen, 66, "as before: dim only for the last 10 s");
        b.set(SCREENSAVER, b"1");
        assert!(b.saver_step(45_000, false, 0));
        b.set(SCREENSAVER, b"0");
        assert!(!b.saving(), "switched off while on");
    }

    #[test]
    fn with_never_the_clock_stays() {
        let mut b = saver(b"0");
        assert!(b.saver_step(300_000, false, 0));
        assert_eq!(b.wanted(u32::MAX).screen, SCREEN_MIN);
    }

    #[test]
    fn a_screen_that_keeps_changing_is_left_alone_and_one_that_ticks_is_not() {
        let mut video = saver(b"60");
        let mut lively = saver(b"60");
        let mut ticking = [saver(b"60"), saver(b"60")];
        for i in 1..=59u32 {
            let t = i * 1000;
            assert!(!video.saver_step(t, false, i * 30), "30 frames a second at {t} ms");
            assert!(!lively.saver_step(t, false, i * 3), "three changes a second at {t} ms");
            for (b, n) in ticking.iter_mut().zip([1, 2]) {
                b.saver_step(t, false, i * n);
            }
        }
        assert!(ticking.iter().all(Backlight::saving), "an update once or twice a second is not use");
        // the video stops after 25 s of a 60 s timeout: too little would be left of the clock, so it stays away
        let mut late = saver(b"60");
        for i in 1..=59u32 {
            assert!(!late.saver_step(i * 1000, false, i.min(25) * 30), "{i} s");
        }
        // with never, it comes 5 min after the video stopped
        let mut paused = saver(b"0");
        for i in 1..=399u32 {
            assert!(!paused.saver_step(i * 1000, false, i.min(100) * 30), "{i} s");
        }
        assert!(paused.saver_step(402_000, false, 3000));
    }

    #[test]
    fn a_screen_that_changes_twice_a_second_gets_its_clock_whatever_the_phase() {
        // the kernel steps every 20 ms, late by up to a step; and a pass that came late once (review 305)
        for every in [20, 27, 2010, 4010] {
            for phase in (0..500).step_by(10) {
                let mut twice = saver(b"60");
                let mut thrice = saver(b"60");
                for t in (every..50_000).step_by(every as usize) {
                    twice.saver_step(t, false, (t + phase) / 500);
                    thrice.saver_step(t, false, (t + phase) / 333);
                }
                assert!(twice.saving(), "two a second, a step every {every} ms, phase {phase}");
                assert!(!thrice.saving(), "three a second are use, a step every {every} ms, phase {phase}");
            }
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
