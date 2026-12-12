//! Settings as an app image: the settings list. The logic is in `lichen_settings` (host-tested); this is only the event
//! loop over the SDK's gfx and input services. Values are kept by the system service, in flash. Back ends the app, which
//! hands the screen back to Home.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_home::present::render_with;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, Result, Sys};
use lichen_settings::port::SystemPort;
use lichen_settings::wifiscreen::{press_of, Press, WifiScreen};
use lichen_settings::{Settings, SettingsScreen, SystemStore};

const SPEC: Spec = Spec {
    name: "Settings",
    version: "0.1.0",
    // SETTINGS_WRITE: the system service refuses SETTING_SET without it; the flash origin grants it
    // APP_SECRETS: the remembered Wi-Fi network (#863; session only, and the service is optional for the page)
    caps: lichen_sdk::abi::manifest::cap::SETTINGS_WRITE | lichen_sdk::abi::manifest::cap::APP_SECRETS,
    // NET: addresses on the Wi-Fi page (ADDRS needs no capability); SECRET: the remembered network
    services: services(&[id::GFX, id::INPUT, id::SYSTEM, id::NET, id::SECRET]),
    // Draws straight into the mapped surface (#805), as Home and Status do.
    heap_max: 128 * 1024,
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

/// How long the keys rest before a stepped value is stored (and so takes effect).
const SETTLE_US: u64 = 600_000;
/// The next try after the system service said it had too many writes.
const RETRY_US: u64 = 2_000_000;

/// The page the app shows.
// One value in main's frame; a Box would pull the allocator's code into a 64 KiB image.
#[allow(clippy::large_enum_variant)]
enum Page {
    List,
    Wifi(WifiScreen<SystemPort<Sys>>),
}

fn main(_: Args) -> Result<()> {
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    input.focus()?;
    let (timer, settle) = hub.timer()?;
    // the Wi-Fi page reads the radio's state while it is open
    let (wifi_timer, wifi_bit) = hub.timer()?;
    let clock = lichen_sdk::time::Clock(Sys);
    let mut screen = SettingsScreen::new(Settings::new(SystemStore::connect(Sys)));
    let mut page = Page::List;
    let mut presses = Wake::new();
    loop {
        if show(&mut page, &mut screen, &mut gfx, &mut surface, None, now_ms(&clock)?)? {
            return Ok(());
        }
        if matches!(page, Page::Wifi(_)) {
            wifi_timer.set(clock.now()?.as_micros() + WIFI_POLL_US, 0)?;
        }
        // Settings changes nothing on its own: wait for a key, the focus or a stepped value to settle; the Wi-Fi page
        // also wakes on its timer.
        let bits = hub.wait_forever()?;
        presses.clear();
        if input.ready(bits) {
            input.drain(|e| match e {
                Event::Key(k) if k.action == KeyAction::Down => presses.push((k.code, k.text)),
                Event::FocusGained => match &mut page {
                    Page::Wifi(w) => w.refocus(),
                    Page::List => screen.refocus(),
                },
                Event::FocusLost => {
                    screen.settle();
                }
                Event::Key(_) => {}
            })?;
        }
        if let (Page::Wifi(w), true) = (&mut page, fired(bits, wifi_bit)) {
            w.poll(now_ms(&clock)?);
        }
        if fired(bits, settle) && !screen.settle() && screen.pending() {
            timer.set(clock.now()?.as_micros() + RETRY_US, 0)?;
        }
        // One loop over the whole burst, whichever page each key lands on (a key that opens or leaves the Wi-Fi page
        // must not cost the rest of the burst).
        for (code, text) in presses.iter() {
            let Some(p) = press_of(code, text) else { continue };
            if show(&mut page, &mut screen, &mut gfx, &mut surface, Some(p), now_ms(&clock)?)? {
                return Ok(());
            }
        }
        // each key starts the rest over
        if !presses.is_empty() && screen.pending() {
            timer.set(clock.now()?.as_micros() + SETTLE_US, 0)?;
        }
    }
}

/// How often the Wi-Fi page reads the radio's state while it is open.
const WIFI_POLL_US: u64 = 500_000;

fn now_ms(clock: &lichen_sdk::time::Clock<Sys>) -> Result<u32> {
    Ok((clock.now()?.as_micros() >> 10) as u32)
}

/// The key presses of one wake, with the character each types (a wake holds at most 64: the input queue is 16).
struct Wake {
    keys: [(u16, u32); 64],
    n: usize,
}

impl Wake {
    fn new() -> Self {
        Wake { keys: [(0, 0); 64], n: 0 }
    }
    fn clear(&mut self) {
        self.n = 0;
    }
    fn push(&mut self, k: (u16, u32)) {
        if let Some(slot) = self.keys.get_mut(self.n) {
            *slot = k;
            self.n += 1;
        }
    }
    fn is_empty(&self) -> bool {
        self.n == 0
    }
    fn iter(&self) -> impl Iterator<Item = (u16, u32)> + '_ {
        self.keys[..self.n].iter().copied()
    }
}

/// One frame of the current page with `press`; true when the app should end (Back on the settings list). A press moves
/// between the pages: Enter on the Wi-Fi row opens it, Back on it returns to the list.
fn show(
    page: &mut Page,
    screen: &mut SettingsScreen<SystemStore<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    press: Option<Press>,
    now: u32,
) -> Result<bool> {
    let mut left = false;
    let ended = present(gfx, surface, &mut |s| match page {
        Page::List => {
            let key = match press {
                Some(Press::Key(k)) => Some(k),
                _ => None,
            };
            let out = screen.frame(s, key);
            (out.damage, out.back)
        }
        Page::Wifi(w) => {
            let f = w.frame(s, press, now);
            left = f.exit;
            (f.damage, false)
        }
    })?;
    if left {
        *page = Page::List;
        screen.refocus();
    } else if matches!(page, Page::List) && screen.take_page() == Some("radio.wifi") {
        screen.settle();
        *page = Page::Wifi(WifiScreen::new(SystemPort::connect(Sys), now));
        return show(page, screen, gfx, surface, None, now);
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
entry!(main);
