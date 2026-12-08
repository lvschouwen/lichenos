//! Home as an app image: the grid, the status strip, the launch request. The logic is in `lichen_home` (host-tested);
//! this is only the event loop over the SDK's gfx and input services.
#![no_std]
#![no_main]

use lichen_home::home::Focus;
use lichen_home::keys::ui_key;
use lichen_home::{Home, SdkPlatform};
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, Error, Result, Sys};
use lichen_ui::{Key, Surface};

const SPEC: Spec = Spec {
    name: "Home",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::GFX, id::INPUT, id::FS, id::SYSTEM, id::PROC]),
    heap_max: 16 * 1024,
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
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565)?;
    let granted = input.focus()?;
    let clock = lichen_sdk::time::Clock(Sys);
    let mut home = Home::new(SdkPlatform::connect(Sys));
    home.on_focus(granted);
    // Keys of one wake, in order (the queue is drained whole, none dropped); a full batch drops the rest.
    let mut keys = [None; KEYS];
    loop {
        draw(&mut home, &mut gfx, &mut surface, None)?;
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
            draw(&mut home, &mut gfx, &mut surface, key)?;
        }
        // A launch hands the keyboard to the child; an ended child hands it back.
        home.sync_focus(&mut InputFocus(&mut input));
    }
}

struct InputFocus<'a>(&'a mut Input<Sys>);
impl Focus for InputFocus<'_> {
    fn focus(&mut self) -> Result<bool> {
        self.0.focus()
    }
    fn unfocus(&mut self) -> Result<()> {
        self.0.unfocus()
    }
}

fn draw(
    home: &mut Home<SdkPlatform<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    key: Option<Key>,
) -> Result<()> {
    if !home.visible() {
        return Ok(());
    }
    let ((w, h), stride) = (surface.size(), surface.stride());
    let mut map = surface.map()?;
    // SAFETY: RGB565 pixels are little-endian u16 and the mapping is page aligned, so no byte is left over.
    let (head, px, _) = unsafe { map.as_mut_slice().align_to_mut::<u16>() };
    if !head.is_empty() {
        return Err(Error::INVAL);
    }
    let mut ui = Surface::new(px, w as u32, h as u32, stride / 2).ok_or(Error::INVAL)?;
    let out = home.frame(&mut ui, key);
    drop(map);
    if let Some(d) = out.damage {
        gfx.damage(surface, lichen_sdk::gfx::Rect { x: d.x as u16, y: d.y as u16, w: d.w as u16, h: d.h as u16 })?;
        gfx.present(surface)?;
    }
    Ok(())
}
entry!(main);
