//! Wi-Fi as an app image (#863): the networks the radio sees, joining one with a password, the saved networks, and the
//! channels page (#705, C on the list: access points and signal per channel). The logic is in `lichen_settings::wifi`,
//! `wifiscreen`, `analyser` and `analyserscreen` (host-tested); this is only the event loop over the SDK's gfx and input
//! services. Back on the list ends the app, which hands the screen back to Home; Back on the channels page returns to the
//! list.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_home::present::render_with;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{usage, Event, Input};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, Result, Sys};
use lichen_settings::analyserscreen::{opens, AnalyserScreen};
use lichen_settings::port::SystemPort;
use lichen_settings::wifi::Mode;
use lichen_settings::wifiscreen::{press_of, Press, WifiScreen};

const SPEC: Spec = Spec {
    name: "Wi-Fi",
    version: "0.1.0",
    // SETTINGS_WRITE: the scan, join and saved networks
    caps: lichen_sdk::abi::manifest::cap::SETTINGS_WRITE,
    // NET: the addresses (ADDRS needs no capability)
    services: services(&[id::GFX, id::INPUT, id::SYSTEM, id::NET]),
    heap_max: 8 * 1024, // it allocates nothing itself
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

/// How often the radio's state is read while the page is open.
const POLL_US: u64 = 500_000;

fn main(_: Args) -> Result<()> {
    lichen_home::present::load_theme(Sys);
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    input.focus()?;
    let (timer, tick) = hub.timer()?;
    let clock = lichen_sdk::time::Clock(Sys);
    let mut pages = Pages {
        list: WifiScreen::new(SystemPort::connect(Sys), now_ms(&clock)?),
        chan: AnalyserScreen::new(),
        on_chan: false,
    };
    let mut presses = Wake::new();
    loop {
        if step(&mut pages, &mut gfx, &mut surface, None, now_ms(&clock)?)? {
            return Ok(());
        }
        timer.set(clock.now()?.as_micros() + POLL_US, 0)?;
        let bits = hub.wait_forever()?;
        presses.clear();
        if input.ready(bits) {
            // While the password is typed, Up and Down show or hide it and a hidden character must not double unseen
            let held: &[u16] = if pages.typing() { &[usage::BACKSPACE] } else { &usage::UP_DOWN };
            input.drain(|e| match e {
                Event::Key(k) if k.acts(held) => presses.push((k.code, k.text)),
                Event::FocusGained => pages.refocus(),
                Event::FocusLost | Event::Key(_) => {}
            })?;
        }
        if fired(bits, tick) {
            pages.poll(now_ms(&clock)?);
        }
        for (code, text) in presses.iter() {
            let Some(p) = press_of(code, text) else { continue };
            if step(&mut pages, &mut gfx, &mut surface, Some(p), now_ms(&clock)?)? {
                return Ok(());
            }
        }
    }
}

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
    fn iter(&self) -> impl Iterator<Item = (u16, u32)> + '_ {
        self.keys[..self.n].iter().copied()
    }
}

/// The list page and the channels page over one port (the list's).
struct Pages {
    list: WifiScreen<SystemPort<Sys>>,
    chan: AnalyserScreen,
    on_chan: bool,
}

impl Pages {
    fn refocus(&mut self) {
        if self.on_chan {
            self.chan.refocus()
        } else {
            self.list.refocus()
        }
    }
    fn typing(&mut self) -> bool {
        !self.on_chan && self.list.wifi().mode() == Mode::Entry
    }
    fn poll(&mut self, now: u32) {
        if self.on_chan {
            self.chan.poll(self.list.wifi().port(), now);
        } else {
            self.list.poll(now);
        }
    }
}

/// One frame of the page shown, with `press`: C on the list opens the channels page, Back there returns to the list.
/// True when Back left the list (the app ends).
fn step(
    p: &mut Pages,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    press: Option<Press>,
    now: u32,
) -> Result<bool> {
    if !p.on_chan {
        match press {
            Some(k) if opens(k) && p.list.wifi().mode() == Mode::List => {
                p.on_chan = true;
                p.chan.open(p.list.wifi().port(), now);
            }
            _ => return show(&mut p.list, gfx, surface, press, now),
        }
    }
    let mut back = false;
    let (chan, list) = (&mut p.chan, &mut p.list);
    present(gfx, surface, &mut |s| {
        let f = chan.frame(s, press, list.wifi().port(), now);
        back = f.exit;
        (f.damage, false)
    })?;
    if back {
        p.on_chan = false;
        p.list.refocus();
        return show(&mut p.list, gfx, surface, None, now);
    }
    Ok(false)
}

/// One frame with `press`; true when Back left the list (the app ends).
fn show(
    page: &mut WifiScreen<SystemPort<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    press: Option<Press>,
    now: u32,
) -> Result<bool> {
    let mut left = false;
    present(gfx, surface, &mut |s| {
        let f = page.frame(s, press, now);
        left = f.exit;
        (f.damage, false)
    })?;
    Ok(left)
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
