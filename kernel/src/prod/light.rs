//! The backlight settings' consumer (#825): `kcore::backlight` fed by the stored values at boot, by every SET and by
//! key activity. The PWM is the C6's (its GPIO15 and GPIO10), reached over the C6 link (`c6::prodlink`); this module
//! owns what the levels should be and logs each change.
use super::system;
use crate::global::Global;
use crate::kprintln;
use lichen_kcore::backlight::{Backlight, Levels, Swallow};
use lichen_kcore::input::KeyEvent;
use lichen_kcore::pocketlock::{goes_on, PocketLock};

struct Light {
    model: Backlight,
    /// The stored values were read (once; an image without the cold code keeps the defaults).
    loaded: bool,
    last: Option<Levels>,
    swallow: Swallow,
    /// The pocket lock (#863): engaged by the hand key that wakes a screen the timeout put out.
    lock: PocketLock,
}

static LIGHT: Global<Light> = Global::new(Light {
    model: Backlight::new(),
    loaded: false,
    last: None,
    swallow: Swallow::new(),
    lock: PocketLock::new(),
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
    });
}

/// A key went down or up. False for an edge to drop: its press woke a screen that was off, so it was pressed blind.
pub(super) fn activity(now_ms: u32, key: &KeyEvent) -> bool {
    with(|l| {
        // the key that ends the clock screensaver (#948) does nothing else
        let dismissed = key.pressed && l.model.dismiss();
        if dismissed {
            kprintln!("kernel: screensaver off");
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
pub(super) fn lock_state() -> (bool, u8) {
    with(|l| (l.lock.locked(), l.lock.progress(now_ms())))
}

/// Whether the clock screensaver is on, for SCREEN_STATE.
pub(super) fn saving() -> bool {
    with(|l| l.model.saving())
}

/// The clock's turn (#948): when it comes on, Home is raised and draws it, the same way as for the pocket lock.
fn screensaver() {
    let frames = super::dispsvc::frames_shown();
    if with(|l| l.model.saver_step(now_ms(), l.lock.locked(), frames)) {
        kprintln!("kernel: screensaver on");
        super::dispsvc::request_reclaim();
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
    screensaver();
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
