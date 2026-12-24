//! Notices as an app image: the logic is in `lichen_notices` (host-tested); this is only the event loop over the SDK's gfx and
//! input services. Back ends the app, which hands the screen back to Home; so does Enter, and Home then opens the app that posted (#956).
#![no_std]
#![no_main]

extern crate alloc;

use lichen_home::present::render_with;
use lichen_notices::port::Service;
use lichen_notices::{press_of, NoticesScreen, Press};
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{Hub, Pace};
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, Result, Sys};

const SPEC: Spec = Spec {
    name: "Notices",
    version: "0.1.0",
    // NOTICES: the gfx service's NOTICE_READ, NOTICE_REMOVE and NOTICE_OPEN (no other app may read what the others left)
    caps: cap::NOTICES,
    services: services(&[id::GFX, id::INPUT, id::SYSTEM]),
    heap_max: 8 * 1024, // it allocates nothing itself
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

/// How often the ages and the list are brought up to date while the app is in front, microseconds.
const TICK_US: u32 = 5_000_000;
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
    let mut screen = NoticesScreen::new(Service::connect(Sys));
    let clock = Clock(Sys);
    let mut pace = Pace::new(&mut hub, TICK_US)?;
    pace.start(clock.now()?.as_micros())?;
    loop {
        if show(&mut screen, &mut gfx, &mut surface, None)? {
            return Ok(());
        }
        let bits = hub.wait_forever()?;
        let mut codes = [0u16; BATCH];
        let mut n = 0;
        let mut front = None;
        if input.ready(bits) {
            input.drain(|e| match e {
                Event::Key(k) if k.action == KeyAction::Down && n < BATCH => {
                    codes[n] = k.code;
                    n += 1;
                }
                Event::FocusGained => front = Some(true),
                Event::FocusLost => front = Some(false),
                Event::Key(_) => {}
            })?;
        }
        match front {
            Some(true) => {
                screen.refocus();
                pace.start(clock.now()?.as_micros())?;
            }
            // behind another app nothing is shown, so nothing is asked either
            Some(false) => pace.stop()?,
            None if pace.fired(bits) => screen.tick(),
            None => {}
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

/// One frame; true when Back or Enter left the app.
fn show(
    screen: &mut NoticesScreen<Service<Sys>>,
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
entry!(main, stack = 20 * 1024);
