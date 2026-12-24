//! Updater as an app image: the running slot, the trial state, the C6 pair and the install of a signed update from the SD
//! card. The logic is in `lichen_updater` (host-tested); this is only the event loop over the SDK's gfx and input
//! services. Back ends the app, which hands the screen back to Home. Installing apps and publishers moved to the Apps
//! core app (#864): this image has no room for both in its 64 KiB place.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_home::keys::Presses;
use lichen_home::present::render_with;
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, Result, Sys};
use lichen_ui::Key;
use lichen_updater::{SdkPlatform, Updater};

const SPEC: Spec = Spec {
    name: "Updater",
    version: "0.1.0",
    // UPDATE: the system service refuses UPDATER_INSTALL and UPDATER_ABORT without it; POWER: Restart now
    caps: cap::UPDATE | cap::POWER,
    services: services(&[id::GFX, id::INPUT, id::SYSTEM]),
    // Draws straight into the mapped surface (#805), as Home and Status do.
    heap_max: 8 * 1024, // it allocates nothing itself
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

/// How often the status is read while idle, and while an update runs (R5: progress that moves).
const IDLE_US: u64 = 2_000_000;
const BUSY_US: u64 = 500_000;

fn main(_: Args) -> Result<()> {
    lichen_home::present::load_theme(Sys);
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let (timer, tick) = hub.timer()?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    input.focus()?;
    let clock = lichen_sdk::time::Clock(Sys);
    let mut app = Updater::new(SdkPlatform::connect(Sys));
    loop {
        if show(&mut app, &mut gfx, &mut surface, None)? {
            return Ok(());
        }
        let every = if app.busy() { BUSY_US } else { IDLE_US };
        timer.set(clock.now()?.as_micros() + every, 0)?;
        let bits = hub.wait_forever()?;
        let mut keys = Presses::new();
        if input.ready(bits) {
            input.drain(|e| match e {
                Event::Key(k) if k.action == KeyAction::Down => keys.push(k.code),
                Event::FocusGained => app.invalidate(),
                Event::FocusLost | Event::Key(_) => {}
            })?;
        }
        if fired(bits, tick) {
            app.refresh();
        }
        for key in keys.iter() {
            if show(&mut app, &mut gfx, &mut surface, key)? {
                return Ok(());
            }
        }
    }
}

/// One frame; true when Back ended the app.
fn show(
    app: &mut Updater<SdkPlatform<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    key: Option<Key>,
) -> Result<bool> {
    let mut back = false;
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let damage = render_with(map.as_u16_mut()?, w, h, |s| {
        let out = app.frame(s, key);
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
entry!(main, stack = 15 * 1024);
