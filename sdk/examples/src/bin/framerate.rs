//! The bench app for games (#876): a moving 320x200 palette picture, drawn at twice its size and paced by `PresentDone`,
//! as a game does it. Every 5 s it prints how many frames a second reached the panel and what a frame cost the app; any
//! key quits. The picture moves by its palette, so the figures hold the way to the panel and no game logic.
//!
//! One wait serves the frames, the keys and the report: nothing here asks on a timer. A frame that never comes back
//! shows as `fps=0.00`.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{rgb565, Event, Gfx, Palette, PanelPixels, PixelFormat, Surface};
use lichen_sdk::input::{self, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "framerate",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::GFX, id::INPUT]),
    heap_max: 128 * 1024,
    shm_max: 1024 * 1024,
    handles: 16,
    // the most an app from the card gets (abi `SD_LIMITS`): what a game would ask for
    cpu_permille: 500,
};
manifest!(SPEC);

const WIDTH: usize = 320;
const HEIGHT: usize = 200;
const SCALE: usize = 2;
const REPORT_US: u32 = 5_000_000;

/// What happened since the last report.
#[derive(Default)]
struct Stats {
    frames: u64,
    draw_us: u64,
}

impl Stats {
    fn report(&self, elapsed_us: u64) {
        let fps = self.frames * 100_000_000 / elapsed_us.max(1);
        let draw = self.draw_us / self.frames.max(1);
        println!("PERF gfx.game_fps fps={}.{:02} draw_us={draw} frames={}", fps / 100, fps % 100, self.frames);
    }
}

/// Diagonal bands of all 256 indices.
fn picture() -> Vec<u8> {
    (0..WIDTH * HEIGHT).map(|i| (i % WIDTH + i / WIDTH) as u8).collect()
}

/// The colours of frame `n`: every index one step on from the frame before.
fn colours(n: u8) -> Palette {
    let mut p = Palette::grey();
    for (i, c) in (0u8..=255).zip(p.0.iter_mut()) {
        let v = i.wrapping_add(n);
        *c = rgb565(v, 255 - v, 128);
    }
    p
}

fn draw(surface: &mut Surface, picture: &[u8], n: u8) -> Result<()> {
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let mut px = PanelPixels::new(map.as_u16_mut()?, w, h).ok_or(Error::INVAL)?;
    px.blit_l8_scaled(picture, WIDTH, HEIGHT, &colours(n), 0, 0, SCALE, None);
    Ok(())
}

fn main(_: Args) -> Result<()> {
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect_with(Sys, &mut hub)?;
    if !gfx.signals() {
        println!("framerate: this kernel does not signal a finished frame");
        return Err(Error::NOSYS);
    }
    let mut input = Input::connect(Sys, &mut hub)?;
    let (timer, tick) = hub.timer()?;
    let mut surface = gfx.create_surface((WIDTH * SCALE) as u16, (HEIGHT * SCALE) as u16, PixelFormat::Rgb565Panel)?;
    gfx.subscribe_present_done(&surface, true)?;
    input.focus()?;

    let clock = Clock(Sys);
    let picture = picture();
    let mut since = clock.now()?.as_micros();
    timer.set(since + u64::from(REPORT_US), REPORT_US)?;
    let (mut stats, mut n) = (Stats::default(), 0u8);
    let (mut next, mut quit) = (true, false);
    while !quit {
        if next {
            let start = clock.now()?.as_micros();
            draw(&mut surface, &picture, n)?;
            stats.draw_us += clock.now()?.as_micros() - start;
            gfx.damage(&surface, surface.rect())?;
            gfx.present(&surface)?;
            (n, next) = (n.wrapping_add(1), false);
        }
        let bits = hub.wait_forever()?;
        if gfx.ready(bits) {
            gfx.drain(|e| match e {
                Event::PresentDone { .. } => (next, stats.frames) = (true, stats.frames + 1),
                Event::Close { .. } => quit = true,
                Event::Configure { .. } => {}
            })?;
        }
        if input.ready(bits) {
            input.drain(|e| quit |= matches!(e, input::Event::Key(k) if k.action == KeyAction::Down))?;
        }
        if fired(bits, tick) {
            let now = clock.now()?.as_micros();
            stats.report(now - since);
            (stats, since) = (Stats::default(), now);
        }
    }
    gfx.release(surface)?;
    println!("framerate: done");
    Ok(())
}
entry!(main);
