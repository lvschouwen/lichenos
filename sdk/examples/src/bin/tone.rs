//! Sound (#874): a few effects over a loop that gets louder (`Sounds`), then two seconds of a 440 Hz sine, made sample by
//! sample and written as a stream (`Audio`). It has a small surface, since only the app in front is heard, and it prints what
//! the service answers, so on a badge without sound output it says why there is none.
#![no_std]
#![no_main]

use core::time::Duration;
use lichen_sdk::abi::svc::id;
use lichen_sdk::audio::{Audio, Sound, Sounds, Tone, Wave, RATE_OUT};
use lichen_sdk::events::Hub;
use lichen_sdk::gfx::{rgb565, Gfx, PanelPixels, PixelFormat, Surface};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::time::{micros, Clock};
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "tone",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::GFX, id::AUDIO]),
    heap_max: 16 * 1024,
    shm_max: 256 * 1024,
    handles: 16,
    cpu_permille: 200,
};
manifest!(SPEC);

const ENGINE: Sound = Sound::Tones(&[Tone::new(Wave::Saw, 55, 200)]);
const JUMP: Sound = Sound::Tones(&[Tone::new(Wave::Square, 300, 120).slide(900)]);
const COIN: Sound = Sound::Tones(&[Tone::new(Wave::Pulse, 988, 60), Tone::new(Wave::Pulse, 1319, 180).decay()]);
const BOOM: Sound = Sound::Tones(&[Tone::new(Wave::Noise, 3000, 250).slide(200).decay()]);

const SINE_HZ: u32 = 440;
const SINE_MS: u32 = 2000;
/// 2 pi 440 / 48000 in 1/2^30: how far the point below turns in one sample.
const TURN: i64 = 61_843_089;

fn main(_: Args) -> Result<()> {
    let mut gfx = Gfx::connect(Sys)?;
    let surface = screen(&mut gfx)?;
    effects()?;
    let r = sine();
    if let Err(e) = r {
        println!("tone: no stream, {}", why(e));
    }
    gfx.release(surface)
}

/// Something to be in front with.
fn screen(gfx: &mut Gfx) -> Result<Surface> {
    let mut surface = gfx.create_surface(240, 240, PixelFormat::Rgb565Panel)?;
    {
        let ((w, h), rect) = (surface.size(), surface.rect());
        let mut map = surface.map()?;
        let mut px = PanelPixels::new(map.as_u16_mut()?, w, h).ok_or(Error::INVAL)?;
        px.fill_rect(rect, rgb565(32, 160, 96));
    }
    gfx.damage(&surface, surface.rect())?;
    gfx.present(&surface)?;
    Ok(surface)
}

fn why(e: Error) -> &'static str {
    match e {
        Error::NOENT => "there is no audio service",
        Error::NODEV => "there is no sound output",
        _ => e.name(),
    }
}

/// Plays on for a second, queueing what is due.
fn a_second(sounds: &mut Sounds) -> Result<()> {
    let clock = Clock(Sys);
    let end = clock.now()?.after(Duration::from_secs(1));
    loop {
        let left = micros(end.duration_since(clock.now()?));
        if left == 0 {
            return Ok(());
        }
        let due = sounds.tick().map_or(left, u64::from);
        clock.sleep(Duration::from_micros(left.min(due)))?;
    }
}

fn effects() -> Result<()> {
    let mut sounds = Sounds::new(Sys);
    let engine = sounds.play_loop(&ENGINE, 10);
    for (name, sound, engine_volume) in [("jump", JUMP, 20), ("coin", COIN, 30), ("boom", BOOM, 40)] {
        println!("tone: {name}");
        sounds.set_volume(engine, engine_volume);
        sounds.play(&sound, 60);
        a_second(&mut sounds)?;
    }
    sounds.stop(engine);
    println!("tone: effects {}", sounds.last_error().map_or("played", why));
    Ok(())
}

/// A sine as a stream: the samples are made when the service says that there is room.
fn sine() -> Result<()> {
    let mut hub = Hub::new(Sys)?;
    let mut audio = Audio::connect_with(Sys, &mut hub)?;
    let info = audio.info()?;
    println!("tone: output {}, heard {}, {} streams free", info.present, info.audible, info.free);
    let stream = audio.open(RATE_OUT, 60)?;
    // a point on a circle, turned a little for every sample; its height is the sine
    let (mut x, mut y) = (24_000i64 << 15, 0i64);
    let mut left = (RATE_OUT * SINE_MS / 1000) as usize;
    let mut part = [0i16; 240];
    let mut gaps = 0;
    while left > 0 {
        // only what fits is made: a sample that was made and not queued would be a step in the sound
        while left > 0 && audio.room(&stream)? >= part.len() {
            let n = left.min(part.len());
            for p in &mut part[..n] {
                x -= (y * TURN) >> 30;
                y += (x * TURN) >> 30;
                *p = (y >> 15) as i16;
            }
            audio.write(&stream, &part[..n])?;
            left -= n;
        }
        if left > 0 && audio.ready(hub.wait(1_000_000)?) {
            gaps += u32::from(audio.events()?.dry(&stream));
        }
    }
    audio.finish(&stream)?;
    let mut ended = false;
    for _ in 0..10 {
        ended = ended || audio.ready(hub.wait(100_000)?) && audio.events()?.ended(&stream);
    }
    println!("tone: {SINE_HZ} Hz for {SINE_MS} ms, {gaps} gaps, ended {ended}");
    audio.close(stream)
}
entry!(main);
