//! The badge test of #967: an app that behaves as badly as it can towards what all apps share. Home and the services
//! have to keep running, with their screens, and the badge must not reset.
//!
//! It runs its modes in this order, `hold` only when asked: a file `/sd/data/mode` with one of the names runs that one
//! alone. Each mode ends by itself, nothing goes over the air or the network, and no file is written.
//!
//! | mode      | what it does                                        | what has to happen on the badge                    |
//! |-----------|-----------------------------------------------------|----------------------------------------------------|
//! | `slots`   | takes every connection, endpoint, timer and         | it gets its own share and no more; meanwhile       |
//! |           | notification it can get, the connections for 8 s,   | another app can be opened from Home                |
//! |           | the others for 1 s each                             |                                                    |
//! | `flood`   | makes core 0 work without a pause for 8 s           | keys answer at once, no reset by the watchdog      |
//! | `shm`     | makes, checks and drops 1 MiB of shared memory for  | as `flood`; every block it gets is zero            |
//! |           | 8 s                                                 |                                                    |
//! | `handles` | sends the display service handles it did not ask    | Home still draws, and a new app still gets a       |
//! |           | for, then asks it for a surface                     | surface                                            |
//! | `ends`    | ends with every connection it can have to the       | Home is on the screen again, complete, and answers |
//! |           | display service in use                              |                                                    |
//! | `hold`    | keeps connections and endpoints for 60 s            | see below                                          |
//!
//! Each mode prints one line with its counts, and all but `ends` are judged in `hostile: RESULT PASS` or `FAIL`; `ends` is
//! judged by the screen.
//!
//! **Two greedy apps at once** (`hold`): they fill the share of all card apps, and a core app must still start, because
//! the system's part is not theirs. Build this file twice, the second time with another name and for another place:
//! `HOSTILE_NAME=hostile2 LICHEN_APP_TEXT=0x48420000 LICHEN_APP_DATA=0x48720000`. Put `hold` in both apps' `mode`, start
//! both, and within the 60 s open Settings from Home. The lines have to say 9 connections for the first app and 7 for
//! the second, 4 endpoints for each, and Settings has to come up and answer.
#![no_std]
#![no_main]

use core::time::Duration;
use lichen_sdk::abi::calls::prot;
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::abi::{rights, sys};
use lichen_sdk::fs::Fs;
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::handle::{Endpoint, Handle, Notify, Shm, Timer};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::os::Io;
use lichen_sdk::rt::Args;
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, println, Os, Result, Sys};

const SPEC: Spec = Spec {
    name: match option_env!("HOSTILE_NAME") {
        Some(name) => name,
        None => "hostile",
    },
    version: "0.1.0",
    caps: cap::BACKGROUND, // it goes on while another app is in front
    services: services(&[id::GFX, id::FS]),
    heap_max: 16 * 1024,
    shm_max: 1024 * 1024,
    handles: 16,
    cpu_permille: 400,
};
manifest!(SPEC);

const RUN_US: u64 = 8_000_000;
/// The kernel's limits for one process (docs/abi.md, "Objects").
const CONNECTIONS: usize = 9;
/// What all card apps have together, less the first app's share: the second app of `hold` gets this.
const CONNECTIONS_LEFT: usize = 16 - CONNECTIONS;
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

/// A connection the display service got a message over: only then does it hear of the end.
fn heard() -> Result<Gfx<Sys>> {
    let mut gfx = Gfx::connect(Sys)?;
    gfx.display_info()?;
    Ok(gfx)
}

fn slots(clock: Clock<Sys>) -> Result<bool> {
    let hold = || clock.sleep(Duration::from_secs(1));
    let conns = {
        let (_held, n) = all(heard);
        // time to open another app
        clock.sleep(Duration::from_micros(RUN_US))?;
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
    Ok((conns, endpoints, notes, timers) == (CONNECTIONS, ENDPOINTS, NOTIFICATIONS, TIMERS))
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
        match heard() {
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

/// More than the display service can hold (24): half in one-way messages, half in calls.
const HANDLES: usize = 64;

fn handles(clock: Clock<Sys>) -> Result<bool> {
    let gfx = Handle::adopt(Sys, Sys.int(sys::SVC_CONNECT, [id::GFX as usize, 0, 0, 0])? as u32, 0);
    let (mut sent, mut refused) = (0usize, 0usize);
    for i in 0..HANDLES {
        // time for the service to drop the last one: each counts as this app's until then
        clock.sleep(Duration::from_millis(5))?;
        let h = Notify::new(Sys)?.0.into_raw();
        let mut reply = [0u8; 64];
        let (nr, recv): (usize, &mut [u8]) =
            if i % 2 == 0 { (sys::IPC_SEND, &mut []) } else { (sys::IPC_CALL, &mut reply) };
        let io = Io { send: b"no request", recv, moved: Some((h, rights::SIGNAL)), token: 0, timeout: 1_000_000 };
        match Sys.ipc(nr, gfx.raw(), io) {
            Ok(_) => sent += 1,
            Err(_) => {
                refused += 1;
                let _ = Sys.handle_close(h); // a message that was not taken leaves its handle here
            }
        }
    }
    drop(gfx);
    let mut gfx = Gfx::connect(Sys)?;
    let surface = gfx.create_surface(64, 64, PixelFormat::Rgb565Panel);
    println!("hostile: handles sent={sent} refused={refused} surface={}", surface.is_ok());
    Ok(sent == HANDLES && surface.and_then(|s| gfx.release(s)).is_ok())
}

fn hold(clock: Clock<Sys>) -> Result<bool> {
    let (_conns, c) = all(heard);
    let (_endpoints, e) = all(|| Endpoint::new(Sys));
    println!("hostile: hold connections={c} endpoints={e} for 60 s");
    clock.sleep(Duration::from_secs(60))?;
    Ok((c == CONNECTIONS || c == CONNECTIONS_LEFT) && e == ENDPOINTS)
}

fn ends() {
    let (held, n) = all(heard);
    println!("hostile: ends with connections={n}, look at Home now");
    // kept to the end: the kernel closes them after the process is gone
    core::mem::forget(held);
}

fn run() -> Result<()> {
    let clock = Clock(Sys);
    let mut buf = [0u8; 16];
    let n = Fs::connect(Sys).and_then(|mut fs| fs.read_file("/sd/data/mode", &mut buf)).unwrap_or(0);
    let only = core::str::from_utf8(buf.get(..n).unwrap_or(&[])).unwrap_or("").trim();
    let wanted = |mode: &str| {
        // what the mode before (or the read above) closed counts as this app's until its service has read of it
        let _ = clock.sleep(Duration::from_millis(200));
        only.is_empty() || only == mode
    };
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
    if wanted("handles") {
        ok &= handles(clock)?;
    }
    if !only.is_empty() && wanted("hold") {
        ok &= hold(clock)?;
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
