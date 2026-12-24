//! Bench stand-in for a crashing system service (#782, ADR-001 invariant 10): it stores to address 0x10, which no process owns,
//! so the kernel ends it with a fault straight after start. The restart policy (1, 4, 16 s, three times, then failed)
//! is what the bench row watches. Never in a prod image.
#![no_std]
#![no_main]

use lichen_abi as abi;

/// The manifest blob, built by build.rs; it must equal the image's table entry (ADR-001 section 3).
#[used]
#[unsafe(link_section = ".lichen.manifest")]
static MANIFEST: [u8; include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin")).len()] =
    *include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin"));

// it crashes at once (tools/image_stack.py)
lichen_abi::stack!(1024);

#[unsafe(no_mangle)]
pub extern "C" fn app_main(_a0: usize, _a1: usize, _a2: usize, _a3: usize) -> isize {
    abi::write("rogue-svc: up, crashing\n");
    // SAFETY: the store is the point: address 0x10 is outside every view of a U process, so it must fault and the kernel
    // ends only this process.
    unsafe { core::ptr::write_volatile(0x10usize as *mut u32, 0xBAD0_BAD0) };
    100
}
