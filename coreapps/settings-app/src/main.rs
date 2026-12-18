//! Settings as an app image: the settings list. The logic is in `lichen_settings` (host-tested); this is only the event
//! loop over the SDK's gfx and input services. Values are kept by the system service, in flash. Back ends the app, which
//! hands the screen back to Home.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_appmgr::{AppsScreen, InstallScreen, PublishersScreen, SdkPlatform, SdkSystem};
use lichen_home::present::render_with;
use lichen_sdk::abi::manifest::cap;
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
    // SETTINGS_WRITE: setting writes, the Wi-Fi page's scan, join and saved networks, and revoking a publisher;
    // UPDATE: the system service refuses PKG_INSTALL without it; APP_SECRETS: removing an app forgets what it kept
    // (#772). No capability confirms a publisher: that is the kernel's key scan (#864).
    caps: cap::SETTINGS_WRITE | cap::UPDATE | cap::APP_SECRETS,
    // NET: the addresses on the Wi-Fi page (ADDRS needs no capability); FS and SECRET: the installed apps page
    services: services(&[id::GFX, id::INPUT, id::SYSTEM, id::NET, id::FS, id::SECRET]),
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
    Install(InstallScreen<SdkSystem<Sys>>),
    Installed(AppsScreen<SdkPlatform<Sys>>),
    Publishers(PublishersScreen<SdkSystem<Sys>>),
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
        match &page {
            Page::Wifi(_) => wifi_timer.set(clock.now()?.as_micros() + WIFI_POLL_US, 0)?,
            // the install's state is read often while it runs, and the question can end by its own timeout
            Page::Install(p) => {
                wifi_timer.set(clock.now()?.as_micros() + if p.busy() { INSTALL_POLL_US } else { 5_000_000 }, 0)?
            }
            _ => {}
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
                    Page::Install(p) => p.invalidate(),
                    Page::Installed(p) => p.invalidate(),
                    Page::Publishers(p) => p.invalidate(),
                    Page::List => screen.refocus(),
                },
                Event::FocusLost => {
                    screen.settle();
                }
                Event::Key(_) => {}
            })?;
        }
        if fired(bits, wifi_bit) {
            match &mut page {
                Page::Wifi(w) => w.poll(now_ms(&clock)?),
                Page::Install(p) => p.refresh(),
                _ => {}
            }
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
/// How often an install being followed is read.
const INSTALL_POLL_US: u64 = 300_000;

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
        Page::Install(p) => app_frame(p.frame(s, key_of(press)), &mut left),
        Page::Installed(p) => app_frame(p.frame(s, key_of(press)), &mut left),
        Page::Publishers(p) => app_frame(p.frame(s, key_of(press)), &mut left),
    })?;
    if left {
        *page = Page::List;
        screen.refocus();
    } else if matches!(page, Page::List) {
        let next = match screen.take_page() {
            Some("radio.wifi") => Page::Wifi(WifiScreen::new(SystemPort::connect(Sys), now)),
            Some("apps.install") => Page::Install(InstallScreen::new(SdkSystem::connect(Sys))),
            Some("apps.installed") => Page::Installed(AppsScreen::new(SdkPlatform::connect(Sys))),
            Some("apps.publishers") => Page::Publishers(PublishersScreen::new(SdkSystem::connect(Sys))),
            _ => return Ok(ended),
        };
        screen.settle();
        *page = next;
        return show(page, screen, gfx, surface, None, now);
    }
    Ok(ended)
}

fn key_of(press: Option<Press>) -> Option<lichen_ui::Key> {
    match press {
        Some(Press::Key(k)) => Some(k),
        _ => None,
    }
}

/// An app management page's frame as the loop wants it: its damage, and whether Back left it.
fn app_frame(f: lichen_appmgr::Frame, left: &mut bool) -> (Option<lichen_ui::Rect>, bool) {
    *left = f.exit;
    (f.damage, false)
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
