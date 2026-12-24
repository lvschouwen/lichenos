//! The bench app for games (#876): a moving 320x200 palette picture, drawn at twice its size and paced by `PresentDone`,
//! as a game does it. Every 5 s it prints how many frames a second reached the panel, what a frame cost the app
//! (`draw_us`) and how long it then waited for it to be done (`wait_us`: the compositor's part and the panel's); any key
//! quits. The picture moves by its palette, so the figures hold the way to the panel and no game logic.
//!
//! It starts with one line about a screen at rest (`PERF gfx.next_change`): how long its first whole picture took from the
//! present to `PresentDone`, and then two small changes, each after a pause. The first of them also paints what the
//! compositor's other buffer missed (`docs/abi.md`, "A change is painted once"), the second only itself.
//!
//! One wait serves the frames, the keys and the report: nothing here asks on a timer. A frame that never comes back
//! shows as `fps=0.00`. When the graphics service ends, the app goes on without a surface and makes a new one as soon as
//! the service is back.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::time::Duration;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{rgb565, Event, Gfx, Palette, PanelPixels, PixelFormat, Rect, Surface};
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
    heap_max: 2 * 1024 * 1024, // a block of its own: the frame does not fit beside the stack in the 64 KiB data place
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
/// The small change of the start: about a letter.
const SMALL: Rect = Rect { x: 0, y: 0, w: 16, h: 16 };
/// Long enough for every flip before it to have landed.
const PAUSE: Duration = Duration::from_millis(100);

/// What happened since the last report.
#[derive(Default)]
struct Stats {
    frames: u64,
    draw_us: u64,
    /// From a picture drawn to its `PresentDone`.
    wait_us: u64,
}

impl Stats {
    fn report(&self, elapsed_us: u64) {
        let fps = self.frames * 100_000_000 / elapsed_us.max(1);
        let each = |us: u64| us / self.frames.max(1);
        let (draw, wait) = (each(self.draw_us), each(self.wait_us));
        let (whole, cents) = (fps / 100, fps % 100);
        println!("PERF gfx.game_fps fps={whole}.{cents:02} draw_us={draw} wait_us={wait} frames={}", self.frames);
    }
}

/// The changes the app starts with: a whole picture and two small ones.
#[derive(Default)]
struct Start {
    took_us: [u64; 3],
    done: usize,
}

impl Start {
    /// Whether the next change is a small one after a pause.
    fn small(&self) -> bool {
        (1..self.took_us.len()).contains(&self.done)
    }
    /// A change took `us` to be done. True when it was the last of them, and the line is out.
    fn took(&mut self, us: u64) -> bool {
        let Some(t) = self.took_us.get_mut(self.done) else { return false };
        *t = us;
        self.done += 1;
        let [whole, first, second] = self.took_us;
        let last = self.done == self.took_us.len();
        if last {
            println!("PERF gfx.next_change whole_us={whole} first_us={first} second_us={second}");
        }
        last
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

/// A surface whose finished frames are told, with the keys going to it.
fn open(gfx: &mut Gfx, input: &mut Input) -> Result<Surface> {
    let surface = gfx.create_surface((WIDTH * SCALE) as u16, (HEIGHT * SCALE) as u16, PixelFormat::Rgb565Panel)?;
    gfx.subscribe_present_done(&surface, true)?;
    input.focus()?;
    Ok(surface)
}

/// None when the graphics connection is gone, and the surface with it: the hub's wait then ends by itself when it is time
/// to try again (`Gfx::connect_with`). Any other error ends the app.
fn unless_lost<T>(gfx: &Gfx, r: Result<T>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(_) if !gfx.is_connected() => Ok(None),
        Err(e) => Err(e),
    }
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
    let clock = Clock(Sys);
    let picture = picture();
    let mut since = clock.now()?.as_micros();
    timer.set(since + u64::from(REPORT_US), REPORT_US)?;
    let (mut stats, mut n) = (Stats::default(), 0u8);
    let (mut next, mut quit) = (false, false);
    let (mut drawn, mut begin) = (since, Start::default());
    let mut surface = None;
    while !quit {
        if surface.is_none() {
            let opened = open(&mut gfx, &mut input);
            surface = unless_lost(&gfx, opened)?;
            next = surface.is_some();
        }
        if let Some(s) = surface.as_mut().filter(|_| next) {
            let start = clock.now()?.as_micros();
            let changed = if begin.small() {
                clock.sleep(PAUSE)?;
                SMALL
            } else {
                draw(s, &picture, n)?;
                s.rect()
            };
            drawn = clock.now()?.as_micros();
            stats.draw_us += drawn - start;
            let shown = gfx.damage(s, changed).and_then(|()| gfx.present(s));
            (n, next) = (n.wrapping_add(1), false);
            if unless_lost(&gfx, shown)?.is_none() {
                surface = None;
            }
        }
        let bits = hub.wait_forever()?;
        if gfx.ready(bits) {
            let pulled = gfx.drain(|e| match e {
                Event::PresentDone { .. } => (next, stats.frames) = (true, stats.frames + 1),
                Event::Close { .. } => quit = true,
                Event::Configure { .. } => {}
            });
            if unless_lost(&gfx, pulled)?.is_none() {
                surface = None;
            }
            if next {
                let now = clock.now()?.as_micros();
                stats.wait_us += now - drawn;
                if begin.took(now - drawn) {
                    // the frame rate counts from here
                    (stats, since) = (Stats::default(), now);
                }
            }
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
    if let Some(s) = surface {
        let released = gfx.release(s);
        unless_lost(&gfx, released)?;
    }
    println!("framerate: done");
    Ok(())
}
entry!(main);
