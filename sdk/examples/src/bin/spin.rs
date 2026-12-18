//! A runaway on purpose (#708, a bench app): it spins and never waits, calling YIELD every few thousand rounds (a yield is
//! not a wait), so the kernel's watchdog ends it after about 10 s of its own CPU (`ended: budget`). Its share is 400
//! permille, above the 250 an app behind the focused one gets (#880): behind a busy focused app its 10 s take longer on
//! the wall clock, behind an idle one it has the whole CPU. The other apps keep running while it does.
#![no_std]
#![no_main]

use lichen_sdk::manifest::Spec;
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, println, Os, Sys};

const SPEC: Spec = Spec {
    name: "spin",
    version: "0.1.0",
    caps: 0,
    services: 0,
    heap_max: 16 * 1024,
    shm_max: 0,
    handles: 4,
    cpu_permille: 400,
};
manifest!(SPEC);

fn main(_: Args) {
    println!("spin: never waiting; the watchdog should end me");
    let mut rounds = 0u32;
    loop {
        core::hint::spin_loop();
        rounds = rounds.wrapping_add(1);
        if rounds.is_multiple_of(4096) {
            Sys.yield_now();
        }
    }
}
entry!(main);
