//! The backlight settings' consumer (#825): `kcore::backlight` fed by the stored values at boot, by every SET and by
//! key activity. The PWM is the C6's (its GPIO15 and GPIO10), reached over the C6 link (`c6::prodlink`); this module
//! owns what the levels should be and logs each change.
use super::system;
use crate::global::Global;
use crate::kprintln;
use lichen_kcore::backlight::{Backlight, Levels, Swallow};
use lichen_kcore::input::KeyEvent;

struct Light {
    model: Backlight,
    /// The stored values were read (once; an image without the cold code keeps the defaults).
    loaded: bool,
    last: Option<Levels>,
    swallow: Swallow,
}

static LIGHT: Global<Light> =
    Global::new(Light { model: Backlight::new(), loaded: false, last: None, swallow: Swallow::new() });

fn now_ms() -> u32 {
    (crate::timebase::now_us() / 1000) as u32
}

/// Core 0 only; each borrow ends with `f`.
fn with<T>(f: impl FnOnce(&mut Light) -> T) -> T {
    // SAFETY: core 0's serve pass is the only caller (the system service's SET, the input drain and `poll` all run
    // there, outside any trap), and no `f` calls back into this module.
    f(unsafe { LIGHT.get() })
}

/// A settings key now holds `value`. A change of ours is activity too, so it shows at once. Cold, as its callers are.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn changed(key: &str, value: &[u8]) {
    with(|l| {
        if l.model.set(key, value) {
            l.model.activity(now_ms());
        }
    });
}

/// A key went down or up. False for an edge to drop: its press woke a screen that was off, so it was pressed blind.
pub(super) fn activity(now_ms: u32, key: &KeyEvent) -> bool {
    with(|l| {
        let blind = l.model.activity(now_ms) && screen_dark();
        !l.swallow.drop_edge(key.code, key.pressed, blind)
    })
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
    if !with(|l| l.loaded) {
        // Outside `with`: the load calls `changed`.
        system::apply_stored();
        with(|l| l.loaded = true);
    }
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
