//! Logs as an app image: the logic is in `lichen_logs` (host-tested); this is only the event loop over the SDK's gfx and
//! input services. Back ends the app, which hands the screen back to Home.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_home::present::render_with;
use lichen_logs::port::SystemLogs;
use lichen_logs::{press_of, LogsScreen};
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::Hub;
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, Result, Sys};

const SPEC: Spec = Spec {
    name: "Logs",
    version: "0.1.0",
    // LOGS: the system service's LOG_READ, the kernel's log history (no other app may read it)
    caps: cap::LOGS,
    services: services(&[id::GFX, id::INPUT, id::SYSTEM]),
    heap_max: 8 * 1024, // it allocates nothing itself
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

/// Key presses one wake holds (the input queue is 16).
const BATCH: usize = 32;

fn main(_: Args) -> Result<()> {
    lichen_home::present::load_theme(Sys);
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    input.focus()?;
    let mut screen = LogsScreen::new(SystemLogs::connect(Sys));
    loop {
        if show(&mut screen, &mut gfx, &mut surface, None)? {
            return Ok(());
        }
        // Logs changes nothing on its own: the history is read at the start and when Enter asks for it again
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
    screen: &mut LogsScreen<SystemLogs<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    press: Option<lichen_logs::model::Press>,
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
entry!(main, stack = 28 * 1024);
