//! Home as an app image: the grid, the status strip, the launch request. The logic is in `lichen_home` (host-tested);
//! this is only the event loop over the SDK's gfx and input services.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_home::home::Focus;
use lichen_home::keys::ui_key;
use lichen_home::present::render;
use lichen_home::{Home, SdkPlatform};
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{Gfx, PanelPixels, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, Error, Result, Sys};
use lichen_ui::Key;

const SPEC: Spec = Spec {
    name: "Home",
    version: "0.1.0",
    // the shell: raises a launched child's surface and gives it the focus (gfx FOCUS)
    caps: lichen_sdk::abi::manifest::cap::SHELL,
    services: services(&[id::GFX, id::INPUT, id::FS, id::SYSTEM, id::PROC]),
    // the upright staging picture of one screen (720 x 720 x 2) and room for the rest
    heap_max: 1280 * 1024,
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 200,
};
manifest!(SPEC);

/// How often the SD card and battery are looked at again.
const KEYS: usize = 8;
const REFRESH_US: u64 = 2_000_000;

fn main(_: Args) -> Result<()> {
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let (timer, tick) = hub.timer()?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    let granted = input.focus()?;
    let clock = lichen_sdk::time::Clock(Sys);
    let mut home = Home::new(SdkPlatform::connect(Sys));
    let mut stage = alloc::vec![0u16; info.width as usize * info.height as usize];
    home.on_focus(granted);
    // Keys of one wake, in order (the queue is drained whole, none dropped); a full batch drops the rest.
    let mut keys = [None; KEYS];
    loop {
        draw(&mut home, &mut gfx, &mut surface, &mut stage, None)?;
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
                Event::FocusGained => home.on_focus(true),
                Event::FocusLost => home.on_focus(false),
                Event::Key(_) => {}
            })?;
        }
        if fired(bits, tick) {
            home.refresh();
        }
        home.poll_child();
        for key in keys[..n].iter().copied() {
            draw(&mut home, &mut gfx, &mut surface, &mut stage, key)?;
        }
        // A launch hands the keyboard to the child; an ended child hands it back.
        home.sync_focus(&mut ShellFocus { input: &mut input, gfx: &mut gfx });
    }
}

/// The hand-over seams over the real services: keys through the input service, the screen through gfx.
struct ShellFocus<'a> {
    input: &'a mut Input<Sys>,
    gfx: &'a mut Gfx,
}
impl Focus for ShellFocus<'_> {
    fn focus(&mut self) -> Result<bool> {
        self.input.focus()
    }
    fn unfocus(&mut self) -> Result<()> {
        self.input.unfocus()
    }
    fn raise(&mut self, pid: u32) -> Result<()> {
        self.gfx.focus(pid)
    }
}

fn draw(
    home: &mut Home<SdkPlatform<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    stage: &mut [u16],
    key: Option<Key>,
) -> Result<()> {
    if !home.visible() {
        return Ok(());
    }
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let mut panel = PanelPixels::new(map.as_u16_mut()?, w, h).ok_or(Error::INVAL)?;
    let damage = render(home, stage, &mut panel, key);
    drop(map);
    if let Some(d) = damage {
        gfx.damage(surface, d)?;
        gfx.present(surface)?;
    }
    Ok(())
}
entry!(main);
