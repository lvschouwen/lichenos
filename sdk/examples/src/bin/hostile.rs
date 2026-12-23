//! The badge test of #967: an app that behaves as badly as it can towards what all apps share. Home and the services
//! have to keep running, with their screens, and the badge must not reset.
//!
//! It runs its modes in this order; a file `/sd/data/mode` with one of the names runs only that one. Each mode ends by
//! itself, nothing goes over the air or the network, and no file is written.
//!
//! | mode    | what it does                                          | what has to happen on the badge                    |
//! |---------|-------------------------------------------------------|----------------------------------------------------|
//! | `slots` | takes every connection, endpoint, timer and           | it gets its own share and no more; meanwhile       |
//! |         | notification it can get, and keeps them for 8 s       | another app can be opened from Home                |
//! | `flood` | makes core 0 work without a pause for 8 s             | keys answer at once, no reset by the watchdog      |
//! | `shm`   | makes, checks and drops 1 MiB of shared memory for    | as `flood`; every block it gets is zero            |
//! |         | 8 s                                                   |                                                    |
//! | `ends`  | ends with every connection it can have to the display | Home is on the screen again, complete, and answers |
//! |         | service in use                                        |                                                    |
//!
//! Each mode prints one line with its counts, and `slots`, `flood` and `shm` end with `hostile: RESULT PASS` or `FAIL`.
//! `ends` cannot judge itself: the screen does, and the service's log, which must not say that notices were lost.
#![no_std]
#![no_main]

use core::time::Duration;
use lichen_sdk::abi::calls::prot;
use lichen_sdk::abi::svc::id;
use lichen_sdk::fs::Fs;
use lichen_sdk::gfx::Gfx;
use lichen_sdk::handle::{Endpoint, Notify, Shm, Timer};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, println, Result, Sys};

const SPEC: Spec = Spec {
    name: "hostile",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::GFX, id::FS]),
    heap_max: 16 * 1024,
    shm_max: 1024 * 1024,
    handles: 16,
    cpu_permille: 400,
};
manifest!(SPEC);

const RUN_US: u64 = 8_000_000;
/// The kernel's limits for one process (docs/abi.md, "Objects").
const CONNECTIONS: usize = 10;
const ENDPOINTS: usize = 4;
const TIMERS: usize = 6;
const NOTIFICATIONS: usize = 8;

/// As many as `one` gives, 16 at most (the app's handles).
fn all<T>(mut one: impl FnMut() -> Result<T>) -> ([Option<T>; 16], usize) {
    let mut held = [const { None }; 16];
    let mut n = 0;
    for slot in held.iter_mut() {
        let Ok(v) = one() else { break };
        *slot = Some(v);
        n += 1;
    }
    (held, n)
}

fn slots(clock: Clock<Sys>) -> Result<bool> {
    let hold = || clock.sleep(Duration::from_micros(RUN_US / 4));
    let conns = {
        let (_held, n) = all(|| Gfx::connect(Sys));
        hold()?;
        n
    };
    let endpoints = {
        let (_held, n) = all(|| Endpoint::new(Sys));
        hold()?;
        n
    };
    let notes = {
        let (_held, n) = all(|| Notify::new(Sys));
        hold()?;
        n
    };
    let note = Notify::new(Sys)?;
    let timers = {
        let (_held, n) = all(|| Timer::new(&note, 1));
        hold()?;
        n
    };
    println!("hostile: slots connections={conns} endpoints={endpoints} notifications={notes} timers={timers}");
    Ok(conns <= CONNECTIONS && endpoints <= ENDPOINTS && notes <= NOTIFICATIONS && timers <= TIMERS)
}

fn flood(clock: Clock<Sys>) -> Result<bool> {
    let start = clock.now()?.as_micros();
    let (mut endpoints, mut conns, mut refused) = (0u32, 0u32, 0u32);
    // the cheap notices first (nothing to wait for), then connections, each heard by the service
    while clock.now()?.as_micros() < start + RUN_US / 2 {
        match Endpoint::new(Sys) {
            Ok(_) => endpoints += 1,
            Err(_) => refused += 1,
        }
    }
    while clock.now()?.as_micros() < start + RUN_US {
        match Gfx::connect(Sys) {
            Ok(_) => conns += 1,
            Err(_) => refused += 1,
        }
    }
    println!("hostile: flood endpoints={endpoints} connections={conns} refused={refused}");
    Ok(endpoints > 0 && conns > 0)
}

fn shm(clock: Clock<Sys>) -> Result<bool> {
    let start = clock.now()?.as_micros();
    let (mut made, mut refused, mut dirty, mut longest) = (0u32, 0u32, 0u32, 0u64);
    loop {
        let t0 = clock.now()?.as_micros();
        if t0 >= start + RUN_US {
            break;
        }
        let Ok(mut block) = Shm::new(Sys, 1 << 20) else {
            refused += 1;
            clock.sleep(Duration::from_millis(1))?;
            continue;
        };
        longest = longest.max(clock.now()?.as_micros() - t0);
        made += 1;
        let mut map = block.map(prot::ALL)?;
        for page in map.as_mut_slice().chunks_mut(4096) {
            dirty += page.iter().step_by(64).any(|&b| b != 0) as u32;
            page.fill(0xA5);
        }
    }
    println!("hostile: shm made={made} refused={refused} dirty_pages={dirty} longest_us={longest}");
    Ok(made > 0 && dirty == 0)
}

fn ends() {
    let (held, n) = all(|| Gfx::connect(Sys));
    println!("hostile: ends with connections={n}, look at Home now");
    // kept to the end: the kernel closes them after the process is gone
    core::mem::forget(held);
}

fn run() -> Result<()> {
    let clock = Clock(Sys);
    let mut buf = [0u8; 16];
    let n = Fs::connect(Sys).and_then(|mut fs| fs.read_file("/sd/data/mode", &mut buf)).unwrap_or(0);
    let only = core::str::from_utf8(buf.get(..n).unwrap_or(&[])).unwrap_or("").trim();
    let wanted = |mode: &str| only.is_empty() || only == mode;
    let mut ok = true;
    if wanted("slots") {
        ok &= slots(clock)?;
    }
    if wanted("flood") {
        ok &= flood(clock)?;
    }
    if wanted("shm") {
        ok &= shm(clock)?;
    }
    println!("hostile: RESULT {}", if ok { "PASS" } else { "FAIL" });
    if wanted("ends") {
        ends();
    }
    Ok(())
}

fn main(_: Args) -> Result<()> {
    run().inspect_err(|e| println!("hostile: RESULT FAIL ({e:?})"))
}
entry!(main);
