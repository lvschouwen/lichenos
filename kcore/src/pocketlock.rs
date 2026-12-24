//! The pocket lock (#863, v2's behaviour with a new screen): when the screen has gone dark for the display timeout, the
//! next hand key wakes it and the badge is locked: no key reaches an app until Esc and Backspace have been held together
//! for `HOLD_MS`. Pure and host-tested: the kernel feeds it hand key edges and the time, and asks it whether an edge
//! goes on. Unlocking never depends on the screen (Home draws a cover, but a badge with no Home still unlocks), and
//! injected keys (the bench, the console) are not its business: the kernel does not feed them.
use crate::backlight::Swallow;

/// Chip key numbers (`keymap`: Esc is 1, Backspace is 8), as `KeyEvent::code` carries them.
pub const ESC: u8 = 0x01;
pub const BACKSPACE: u8 = 0x08;
/// How long both keys are held to unlock.
pub const HOLD_MS: u32 = 1500;

#[derive(Clone, Copy, Debug)]
pub struct PocketLock {
    locked: bool,
    esc: bool,
    backspace: bool,
    /// Since when both are down, while they are.
    both_since: Option<u32>,
    /// A key of the unlocking combo that was down at the unlock: its release is not the app's.
    late_esc: bool,
    late_backspace: bool,
}

impl PocketLock {
    pub const fn new() -> Self {
        PocketLock {
            locked: false,
            esc: false,
            backspace: false,
            both_since: None,
            late_esc: false,
            late_backspace: false,
        }
    }

    pub const fn locked(&self) -> bool {
        self.locked
    }

    /// Opens the lock without the combo (the setting was switched off while it was on).
    pub fn release(&mut self) {
        self.locked = false;
        self.both_since = None;
        (self.late_esc, self.late_backspace) = (self.esc, self.backspace);
    }

    /// Locks now. Keys already down count as down (a held Esc then needs a new press only if it is let go first).
    pub fn engage(&mut self) {
        self.locked = true;
        self.both_since = None;
    }

    /// One hand key edge at `now_ms`: whether it goes on to the apps. While locked nothing does; the combo is tracked.
    pub fn key(&mut self, code: u8, pressed: bool, now_ms: u32) -> bool {
        match code {
            ESC => self.esc = pressed,
            BACKSPACE => self.backspace = pressed,
            _ => {}
        }
        if !self.locked {
            // the release of a combo key that was still down when the lock opened ends here, not in an app
            let late = match code {
                ESC => &mut self.late_esc,
                BACKSPACE => &mut self.late_backspace,
                _ => return true,
            };
            return !(core::mem::take(late) && !pressed);
        }
        self.both_since = if self.esc && self.backspace { self.both_since.or(Some(now_ms)) } else { None };
        false
    }

    /// The clock: true when this call opened the lock (both keys were held for `HOLD_MS`).
    pub fn tick(&mut self, now_ms: u32) -> bool {
        let Some(since) = self.both_since.filter(|_| self.locked) else { return false };
        if now_ms.wrapping_sub(since) < HOLD_MS {
            return false;
        }
        self.locked = false;
        self.both_since = None;
        (self.late_esc, self.late_backspace) = (self.esc, self.backspace);
        true
    }

    /// One key edge, as the kernel sees it: whether the lock engages on it and whether it goes on. `enabled` is the
    /// setting, `woke` that this edge ended a screen the timeout put out, `hand` that a hand pressed it. Switching the
    /// setting off opens a lock that was on. Only a hand wakes into the lock; injected edges neither lock nor are held
    /// back.
    pub fn edge(&mut self, enabled: bool, woke: bool, hand: bool, code: u8, pressed: bool, now_ms: u32) -> Edge {
        if !enabled && self.locked {
            self.release();
        }
        if !hand {
            return Edge { engaged: false, passes: true };
        }
        let engaged = enabled && woke && !self.locked;
        if engaged {
            self.engage();
        }
        Edge { engaged, passes: self.key(code, pressed, now_ms) }
    }

    /// How far the hold has got, 0 to 100 (the cover's bar); 0 when not held.
    pub fn progress(&self, now_ms: u32) -> u8 {
        match self.both_since.filter(|_| self.locked) {
            Some(s) => (now_ms.wrapping_sub(s).min(HOLD_MS) * 100 / HOLD_MS) as u8,
            None => 0,
        }
    }
}

/// What `PocketLock::edge` decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edge {
    pub engaged: bool,
    pub passes: bool,
}

impl Default for PocketLock {
    fn default() -> Self {
        Self::new()
    }
}

/// How far a key edge goes after the screen and the lock have seen it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Goes {
    On,
    /// A release that is held back answers no question of the kernel's, but the input service hears of it: an app that
    /// saw the key go down sees it come up (the key repeats until then, #881), and any other gets nothing.
    ToService,
    Nowhere,
}

/// Whether a swallowed waking press and the lock agree: an edge goes on only if neither drops it.
pub fn goes_on(swallow: &mut Swallow, lock_passes: bool, code: u8, pressed: bool, blind: bool) -> Goes {
    // `drop_edge` first and always: it keeps the press/release pairing of a waking key whatever the lock says
    match (!swallow.drop_edge(code, pressed, blind) && lock_passes, pressed) {
        (true, _) => Goes::On,
        (false, false) => Goes::ToService,
        (false, true) => Goes::Nowhere,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locked() -> PocketLock {
        let mut l = PocketLock::new();
        l.engage();
        l
    }

    #[test]
    fn release_opens_the_lock_without_the_combo_and_keeps_a_held_combo_key_out_of_the_apps() {
        let mut l = locked();
        l.key(ESC, true, 0);
        l.release();
        assert!(!l.locked() && l.key(0x20, true, 0));
        assert!(!l.key(ESC, false, 1), "the Esc that was down is let go without reaching an app");
        assert!(l.key(ESC, true, 2));
    }

    #[test]
    fn edge_locks_only_when_enabled_woken_by_a_hand_and_never_holds_back_injected_keys() {
        let mut l = PocketLock::new();
        // disabled: a waking hand key does not lock
        assert_eq!(l.edge(false, true, true, 0x20, true, 0), Edge { engaged: false, passes: true });
        // an injected waking key does not lock either
        assert_eq!(l.edge(true, true, false, 0x20, true, 0), Edge { engaged: false, passes: true });
        // not woken: an ordinary key
        assert_eq!(l.edge(true, false, true, 0x20, true, 0), Edge { engaged: false, passes: true });
        // enabled, woken by a hand: engages and the waking key is dropped
        assert_eq!(l.edge(true, true, true, 0x20, true, 0), Edge { engaged: true, passes: false });
        assert!(l.locked());
        // locked: hand keys dropped, injected pass, no second engage
        assert_eq!(l.edge(true, false, true, 0x21, true, 1), Edge { engaged: false, passes: false });
        assert_eq!(l.edge(true, false, false, 0x21, true, 1), Edge { engaged: false, passes: true });
        // switched off while locked: opens, and the key passes
        assert_eq!(l.edge(false, false, true, 0x22, true, 2), Edge { engaged: false, passes: true });
        assert!(!l.locked());
    }

    #[test]
    fn an_unlocked_badge_passes_every_key() {
        let mut l = PocketLock::new();
        for code in [ESC, BACKSPACE, 0x20] {
            assert!(l.key(code, true, 0) && l.key(code, false, 1));
        }
        assert!(!l.tick(10_000));
    }

    #[test]
    fn a_locked_badge_drops_every_key_and_other_keys_never_unlock() {
        let mut l = locked();
        for code in [0x20, ESC, BACKSPACE, 0x40] {
            assert!(!l.key(code, true, 0));
            assert!(!l.key(code, false, 1));
        }
        assert!(l.locked() && !l.tick(100_000));
    }

    #[test]
    fn both_keys_held_long_enough_unlock_and_their_release_is_not_an_apps() {
        let mut l = locked();
        assert!(!l.key(ESC, true, 100));
        assert!(!l.key(BACKSPACE, true, 200));
        assert!(!l.tick(200 + HOLD_MS - 1));
        assert_eq!(l.progress(200 + HOLD_MS / 2), 50);
        assert!(l.tick(200 + HOLD_MS), "opened");
        assert!(!l.locked());
        assert!(!l.key(ESC, false, 3000), "the combo's own releases stay out of the apps");
        assert!(!l.key(BACKSPACE, false, 3001));
        assert!(l.key(ESC, true, 3100) && l.key(ESC, false, 3200), "then keys are keys again");
    }

    #[test]
    fn letting_go_early_starts_the_hold_over() {
        let mut l = locked();
        l.key(ESC, true, 0);
        l.key(BACKSPACE, true, 0);
        l.key(BACKSPACE, false, HOLD_MS - 10);
        assert!(!l.tick(HOLD_MS + 500) && l.locked());
        assert_eq!(l.progress(HOLD_MS + 500), 0);
        l.key(BACKSPACE, true, 3000);
        assert!(!l.tick(3000 + HOLD_MS - 1));
        assert!(l.tick(3000 + HOLD_MS));
    }

    #[test]
    fn the_clock_wrapping_does_not_unlock_early() {
        let mut l = locked();
        let t = u32::MAX - 100;
        l.key(ESC, true, t);
        l.key(BACKSPACE, true, t);
        assert!(!l.tick(t.wrapping_add(500)));
        assert!(l.tick(t.wrapping_add(HOLD_MS)));
    }

    #[test]
    fn the_press_that_locks_is_part_of_the_picture() {
        // Esc woke the badge: engage first, then the same edge is fed, so a held Esc counts toward the combo
        let mut l = PocketLock::new();
        l.engage();
        assert!(!l.key(ESC, true, 0));
        l.key(BACKSPACE, true, 100);
        assert!(l.tick(100 + HOLD_MS));
    }

    #[test]
    fn the_waking_press_pairing_survives_the_lock() {
        let mut s = Swallow::new();
        let mut l = PocketLock::new();
        l.engage();
        let up = l.key(0x20, true, 0);
        assert_eq!(goes_on(&mut s, up, 0x20, true, true), Goes::Nowhere, "the waking press");
        let up = l.key(0x20, false, 1);
        assert_eq!(goes_on(&mut s, up, 0x20, false, false), Goes::ToService, "its release");
    }

    #[test]
    fn a_key_held_until_the_screen_is_dark_comes_up_in_the_app_that_saw_it_go_down() {
        use crate::input::{KeyEvent, Origin, Raw};
        use crate::inputsvc::InputSvc;
        use crate::keymap::Badge;
        use lichen_abi::svc::input::{Event, KeyAction, Reply, Request};
        const DOWN_ARROW: u8 = 0x34;
        // without the lock, and with it engaged by this very release
        for lock_passes in [true, false] {
            let mut s: InputSvc<Badge, 1> = InputSvc::new(Badge);
            s.connect(7).unwrap();
            s.request(7, Request::Focus, 0, Some(7)).unwrap();
            let edge = |pressed, t_ms| KeyEvent { code: DOWN_ARROW, pressed, origin: Origin::Hand, t_ms };
            s.feed(Raw::Key(edge(true, 1000)), 1000, Some(7));
            // the release is the edge that wakes the screen
            if goes_on(&mut Swallow::new(), lock_passes, DOWN_ARROW, false, true) != Goes::Nowhere {
                s.feed(Raw::Key(edge(false, 1400)), 1400, Some(7));
            }
            let mut seen = [None; 3];
            for (i, now) in [1500, 1600, 1700].into_iter().enumerate() {
                s.poll(now, Some(7));
                while let Ok(Reply::Next(Some(Event::Key(k)))) = s.request(7, Request::NextEvent, now, Some(7)) {
                    seen[i] = Some(k.action);
                }
            }
            assert_eq!(seen, [Some(KeyAction::Up), None, None]);
        }
    }
}
