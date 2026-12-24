//! Files as an app image: the logic is in `lichen_files` (host-tested); this is only the event loop over the SDK's gfx and
//! input services. Back at the card's top folder ends the app, which hands the screen back to Home.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_files::port::SdkFiles;
use lichen_files::{FilesScreen, Next, Room};
use lichen_home::present::render_with;
use lichen_sdk::abi::calls::TIMEOUT_POLL;
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::Hub;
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

fn main(_: Args) -> Result<()> {
    lichen_home::present::load_theme(Sys);
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let (timer, _) = hub.timer()?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    input.focus()?;
    let clock = lichen_sdk::time::Clock(Sys);
    let mut room = Room::new();
    let mut screen = FilesScreen::new(SdkFiles::connect(Sys), &mut room);
    loop {
        // a part of a long folder at a time, so that a key never waits for the rest of it (#980)
        let turn = screen.turn(clock.now()?.as_micros());
        if turn.exit {
            return Ok(());
        }
        if turn.draw {
            show(&mut screen, &mut gfx, &mut surface)?;
        }
        let bits = match turn.next {
            Next::Now => hub.wait(TIMEOUT_POLL)?,
            Next::At(us) => {
                timer.set(us, 0)?;
                hub.wait_forever()?
            }
            Next::Event => hub.wait_forever()?,
        };
        if input.ready(bits) {
            input.drain(|e| match e {
                Event::Key(k) if k.action == KeyAction::Down => screen.key(k.code),
                Event::FocusGained => screen.refocus(),
                Event::FocusLost => screen.leave(),
                Event::Key(_) => {}
            })?;
        }
    }
}

fn show(screen: &mut FilesScreen<SdkFiles<Sys>>, gfx: &mut Gfx, surface: &mut lichen_sdk::gfx::Surface) -> Result<()> {
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let damage = render_with(map.as_u16_mut()?, w, h, |s| screen.frame(s));
    drop(map);
    if let Some(d) = damage {
        gfx.damage(surface, d)?;
        gfx.present(surface)?;
    }
    Ok(())
}
entry!(main, stack = 36 * 1024);
