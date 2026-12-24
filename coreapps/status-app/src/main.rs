//! Status as an app image: the read-only system screen. The logic is in `lichen_status` (host-tested); this is only the
//! event loop over the SDK's gfx and input services. Back ends the app, which hands the screen back to Home.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_home::keys::Presses;
use lichen_home::present::render_with;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, Result, Sys};
use lichen_status::info::{InfoScreen, Kind};
use lichen_status::{Page, PowerScreen, SdkPlatform, Status, SystemPower};
use lichen_ui::Key;

const SPEC: Spec = Spec {
    name: "Status",
    version: "0.1.0",
    // POWER: the Power screen's Restart and Power off (the system service refuses them without it; a flash origin grants it)
    caps: lichen_sdk::abi::manifest::cap::POWER,
    services: services(&[id::GFX, id::INPUT, id::FS, id::SYSTEM, id::NET]),
    // Draws straight into the mapped surface (#805); the snapshot and the list state are on the stack. `shm_max`
    // holds the one 720 x 720 x 2 surface (1,036,800 B) and room, as Home's.
    heap_max: 8 * 1024, // it allocates nothing itself
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

/// How often the figures are read again.
const REFRESH_US: u64 = 1_000_000;

type Power = PowerScreen<SystemPower<Sys>>;

/// The page that replaces the list while it is open; Back returns to the list.
// One value in main's frame; a Box would pull the allocator's code into a 64 KiB image.
#[allow(clippy::large_enum_variant)]
enum Open {
    None,
    Power(Power),
    Info(InfoScreen),
}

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
    let mut status = Status::new(SdkPlatform::connect(Sys));
    let mut power = Open::None;
    loop {
        if draw(&mut status, &mut power, &mut gfx, &mut surface, None, now_ms(&clock)?)? {
            return Ok(());
        }
        timer.set(clock.now()?.as_micros() + REFRESH_US, 0)?;
        let bits = hub.wait_forever()?;
        let mut keys = Presses::new();
        if input.ready(bits) {
            input.drain(|e| match e {
                Event::Key(k) if k.action == KeyAction::Down => keys.push(k.code),
                Event::FocusGained => match &mut power {
                    Open::Power(p) => p.invalidate(),
                    Open::Info(i) => i.invalidate(),
                    Open::None => status.invalidate(),
                },
                Event::FocusLost | Event::Key(_) => {}
            })?;
        }
        if fired(bits, tick) {
            status.refresh();
            if let Open::Power(p) = &mut power {
                p.tick(now_ms(&clock)?);
            }
        }
        for key in keys.iter() {
            if draw(&mut status, &mut power, &mut gfx, &mut surface, key, now_ms(&clock)?)? {
                return Ok(());
            }
        }
    }
}

/// The uptime in ms (wrapping), the Power screen's clock.
fn now_ms(clock: &lichen_sdk::time::Clock<Sys>) -> Result<u32> {
    Ok((clock.now()?.as_micros() / 1000) as u32)
}

/// One frame of the page that is open; true when Back ended the app. A key that opens or leaves the Power screen is
/// followed by a frame of the page that follows, so the screen never shows the old one.
fn draw(
    status: &mut Status<SdkPlatform<Sys>>,
    power: &mut Open,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    key: Option<Key>,
    now: u32,
) -> Result<bool> {
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let (mut back, mut left) = (false, false);
    let damage = render_with(map.as_u16_mut()?, w, h, |s| match power {
        Open::Power(p) => {
            let f = p.frame(s, key, now);
            left = f.exit;
            f.damage
        }
        Open::Info(i) => {
            let (d, exit) = i.frame(s, key, status.snapshot());
            left = exit;
            d
        }
        Open::None => {
            let out = status.frame(s, key);
            back = out.back;
            out.damage
        }
    });
    drop(map);
    if let Some(d) = damage {
        gfx.damage(surface, d)?;
        gfx.present(surface)?;
    }
    if left {
        *power = Open::None;
        status.invalidate();
        return draw(status, power, gfx, surface, None, now);
    }
    if matches!(power, Open::None)
        && let Some(page) = status.take_page()
    {
        *power = match page {
            Page::Power => Open::Power(PowerScreen::new(SystemPower::connect(Sys))),
            Page::Battery => Open::Info(InfoScreen::new(Kind::Battery)),
            Page::About => Open::Info(InfoScreen::new(Kind::About)),
        };
        return draw(status, power, gfx, surface, None, now);
    }
    Ok(back)
}
entry!(main, stack = 23 * 1024);
