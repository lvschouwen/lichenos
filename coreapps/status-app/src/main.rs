//! Status as an app image: the read-only system screen. The logic is in `lichen_status` (host-tested); this is only the
//! event loop over the SDK's gfx and input services. Back ends the app, which hands the screen back to Home.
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
use lichen_status::{SdkPlatform, Status};
use lichen_ui::Key;

const SPEC: Spec = Spec {
    name: "Status",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::GFX, id::INPUT, id::FS, id::SYSTEM]),
    // Draws straight into the mapped surface (#805): the heap holds only the snapshot and the list state. `shm_max`
    // holds the one 720 x 720 x 2 surface (1,036,800 B) and room, as Home's.
    heap_max: 128 * 1024,
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

const KEYS: usize = 8;
/// How often the figures are read again.
const REFRESH_US: u64 = 1_000_000;

fn main(_: Args) -> Result<()> {
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let (timer, tick) = hub.timer()?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    input.focus()?;
    let clock = lichen_sdk::time::Clock(Sys);
    let mut status = Status::new(SdkPlatform::connect(Sys));
    let mut keys = [None; KEYS];
    loop {
        if draw(&mut status, &mut gfx, &mut surface, None)? {
            return Ok(());
        }
        timer.set(clock.now()?.as_micros() + REFRESH_US, 0)?;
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
                Event::FocusGained => status.invalidate(),
                Event::FocusLost | Event::Key(_) => {}
            })?;
        }
        if fired(bits, tick) {
            status.refresh();
        }
        for key in keys[..n].iter().copied() {
            if draw(&mut status, &mut gfx, &mut surface, key)? {
                return Ok(());
            }
        }
    }
}

/// One frame; true when Back was pressed.
fn draw(
    status: &mut Status<SdkPlatform<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    key: Option<Key>,
) -> Result<bool> {
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let mut back = false;
    let damage = render_with(map.as_u16_mut()?, w, h, |s| {
        let out = status.frame(s, key);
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
