//! A graphical app: a surface, a colour that changes on a timer, any key quits.
#![no_std]
#![no_main]

use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{rgb565, Gfx, PanelPixels, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "graphical",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::GFX, id::INPUT]),
    heap_max: 32 * 1024,
    shm_max: 1024 * 1024,
    handles: 16,
    cpu_permille: 200,
};
manifest!(SPEC);

const FRAME_US: u64 = 33_333;

fn main(_: Args) -> Result<()> {
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let (timer, tick) = hub.timer()?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    input.focus()?;

    let clock = lichen_sdk::time::Clock(Sys);
    let mut hue: u8 = 0;
    let mut quit = false;
    while !quit {
        {
            let ((w, h), rect) = (surface.size(), surface.rect());
            let mut map = surface.map()?;
            let mut px = PanelPixels::new(map.as_u16_mut()?, w, h).ok_or(Error::INVAL)?;
            px.fill_rect(rect, rgb565(hue, 255 - hue, 128));
        }
        gfx.damage(&surface, surface.rect())?;
        gfx.present(&surface)?;
        timer.set(clock.now()?.as_micros() + FRAME_US, 0)?;
        let bits = hub.wait_forever()?;
        if input.ready(bits) {
            input.drain(|e| quit |= matches!(e, Event::Key(k) if k.action == KeyAction::Down))?;
        }
        if fired(bits, tick) {
            hue = hue.wrapping_add(3);
        }
    }
    gfx.release(surface)?;
    println!("graphical: done");
    Ok::<(), Error>(())
}
entry!(main);
