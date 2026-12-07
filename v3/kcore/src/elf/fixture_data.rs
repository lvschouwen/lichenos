//! The `data-place4` fixture's source (#634, rev-634 L5): `hello` with initialised and zeroed statics, so its ELF has a
//! `.data` PT_LOAD (loaded in text, addressed in data) and a `.bss` PT_LOAD with no file bytes. Built as an SDK example
//! by `regen.sh`, never by the kernel or the gate (this directory is not a crate).
#![no_std]
#![no_main]
use lichen_sdk::manifest::Spec;
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, println};

const SPEC: Spec =
    Spec { name: "data", version: "0.1.0", caps: 0, services: 0, heap_max: 16 * 1024, shm_max: 0, handles: 4, cpu_permille: 50 };
manifest!(SPEC);

static mut COUNTER: u32 = 0x1234_5678;
static mut TABLE: [u32; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
static mut ZEROS: [u32; 64] = [0; 64];

fn main(args: Args) {
    // SAFETY: one thread; the statics are only touched here.
    unsafe {
        let c = core::ptr::addr_of_mut!(COUNTER);
        *c += args.0[0] as u32;
        let z = core::ptr::addr_of_mut!(ZEROS);
        (*z)[args.0[1] % 64] = *c;
        let t = core::ptr::addr_of_mut!(TABLE);
        println!("{} {} {}", *c, (*t)[args.0[2] % 8], (*z)[3]);
    }
}
entry!(main);
