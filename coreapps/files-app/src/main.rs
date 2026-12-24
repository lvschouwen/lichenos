//! Files as an app image: the logic is in `lichen_files` (host-tested); this is only the event loop over the SDK's gfx and
//! input services. Back at the card's top folder ends the app, which hands the screen back to Home.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_files::port::SdkFiles;
use lichen_files::{press_of, FilesScreen, Press, Room};
use lichen_home::present::render_with;
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, Result, Sys};

const SPEC: Spec = Spec {
    name: "Files",
    version: "0.1.0",
    // FILES: the fs service gives this app the whole card to read and a user's files to delete (never the system's trees)
    caps: cap::FILES,
    services: services(&[id::GFX, id::INPUT, id::FS]),
    heap_max: 8 * 1024, // it allocates nothing itself
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

/// How often the card is looked at again while the app is open (a card can come or go).
const REFRESH_US: u64 = 3_000_000;
/// How often a running card check is asked how far it is.
const CHECK_US: u64 = 500_000;
/// Key presses one wake holds (the input queue is 16).
const BATCH: usize = 32;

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
    let mut room = Room::new();
    let mut screen = FilesScreen::new(SdkFiles::connect(Sys), &mut room);
    loop {
        if show(&mut screen, &mut gfx, &mut surface, None)? {
            return Ok(());
        }
        let pause = if screen.files().check().running() { CHECK_US } else { REFRESH_US };
        timer.set(clock.now()?.as_micros() + pause, 0)?;
        let bits = hub.wait_forever()?;
        let mut codes = [0u16; BATCH];
        let mut n = 0;
        if input.ready(bits) {
            input.drain(|e| match e {
                Event::Key(k) if k.action == KeyAction::Down && n < BATCH => {
                    codes[n] = k.code;
                    n += 1;
                }
                Event::FocusGained => screen.refocus(),
                Event::FocusLost | Event::Key(_) => {}
            })?;
        }
        if fired(bits, tick) {
            screen.files().tick();
        }
        for &code in &codes[..n] {
            if let Some(p) = press_of(code)
                && show(&mut screen, &mut gfx, &mut surface, Some(p))?
            {
                return Ok(());
            }
        }
    }
}

/// One frame; true when Back left the app.
fn show(
    screen: &mut FilesScreen<SdkFiles<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    press: Option<Press>,
) -> Result<bool> {
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let mut exit = false;
    let damage = render_with(map.as_u16_mut()?, w, h, |s| {
        let (d, e) = screen.frame(s, press);
        exit = e;
        d
    });
    drop(map);
    if let Some(d) = damage {
        gfx.damage(surface, d)?;
        gfx.present(surface)?;
    }
    Ok(exit)
}
entry!(main, stack = 30 * 1024);
