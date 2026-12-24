//! Apps as an app image: install a signed package from the card (the owner is asked about a publisher it does not know
//! at the badge, and only the kernel's own key scan can answer), the installed apps, and the trusted publishers. The
//! logic is in `lichen_appmgr` (host-tested); this is only the event loop over the SDK's gfx and input services. Back on
//! the top page ends the app, which hands the screen back to Home.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_appmgr::{Root, SdkMake};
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

const SPEC: Spec = Spec {
    name: "Apps",
    version: "0.1.0",
    // UPDATE: the system service refuses PKG_INSTALL without it; SETTINGS_WRITE: revoking a publisher; APP_SECRETS:
    // removing an app forgets what it kept (#772). No cap confirms a publisher: that is the kernel's key scan.
    caps: cap::UPDATE | cap::SETTINGS_WRITE | cap::APP_SECRETS,
    services: services(&[id::GFX, id::INPUT, id::SYSTEM, id::FS, id::SECRET]),
    // Draws straight into the mapped surface (#805), as Home and Status do.
    heap_max: 24 * 1024, // the list of apps is one block of at most 16 KiB (`MAX_APPS`)
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

/// How often an install's state is read while one is followed, and the idle tick (a question can end by its timeout).
const BUSY_US: u64 = 300_000;
/// While the kernel asks: a look costs one call and draws nothing.
const ASKING_US: u64 = 60_000;
const IDLE_US: u64 = 5_000_000;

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
    let mut app = Root::new(SdkMake(Sys));
    loop {
        if show(&mut app, &mut gfx, &mut surface, None)? {
            return Ok(());
        }
        let every = match (app.asking(), app.busy()) {
            (true, _) => ASKING_US,
            (_, true) => BUSY_US,
            _ => IDLE_US,
        };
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

/// One frame; true when Back left the app.
fn show(
    app: &mut Root<SdkMake<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    key: Option<Key>,
) -> Result<bool> {
    let mut exit = false;
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let damage = render_with(map.as_u16_mut()?, w, h, |s| {
        let f = app.frame(s, key);
        exit = f.exit;
        f.damage
    });
    drop(map);
    if let Some(d) = damage {
        gfx.damage(surface, d)?;
        gfx.present(surface)?;
    }
    Ok(exit)
}
entry!(main, stack = 35 * 1024);
