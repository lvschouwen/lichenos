//! The bench app for the SD card (#830): writes a file of 4 MB into the app's own directory, reads it back and compares it,
//! three times, and prints for each how many KB a second an app gets and the longest single call:
//! `PERF fs.app_file round=1 write_kbs=.. write_max_us=.. read_kbs=.. read_max_us=..`. The file is removed at the end.
//!
//! These are an app's figures: `fs::IO_MAX` bytes a request, so the way through the file service is in them, and not
//! only the card. The time of the write includes the close, after which the file is on the card.
#![no_std]
#![no_main]

use lichen_sdk::abi::err;
use lichen_sdk::abi::svc::id;
use lichen_sdk::fs::{open, FileId, Fs};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::time::{micros, Clock};
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "cardspeed",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::FS]),
    heap_max: 0,
    shm_max: 0,
    handles: 8,
    // the most an app from the card gets (abi `SD_LIMITS`)
    cpu_permille: 500,
};
manifest!(SPEC);

const PATH: &str = "/sd/data/cardspeed.bin";
const LEN: usize = 4 << 20;
const PIECE: usize = 4096;
const ROUNDS: u32 = 3;

/// Block `i` of round `round`: no two alike, so that a block in the wrong place shows.
fn fill(buf: &mut [u8; PIECE], round: u32, i: u32) {
    for (word, at) in buf.as_chunks_mut::<4>().0.iter_mut().zip(0u32..) {
        *word = (i << 10 | at).wrapping_mul(0x9E37_79B1).wrapping_add(round).to_le_bytes();
    }
}

/// The time of a whole pass, and of its longest call.
struct Took {
    all_us: u64,
    max_us: u64,
}

impl Took {
    fn kbs(&self) -> u64 {
        LEN as u64 * 1_000_000 / 1024 / self.all_us.max(1)
    }
}

/// `piece` for every block of the file, and then the close, on the clock. The file is closed whatever happens.
fn pass(fs: &mut Fs, f: FileId, mut piece: impl FnMut(&mut Fs, u32) -> Result<()>) -> Result<Took> {
    let clock = Clock(Sys);
    let start = clock.now()?;
    let (mut last, mut max_us) = (start, 0);
    let mut lap = || -> Result<()> {
        let now = clock.now()?;
        max_us = max_us.max(micros(now.duration_since(last)));
        last = now;
        Ok(())
    };
    let mut done = Ok(());
    for i in 0..(LEN / PIECE) as u32 {
        done = piece(fs, i).and_then(|()| lap());
        if done.is_err() {
            break;
        }
    }
    let closed = fs.close(f);
    done.and(closed)?;
    lap()?;
    Ok(Took { all_us: micros(last.duration_since(start)), max_us })
}

fn round(fs: &mut Fs, n: u32) -> Result<()> {
    let (mut want, mut got) = ([0u8; PIECE], [0u8; PIECE]);
    let f = fs.open(PATH, open::WRITE | open::CREATE | open::TRUNC)?;
    let w = pass(fs, f, |fs, i| {
        fill(&mut want, n, i);
        fs.write_all(f, &want)
    })?;
    let f = fs.open(PATH, open::READ)?;
    let r = pass(fs, f, |fs, i| {
        fill(&mut want, n, i);
        let len = fs.read_to_end(f, &mut got)?;
        if len == PIECE && got == want {
            Ok(())
        } else {
            Err(Error(err::EIO))
        }
    })?;
    println!(
        "PERF fs.app_file round={n} write_kbs={} write_max_us={} read_kbs={} read_max_us={}",
        w.kbs(),
        w.max_us,
        r.kbs(),
        r.max_us
    );
    Ok(())
}

fn main(_: Args) -> Result<()> {
    let mut fs = Fs::connect(Sys)?;
    let done = (1..=ROUNDS).try_for_each(|n| round(&mut fs, n));
    let removed = fs.remove(PATH);
    done.and(removed)
}
entry!(main);
