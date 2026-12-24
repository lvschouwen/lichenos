//! Settings as an app image: the settings list. The logic is in `lichen_settings` (host-tested); this is only the event
//! loop over the SDK's gfx and input services. Values are kept by the system service, in flash. Back ends the app, which
//! hands the screen back to Home.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_home::keys::{ui_key, BATCH};
use lichen_home::present::render_with;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{usage, Event, Input};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, Result, Sys};
use lichen_settings::port::SystemTime;
use lichen_settings::storage::SystemCard;
use lichen_settings::storagescreen::StorageScreen;
use lichen_settings::timepage::TimeScreen;
use lichen_settings::wifiscreen::press_of;
use lichen_settings::{Settings, SettingsScreen, SystemStore};

const SPEC: Spec = Spec {
    name: "Settings",
    version: "0.1.0",
    // SETTINGS_WRITE: setting writes (the zone too); TIME_SET: the date and time page sets the clock; CARD_FORMAT: the
    // Storage page looks at the card and prepares it (#836)
    caps: lichen_sdk::abi::manifest::cap::SETTINGS_WRITE
        | lichen_sdk::abi::manifest::cap::TIME_SET
        | lichen_sdk::abi::manifest::cap::CARD_FORMAT,
    // SENSOR: the correction of the air temperature (#771)
    services: services(&[id::GFX, id::INPUT, id::SYSTEM, id::FS, id::SENSOR]),
    // Draws straight into the mapped surface (#805), as Home and Status do.
    heap_max: 8 * 1024, // it allocates nothing itself
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

/// How long the keys rest before a stepped value is stored (and so takes effect).
const SETTLE_US: u64 = 600_000;
/// The next try after the system service said it had too many writes.
const RETRY_US: u64 = 2_000_000;
/// How often the Storage page looks at the card again (it can come, go and finish being counted).
const CARD_US: u64 = 3_000_000;

/// The page the app shows.
// One value in main's frame; a Box would pull the allocator's code into a 64 KiB image.
#[allow(clippy::large_enum_variant)]
enum Page {
    List,
    Time(TimeScreen<SystemTime<Sys>>),
    Storage(StorageScreen<SystemCard<Sys>>),
}

fn main(_: Args) -> Result<()> {
    lichen_home::present::load_theme(Sys);
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    input.focus()?;
    let (timer, settle) = hub.timer()?;
    let clock = lichen_sdk::time::Clock(Sys);
    let mut screen = SettingsScreen::new(Settings::new(SystemStore::connect(Sys)));
    let mut page = Page::List;
    loop {
        if show(&mut page, &mut screen, &mut gfx, &mut surface, None)? {
            return Ok(());
        }
        // Settings changes nothing on its own: wait for a key, the focus or a stepped value to settle.
        let bits = hub.wait_forever()?;
        // the key and the character it types, which only the Storage page reads
        let mut keys = [(0u16, 0u32); BATCH];
        let mut n = 0;
        if input.ready(bits) {
            let held: &[u16] = match &page {
                Page::List if !screen.slides() => &usage::UP_DOWN,
                Page::List | Page::Time(_) => &usage::ARROWS,
                // every step there is a press of its own: it can end in an erased card
                Page::Storage(_) => &[],
            };
            input.drain(|e| match e {
                Event::Key(k) if k.acts(held) && n < BATCH => {
                    keys[n] = (k.code, k.text);
                    n += 1;
                }
                Event::FocusGained => match &mut page {
                    Page::Time(t) => t.refocus(),
                    Page::Storage(t) => t.refocus(),
                    Page::List => screen.refocus(),
                },
                Event::FocusLost => {
                    screen.settle();
                }
                Event::Key(_) => {}
            })?;
        }
        if fired(bits, settle) {
            if let Page::Storage(t) = &mut page {
                t.tick();
            } else if !screen.settle() && screen.pending() {
                timer.set(clock.now()?.as_micros() + RETRY_US, 0)?;
            }
        }
        for &key in &keys[..n] {
            if show(&mut page, &mut screen, &mut gfx, &mut surface, Some(key))? {
                return Ok(());
            }
            if let Page::Storage(t) = &mut page
                && t.working()
            {
                // the "preparing" frame is on the screen: do the work, then drop what was pressed meanwhile
                t.finish();
                show(&mut page, &mut screen, &mut gfx, &mut surface, None)?;
                input.drain(|_| {})?;
                break;
            }
        }
        if matches!(page, Page::Storage(_)) {
            timer.set(clock.now()?.as_micros() + CARD_US, 0)?;
        } else if n > 0 && screen.pending() {
            // each key starts the rest over
            timer.set(clock.now()?.as_micros() + SETTLE_US, 0)?;
        }
    }
}

/// One frame of the current page with `key` (code and character); true when the app should end (Back on the settings
/// list). Enter on a row with a page opens it, Back on the page returns to the list.
fn show(
    page: &mut Page,
    screen: &mut SettingsScreen<SystemStore<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    key: Option<(u16, u32)>,
) -> Result<bool> {
    let mut left = false;
    let ended = present(gfx, surface, &mut |s| match page {
        Page::List => {
            let out = screen.frame(s, key.and_then(|(code, _)| ui_key(code)));
            (out.damage, out.back)
        }
        Page::Time(t) => {
            let (damage, back) = t.frame(s, key.and_then(|(code, _)| ui_key(code)));
            left = back;
            (damage, false)
        }
        Page::Storage(t) => {
            let (damage, back) = t.frame(s, key.and_then(|(code, text)| press_of(code, text)));
            left = back;
            (damage, false)
        }
    })?;
    if left {
        *page = Page::List;
        screen.refocus();
    } else if matches!(page, Page::List)
        && let Some(opened) = screen.take_page()
    {
        screen.settle();
        *page = match opened {
            "storage" => Page::Storage(StorageScreen::new(SystemCard::connect(Sys))),
            _ => Page::Time(TimeScreen::new(SystemTime::connect(Sys))),
        };
        return show(page, screen, gfx, surface, None);
    }
    Ok(ended)
}

/// Draws one frame into the surface and presents what changed; `frame` returns the damage and whether Back ended the app.
/// Not generic, so the three pages share one copy.
fn present(
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    frame: &mut dyn FnMut(&mut lichen_ui::Surface) -> (Option<lichen_ui::Rect>, bool),
) -> Result<bool> {
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let mut back = false;
    let damage = render_with(map.as_u16_mut()?, w, h, |s| {
        let (d, b) = frame(s);
        back = b;
        d
    });
    drop(map);
    if let Some(d) = damage {
        gfx.damage(surface, d)?;
        gfx.present(surface)?;
    }
    Ok(back)
}
entry!(main, stack = 26 * 1024);
