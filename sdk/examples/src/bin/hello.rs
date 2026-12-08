//! The smallest app: print a line and exit.
#![no_std]
#![no_main]

use lichen_sdk::manifest::Spec;
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, println};

const SPEC: Spec = Spec {
    name: "hello",
    version: "0.1.0",
    caps: 0,
    services: 0, // no service: the console (WRITE) needs none
    heap_max: 16 * 1024,
    shm_max: 0,
    handles: 4,
    cpu_permille: 50,
};
manifest!(SPEC);

fn main(args: Args) {
    println!("hello from a Lichen app, args {:?}", args.0);
}
entry!(main);
