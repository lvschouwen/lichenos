//! The backlight settings' consumer (#825) and the status LED (#949): `kcore::backlight` fed by the stored values at boot, by every SET and by
//! key activity. The PWM is the C6's (its GPIO15 and GPIO10), reached over the C6 link (`c6::prodlink`); this module
//! owns what the levels should be and logs each change.
use super::system;
use crate::global::Global;
use crate::kprintln;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use lichen_kcore::backlight::{Backlight, Levels, Swallow};
use lichen_kcore::input::KeyEvent;
use lichen_kcore::led::Led;
use lichen_kcore::pocketlock::{goes_on, PocketLock};

/// The status LED (#949) on the badge: GPIO51, lit high.
const LED_PIN: u32 = 51;
/// How often the cold half runs (the clock screensaver and the status LED): often enough for the LED's 60 ms pulse.
const STEP_MS: u32 = 20;
static STEP_AT: AtomicU32 = AtomicU32::new(0);
/// Some process holds a notice (`systemsvc`).
static UNREAD: AtomicBool = AtomicBool::new(false);

struct Light {
    model: Backlight,
    /// The stored values were read (once; an image without the cold code keeps the defaults).
    loaded: bool,
    last: Option<Levels>,
    swallow: Swallow,
    /// The pocket lock (#863): engaged by the hand key that wakes a screen the timeout put out.
    lock: PocketLock,
    led: Led,
}

static LIGHT: Global<Light> = Global::new(Light {
    model: Backlight::new(),
    loaded: false,
    last: None,
    swallow: Swallow::new(),
    lock: PocketLock::new(),
    led: Led::new(),
});

fn now_ms() -> u32 {
    (crate::timebase::now_us() / 1000) as u32
}

/// Core 0 only; each borrow ends with `f`.
fn with<T>(f: impl FnOnce(&mut Light) -> T) -> T {
    // SAFETY: core 0's serve pass is the only caller (the system service's SET, the input drain and `poll` all run
    // there, outside any trap), and no `f` calls back into this module.
    f(unsafe { LIGHT.get() })
}

/// A settings key now holds `value`. A change restarts the screen timeout but never wakes a dark screen (`touch`): only a
/// key does, so the pocket lock sees it. Cold, as its callers are.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn changed(key: &str, value: &[u8]) {
    with(|l| {
        if l.model.set(key, value) {
            l.model.touch(now_ms());
        }
        l.led.set(key, value);
    });
}

/// A key went down or up. False for an edge to drop: its press woke a screen that was off, so it was pressed blind.
pub(super) fn activity(now_ms: u32, key: &KeyEvent) -> bool {
    with(|l| {
        // the key that ends the clock screensaver (#948) does nothing else
        let dismissed = key.pressed && l.model.dismiss();
        if dismissed {
            // a raise still waiting would reach Home with the clock already gone and look like hold-Esc
            super::dispsvc::cancel_saver_raise();
        }
        let woke = l.model.activity(now_ms);
        let blind = dismissed || (woke && screen_dark());
        // Only a hand wakes into the lock: the bench's injected keys (#844) neither lock nor are held back by it.
        let e = l.lock.edge(l.model.pocket_lock(), woke, key.origin.is_hand(), key.code, key.pressed, now_ms);
        if e.engaged {
            kprintln!("kernel: pocket lock on: hold Esc and Backspace to unlock");
            // Home draws the cover: the same system raise as hold-Esc
            super::dispsvc::request_reclaim();
        }
        let lock_passes = e.passes;
        goes_on(&mut l.swallow, lock_passes, key.code, key.pressed, blind)
    })
}

/// Whether the pocket lock is on and how far the unlocking hold has got, for LOCK_STATE.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn lock_state() -> (bool, u8) {
    with(|l| (l.lock.locked(), l.lock.progress(now_ms())))
}

/// Whether the clock screensaver is on, for SCREEN_STATE. Also true once after a key ended it before Home, already
/// raised for it, had asked (only the shell uses that up): Home then knows why it was raised and hands the screen back.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn saving(shell: bool) -> bool {
    let unseen = super::dispsvc::take_unseen_saver_raise(shell);
    with(|l| l.model.saving()) || unseen
}

/// Whether a banner may show (#953): no lock cover, no clock, and the screen is lit. Asking uses nothing up.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn uncovered() -> bool {
    !screen_dark() && with(|l| !l.lock.locked() && !l.model.saving())
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn unread(any: bool) {
    UNREAD.store(any, Relaxed);
}

/// Dark now, whatever there is to say: the badge is going to sleep.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn led_off() {
    crate::platform::hw::gpio::output(LED_PIN, false);
}

/// The resident half of the screensaver and the LED: only the deadline.
fn step_extras() {
    let now = now_ms();
    if now.wrapping_sub(STEP_AT.load(Relaxed)) >= STEP_MS {
        STEP_AT.store(now, Relaxed);
        // nothing before the cold code is installed
        let _ = extras_cold();
    }
}

crate::kcold_fn!(20, __kcold_entry_20, extras_cold() -> () { cold::step() });

/// The clock screensaver (#948) and the status LED (#949): the decisions, the pin and the log lines.
mod cold {
    use super::{AtomicBool, Relaxed};
    use crate::kprintln;

    /// The clock was on at the last step, and the level last written to the LED. It starts "lit" so the first step
    /// writes the pin low: it floats until something drives it.
    static SHOWN: AtomicBool = AtomicBool::new(false);
    static LED_LIT: AtomicBool = AtomicBool::new(true);

    pub(super) fn step() {
        screensaver();
        status_led();
    }

    /// When the clock comes on, Home is raised and draws it, the same way as for the pocket lock.
    fn screensaver() {
        let frames = super::super::dispsvc::frames_shown();
        let (on, saving) = super::with(|l| {
            let on = l.model.saver_step(super::now_ms(), l.lock.locked(), frames);
            (on, l.model.saving())
        });
        if on {
            kprintln!("kernel: screensaver on");
            super::super::dispsvc::request_saver_raise();
        }
        if SHOWN.swap(saving, Relaxed) && !saving {
            kprintln!("kernel: screensaver off");
        }
    }

    /// The pin is written only when its level changes.
    fn status_led() {
        #[cfg(feature = "c6-mgr")]
        let updating = crate::p4up::writing() || crate::c6::writing();
        #[cfg(not(feature = "c6-mgr"))]
        let updating = false;
        let down = super::super::poweroff::book().booked().is_some();
        let unread = super::UNREAD.load(Relaxed);
        let lit = super::with(|l| l.led.lit(unread, updating, down, super::now_ms()));
        if LED_LIT.swap(lit, Relaxed) != lit {
            crate::platform::hw::gpio::output(super::LED_PIN, lit);
        }
    }
}

#[cfg(feature = "c6-link")]
fn screen_dark() -> bool {
    crate::c6::prodlink::screen_dark()
}
#[cfg(not(feature = "c6-link"))]
fn screen_dark() -> bool {
    false
}

pub(super) fn poll() {
    if with(|l| {
        if !l.model.pocket_lock() {
            l.lock.release();
        }
        l.lock.tick(now_ms())
    }) {
        kprintln!("kernel: pocket lock off");
    }
    if !with(|l| l.loaded) {
        // Outside `with`: the load calls `changed`.
        system::apply_stored();
        with(|l| l.loaded = true);
    }
    step_extras();
    let want = with(|l| {
        let want = l.model.wanted(now_ms());
        if l.last != Some(want) {
            l.last = Some(want);
            kprintln!("kernel: backlight: screen={} keyboard={}", want.screen, want.keyboard);
        }
        want
    });
    #[cfg(feature = "c6-link")]
    crate::c6::prodlink::poll(want);
    #[cfg(not(feature = "c6-link"))]
    let _ = want;
}
