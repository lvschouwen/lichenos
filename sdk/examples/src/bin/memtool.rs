//! The badge test of #978: what an app gets when its memory is full. It has no screen and sends nothing.
//!
//! First it takes heap until there is no more. That has to end in a refused allocation, with every block still holding
//! what was written in it, and a block that is given back can be had again: `memtool: heap RESULT PASS` with the bytes
//! it got. Then it calls itself until its stack is full. That has to end the app with a fault just below its stack, which
//! the kernel's line names ("probably stack overflow"), before anything of its own is overwritten. A line after
//! `memtool: stack` that starts with `memtool:` is a FAIL.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::hint::black_box;
use lichen_sdk::manifest::Spec;
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, println, Result};

const HEAP: usize = 40 * 1024;
const SPEC: Spec = Spec {
    name: "memtool",
    version: "0.1.0",
    caps: 0,
    services: 0,
    heap_max: HEAP as u32,
    shm_max: 0,
    handles: 4,
    cpu_permille: 100,
};
manifest!(SPEC);

const BLOCK: usize = 1000;
/// More blocks than the heap can hold.
const BLOCKS: usize = HEAP / BLOCK + 1;

/// A block filled with `mark`; None when the heap has no room for it.
fn block(mark: u8) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(BLOCK).ok()?;
    v.resize(BLOCK, mark);
    Some(v)
}

fn heap() -> bool {
    let mut held = [const { None::<Vec<u8>> }; BLOCKS];
    let mut n = 0;
    while n < BLOCKS {
        let Some(b) = block(n as u8) else { break };
        held[n] = Some(b);
        n += 1;
    }
    let refused = n < BLOCKS;
    let whole = held.iter().enumerate().all(|(i, b)| b.iter().flatten().all(|&x| x == i as u8));
    // one given back can be had again
    held[0] = None;
    let again = block(0xA5).is_some();
    println!("memtool: heap got={} of={HEAP} refused={refused} whole={whole} again={again}", n * BLOCK);
    // the allocator keeps a few bytes for each block
    refused && whole && again && n * BLOCK >= HEAP * 3 / 4
}

/// Never comes back: every call takes about half a KiB more, until the stack is full.
#[inline(never)]
fn deeper(n: u32) -> u32 {
    let room = black_box([n; 64]);
    if n == u32::MAX {
        return 0;
    }
    // used after the call, so it is not turned into a jump
    deeper(n + 1).wrapping_add(room[n as usize % 64])
}

fn main(_: Args) -> Result<()> {
    println!("memtool: heap RESULT {}", if heap() { "PASS" } else { "FAIL" });
    println!("memtool: stack");
    println!("memtool: RESULT FAIL: the stack never ended ({})", deeper(0));
    Ok(())
}
entry!(main);
