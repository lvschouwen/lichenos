//! Bench stand-in for a crashing system service (#782, ADR-001 invariant 10): it calls itself until its stack is full, so
//! the kernel ends it with a fault just below its data place straight after start (#978). The restart policy (1, 4, 16 s,
//! three times, then failed) is what the bench row watches. Never in a prod image.
#![no_std]
#![no_main]

use lichen_abi as abi;

/// The manifest blob, built by build.rs; it must equal the image's table entry (ADR-001 section 3).
#[used]
#[unsafe(link_section = ".lichen.manifest")]
static MANIFEST: [u8; include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin")).len()] =
    *include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin"));

lichen_abi::stack!(1024);

/// Never comes back: every call takes about 140 bytes more, until the stack is full.
#[inline(never)]
fn deeper(n: u32) -> u32 {
    let room = core::hint::black_box([n; 16]);
    if n == u32::MAX {
        return 0;
    }
    // used after the call, so it is not turned into a jump
    deeper(n + 1).wrapping_add(room[n as usize % 16])
}

#[unsafe(no_mangle)]
pub extern "C" fn app_main(_a0: usize, _a1: usize, _a2: usize, _a3: usize) -> isize {
    abi::write("rogue-svc: up, crashing\n");
    // only reached when the stack never ended: a wrong exit instead of the fault
    core::hint::black_box(deeper(0));
    100
}
