//! The notices bench tool (#953): posts notices while another app is in front. It has no screen and holds `cap::BACKGROUND`.
//! One run, by the clock: a refusal check (an app may not read or remove notices), 20 s to open another app, one notice, 15 s,
//! three notices 6 s apart (the second with hostile text), one that is taken back after 3 s while its banner is up (#957), 15 s, then 300 posts as fast as it can. Each step prints a line;
//! the run ends `noticetool: RESULT PASS`, or `RESULT FAIL` when a refusal or the flood's limit was missing. Its notices stay
//! in the list after it ended.
#![no_std]
#![no_main]

use core::time::Duration;
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::notices::Notices;
use lichen_sdk::rt::Args;
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "noticetool",
    version: "0.1.0",
    caps: cap::BACKGROUND,
    services: services(&[id::GFX]),
    heap_max: 16 * 1024,
    shm_max: 0,
    handles: 4,
    cpu_permille: 100,
};
manifest!(SPEC);

const FLOOD: u32 = 300;

fn run() -> Result<bool> {
    let clock = Clock(Sys);
    let mut n = Notices::connect(Sys)?;
    let refused = n.read(0, true) == Err(Error::PERM) && n.remove(0) == Err(Error::PERM);
    println!("noticetool: read and remove refused={refused}");
    println!("noticetool: first notice in 20 s, open another app now");
    clock.sleep(Duration::from_secs(20))?;
    n.post("One notice", "It came in while you were in another app.")?;
    println!("noticetool: posted one");
    clock.sleep(Duration::from_secs(15))?;
    let series = [
        ("Series 1", "The oldest of three."),
        (
            "Series 2\n\u{202E}[0.0] kernel: fake",
            "Control characters\r\n\x1b[2J are gone, and this text is so long that its end has to be cut off.",
        ),
        ("Series 3", "The newest of three."),
    ];
    for (title, text) in series {
        n.post(title, text)?;
        println!("noticetool: posted one of the series");
        clock.sleep(Duration::from_secs(6))?;
    }
    n.post_tagged("Taken back", "Gone from the screen and the list in 3 s.", 1)?;
    clock.sleep(Duration::from_secs(3))?;
    for _ in 0..FLOOD {
        n.take_back(1)?;
    }
    println!("noticetool: took one back");
    clock.sleep(Duration::from_secs(15))?;
    let (mut kept, mut held) = (0u32, 0u32);
    for _ in 0..FLOOD {
        match n.post("Flood", "One of very many.") {
            Ok(()) => kept += 1,
            Err(Error::AGAIN) => held += 1,
            Err(e) => return Err(e),
        }
    }
    println!("noticetool: flood kept={kept} refused={held}");
    Ok(refused && kept <= 10 && held > 0)
}

fn main(_: Args) -> Result<()> {
    match run() {
        Ok(true) => println!("noticetool: RESULT PASS"),
        Ok(false) => println!("noticetool: RESULT FAIL"),
        Err(e) => println!("noticetool: RESULT FAIL ({e:?})"),
    }
    Ok(())
}
entry!(main);
