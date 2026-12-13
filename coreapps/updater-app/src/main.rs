//! Updater as an app image: the running slot, the trial state, the C6 pair and the install of a signed update from the SD
//! card. The logic is in `lichen_updater` (host-tested); this is only the event loop over the SDK's gfx and input
//! services. The installed apps page (`lichen_appmgr`: list, details, remove) opens from it. Back returns from that
//! page, and from the update screen ends the app, which hands the screen back to Home.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_appmgr::{AppsScreen, SdkPlatform as AppsPlatform};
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
    // UPDATE: the system service refuses UPDATER_INSTALL and UPDATER_ABORT without it; POWER: Restart now; APP_SECRETS:
    // removing an app forgets what it kept (#772)
    caps: cap::UPDATE | cap::POWER | cap::APP_SECRETS,
    services: services(&[id::GFX, id::INPUT, id::SYSTEM, id::FS, id::SECRET]),
    // Draws straight into the mapped surface (#805), as Home and Status do.
    heap_max: 128 * 1024,
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

/// How often the status is read while idle, and while an update runs (R5: progress that moves).
const IDLE_US: u64 = 2_000_000;
const BUSY_US: u64 = 500_000;

fn main(_: Args) -> Result<()> {
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let (timer, tick) = hub.timer()?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    input.focus()?;
    let clock = lichen_sdk::time::Clock(Sys);
    let mut app = Updater::new(SdkPlatform::connect(Sys));
    // the installed apps page replaces the update screen while it is open
    let mut apps: Option<Apps> = None;
    loop {
        if show(&mut app, &mut apps, &mut gfx, &mut surface, None)? {
            return Ok(());
        }
        let every = if app.busy() { BUSY_US } else { IDLE_US };
        timer.set(clock.now()?.as_micros() + every, 0)?;
        let bits = hub.wait_forever()?;
        let mut keys = Presses::new();
        if input.ready(bits) {
            input.drain(|e| match e {
                Event::Key(k) if k.action == KeyAction::Down => keys.push(k.code),
                Event::FocusGained => match &mut apps {
                    Some(a) => a.invalidate(),
                    None => app.invalidate(),
                },
                Event::FocusLost | Event::Key(_) => {}
            })?;
        }
        if fired(bits, tick) {
            app.refresh();
        }
        for key in keys.iter() {
            if show(&mut app, &mut apps, &mut gfx, &mut surface, key)? {
                return Ok(());
            }
        }
    }
}

type Apps = AppsScreen<AppsPlatform<Sys>>;

/// One frame of the page that is open; true when Back ended the app. A key that opens or leaves the apps page is
/// followed by a frame of the page that follows.
fn show(
    app: &mut Updater<SdkPlatform<Sys>>,
    apps: &mut Option<Apps>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    key: Option<Key>,
) -> Result<bool> {
    let (mut back, mut left) = (false, false);
    present(gfx, surface, &mut |s| match apps {
        Some(a) => {
            let f = a.frame(s, key);
            left = f.exit;
            f.damage
        }
        None => {
            let out = app.frame(s, key);
            back = out.back;
            out.damage
        }
    })?;
    if left {
        *apps = None;
        app.invalidate();
        return show(app, apps, gfx, surface, None);
    }
    if apps.is_none() && app.take_apps() {
        *apps = Some(AppsScreen::new(AppsPlatform::connect(Sys)));
        return show(app, apps, gfx, surface, None);
    }
    Ok(back)
}

/// Draws one frame into the surface and presents what changed. Not generic, so the pages share one copy.
fn present(
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    frame: &mut dyn FnMut(&mut lichen_ui::Surface) -> Option<lichen_ui::Rect>,
) -> Result<()> {
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let damage = render_with(map.as_u16_mut()?, w, h, |s| frame(s));
    drop(map);
    if let Some(d) = damage {
        gfx.damage(surface, d)?;
        gfx.present(surface)?;
    }
    Ok(())
}
entry!(main);
