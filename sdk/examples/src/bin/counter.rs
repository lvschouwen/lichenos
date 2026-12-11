//! An app to install on the card (#634): it counts its launches in its private data directory, shows a colour that
//! follows the count, and quits on any key.
//!
//! `/sd/data` is the app's own directory (the card's `/data/counter`); it cannot name any other.
#![no_std]
#![no_main]

use lichen_sdk::abi::svc::id;
use lichen_sdk::events::Hub;
use lichen_sdk::fs::Fs;
use lichen_sdk::gfx::{rgb565, Gfx, PanelPixels, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "counter",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::FS, id::GFX, id::INPUT]),
    heap_max: 32 * 1024,
    shm_max: 1024 * 1024,
    handles: 16,
    cpu_permille: 100,
};
manifest!(SPEC);

const COUNT: &str = "/sd/data/count";

/// One more than the stored count (1 when there is none), stored.
fn count_up() -> Result<u32> {
    let mut fs = Fs::connect(Sys)?;
    let mut buf = [0u8; 4];
    let n = match fs.read_file(COUNT, &mut buf) {
        Ok(4) => u32::from_le_bytes(buf).wrapping_add(1),
        Ok(_) | Err(Error::NOENT) => 1,
        Err(e) => return Err(e),
    };
    fs.write_file(COUNT, &n.to_le_bytes())?;
    Ok(n)
}

fn main(_: Args) -> Result<()> {
    let n = count_up()?;
    println!("counter: launch {n}");
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    input.focus()?;
    {
        let ((w, h), rect) = (surface.size(), surface.rect());
        let mut map = surface.map()?;
        let mut px = PanelPixels::new(map.as_u16_mut()?, w, h).ok_or(Error::INVAL)?;
        let hue = (n % 8) as u8 * 32;
        px.fill_rect(rect, rgb565(hue, 255 - hue, 128));
    }
    gfx.damage(&surface, surface.rect())?;
    gfx.present(&surface)?;
    let mut quit = false;
    while !quit {
        let bits = hub.wait_forever()?;
        if input.ready(bits) {
            input.drain(|e| quit |= matches!(e, Event::Key(k) if k.action == KeyAction::Down))?;
        }
    }
    gfx.release(surface)?;
    println!("counter: done");
    Ok(())
}
entry!(main);
