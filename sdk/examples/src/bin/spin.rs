//! A runaway on purpose (#708, a bench app): it spins and never waits, yielding now and then, so the kernel's watchdog
//! ends it after about 10 s of CPU (`ended: budget`). The other apps keep running while it does.
#![no_std]
#![no_main]

use lichen_sdk::manifest::Spec;
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, println};

const SPEC: Spec = Spec {
    name: "spin",
    version: "0.1.0",
    caps: 0,
    services: 0,
    heap_max: 16 * 1024,
    shm_max: 0,
    handles: 4,
    cpu_permille: 50,
};
manifest!(SPEC);

fn main(_: Args) {
    println!("spin: never waiting; the watchdog should end me");
    loop {
        core::hint::spin_loop();
    }
}
entry!(main);
