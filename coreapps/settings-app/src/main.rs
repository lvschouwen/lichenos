//! Settings as an app image: the settings list. The logic is in `lichen_settings` (host-tested); this is only the event
//! loop over the SDK's gfx and input services. Values are kept by the system service, in flash. Back ends the app, which
//! hands the screen back to Home.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_home::keys::ui_key;
use lichen_home::present::render_with;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, Result, Sys};
use lichen_settings::{Settings, SettingsScreen, SystemStore};
use lichen_ui::Key;

const SPEC: Spec = Spec {
    name: "Settings",
    version: "0.1.0",
    // SETTINGS_WRITE: the system service refuses SETTING_SET without it; the flash origin grants it
    caps: lichen_sdk::abi::manifest::cap::SETTINGS_WRITE,
    services: services(&[id::GFX, id::INPUT, id::SYSTEM]),
    // Draws straight into the mapped surface (#805), as Home and Status do.
    heap_max: 128 * 1024,
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

const KEYS: usize = 8;
/// How long the keys rest before a stepped value is stored (and so takes effect).
const SETTLE_US: u64 = 600_000;
/// The next try after the system service said it had too many writes.
const RETRY_US: u64 = 2_000_000;

fn main(_: Args) -> Result<()> {
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    input.focus()?;
    let (timer, settle) = hub.timer()?;
    let clock = lichen_sdk::time::Clock(Sys);
    let mut screen = SettingsScreen::new(Settings::new(SystemStore::connect(Sys)));
    let mut keys = [None; KEYS];
    loop {
        if draw(&mut screen, &mut gfx, &mut surface, None)? {
            return Ok(());
        }
        // Nothing here changes on its own: wait for a key, the focus or a stepped value to settle.
        let bits = hub.wait_forever()?;
        let mut n = 0;
        if input.ready(bits) {
            input.drain(|e| match e {
                Event::Key(k) if k.action == KeyAction::Down => {
                    if let (Some(key), true) = (ui_key(k.code), n < KEYS) {
                        keys[n] = Some(key);
                        n += 1;
                    }
                }
                Event::FocusGained => screen.refocus(),
                Event::FocusLost => {
                    screen.settle();
                }
                Event::Key(_) => {}
            })?;
        }
        if fired(bits, settle) && !screen.settle() && screen.pending() {
            timer.set(clock.now()?.as_micros() + RETRY_US, 0)?;
        }
        for key in keys[..n].iter().copied() {
            if draw(&mut screen, &mut gfx, &mut surface, key)? {
                return Ok(());
            }
        }
        // each key starts the rest over
        if n > 0 && screen.pending() {
            timer.set(clock.now()?.as_micros() + SETTLE_US, 0)?;
        }
    }
}

/// One frame; true when Back was pressed.
fn draw(
    screen: &mut SettingsScreen<SystemStore<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    key: Option<Key>,
) -> Result<bool> {
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let mut back = false;
    let damage = render_with(map.as_u16_mut()?, w, h, |s| {
        let out = screen.frame(s, key);
        back = out.back;
        out.damage
    });
    drop(map);
    if let Some(d) = damage {
        gfx.damage(surface, d)?;
        gfx.present(surface)?;
    }
    Ok(back)
}
entry!(main);
