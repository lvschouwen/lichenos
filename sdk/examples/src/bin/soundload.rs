//! The bench app for sound under load (#874): ten seconds of a stream while the app draws the whole screen without a pause.
//! It never sleeps and never waits for a frame, so the audio service gets the CPU only because the scheduler gives it.
//! At the end the app prints whether its own stream ran dry (`gaps`, this app's fault: `feed_us` is the longest time
//! between two feeds, and the ring holds 85 ms); the audio service prints how many blocks came late (the row's figure).
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use lichen_sdk::abi::svc::id;
use lichen_sdk::audio::{Audio, Stream, RATE_OUT};
use lichen_sdk::events::Hub;
use lichen_sdk::gfx::{rgb565, Gfx, Palette, PanelPixels, PixelFormat, Surface};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "soundload",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::GFX, id::AUDIO]),
    heap_max: 32 * 1024,
    shm_max: 1200 * 1024,
    handles: 16,
    // the most an app from the card gets (abi `SD_LIMITS`): the load is the point
    cpu_permille: 500,
};
manifest!(SPEC);

const SECONDS: u32 = 10;
const PANEL: u16 = 720;
/// The screen is drawn in bands with a feed between them, each a picture of `WIDTH` x `ROWS` at `SCALE`.
const SCALE: usize = 3;
const WIDTH: usize = PANEL as usize / SCALE;
const BANDS: usize = 4;
const ROWS: usize = WIDTH / BANDS;

/// The stream and what is left to write.
struct Feed {
    audio: Audio,
    stream: Stream,
    left: usize,
    phase: u32,
    gaps: u32,
    last: u64,
    longest: u64,
}

impl Feed {
    fn open(hub: &mut Hub) -> Result<Self> {
        let mut audio = Audio::connect_with(Sys, hub)?;
        let stream = audio.open(RATE_OUT, 60)?;
        let last = now()?;
        Ok(Feed { audio, stream, left: (RATE_OUT * SECONDS) as usize, phase: 0, gaps: 0, last, longest: 0 })
    }

    /// Writes what fits: a 440 Hz triangle.
    fn feed(&mut self) -> Result<()> {
        let start = now()?;
        self.longest = self.longest.max(start - self.last);
        self.last = start;
        let mut part = [0i16; 240];
        while self.left > 0 && self.audio.room(&self.stream)? >= part.len() {
            let n = self.left.min(part.len());
            for p in &mut part[..n] {
                self.phase = (self.phase + 440) % RATE_OUT;
                let up = self.phase.min(RATE_OUT - self.phase) as i32; // 0..=24000 and back
                *p = (up * 2 - 24_000) as i16;
            }
            self.audio.write(&self.stream, &part[..n])?;
            self.left -= n;
        }
        Ok(())
    }

    /// Looks without waiting whether the stream ran dry.
    fn look(&mut self, hub: &Hub) -> Result<()> {
        if self.audio.ready(hub.wait(0)?) {
            self.gaps += u32::from(self.audio.events()?.dry(&self.stream));
        }
        Ok(())
    }
}

fn now() -> Result<u64> {
    Ok(Clock(Sys).now()?.as_micros())
}

fn colours(n: u8) -> Palette {
    let mut p = Palette::grey();
    for (i, c) in (0u8..=255).zip(p.0.iter_mut()) {
        let v = i.wrapping_add(n);
        *c = rgb565(v, 128, 255 - v);
    }
    p
}

/// One band of frame `n`.
fn band(surface: &mut Surface, picture: &[u8], n: u8, band: usize) -> Result<()> {
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    let mut px = PanelPixels::new(map.as_u16_mut()?, w, h).ok_or(Error::INVAL)?;
    px.blit_l8_scaled(picture, WIDTH, ROWS, &colours(n), 0, (band * ROWS * SCALE) as i32, SCALE, None);
    Ok(())
}

fn main(_: Args) -> Result<()> {
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut surface = gfx.create_surface(PANEL, PANEL, PixelFormat::Rgb565Panel)?;
    let picture: Vec<u8> = (0..WIDTH * ROWS).map(|i| (i % WIDTH + i / WIDTH) as u8).collect();
    // in front before the first sample: a stream of an app that is not is held
    gfx.damage(&surface, surface.rect())?;
    gfx.present(&surface)?;
    let mut feed = Feed::open(&mut hub)?;
    let (start, mut frames) = (now()?, 0u32);
    while feed.left > 0 {
        for b in 0..BANDS {
            feed.feed()?;
            band(&mut surface, &picture, frames as u8, b)?;
        }
        feed.look(&hub)?;
        gfx.damage(&surface, surface.rect())?;
        gfx.present(&surface)?;
        frames += 1;
    }
    let ms = (now()? - start) / 1000;
    println!("soundload: {SECONDS} s of sound in {ms} ms, frames={frames} gaps={} feed_us={}", feed.gaps, feed.longest);
    let Feed { mut audio, stream, .. } = feed;
    audio.finish(&stream)?;
    for _ in 0..10 {
        if audio.ready(hub.wait(100_000)?) && audio.events()?.ended(&stream) {
            break;
        }
    }
    audio.close(stream)?;
    gfx.release(surface)
}
entry!(main);
