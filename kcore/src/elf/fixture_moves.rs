//! The `moves` fixtures' source (#756): an app full of absolute addresses, in code and in data, to text and to data. It
//! follows each of them for a while and panics when one leads to the wrong place, so it exits 0 only where every word that
//! had to move did. Built as an SDK example by `regen.sh`; the QEMU harness runs it, several copies at a time.
#![no_std]
#![no_main]
extern crate alloc;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::hint::black_box;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
use core::time::Duration;
use lichen_sdk::manifest::Spec;
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, time};

const SPEC: Spec =
    Spec { name: "moves", version: "0.1.0", caps: 0, services: 0, heap_max: 16 * 1024, shm_max: 0, handles: 4, cpu_permille: 50 };
manifest!(SPEC);

trait Shape {
    fn area(&self) -> u32;
}
struct Square(u32);
struct Oblong(u32, u32);
impl Shape for Square {
    fn area(&self) -> u32 {
        self.0 * self.0
    }
}
impl Shape for Oblong {
    fn area(&self) -> u32 {
        self.0 * self.1
    }
}

fn double(x: u32) -> u32 {
    x * 2
}
fn next(x: u32) -> u32 {
    x + 1
}

// .bss and .data, and pointers to both and to text in .rodata and .data
static ROUNDS: AtomicU32 = AtomicU32::new(0);
static SEED: AtomicU32 = AtomicU32::new(7);
static CELLS: [&AtomicU32; 2] = [&ROUNDS, &SEED];
static STEPS: [fn(u32) -> u32; 2] = [double, next];
static SHAPES: [&(dyn Shape + Sync); 2] = [&Square(5), &Oblong(3, 4)];
static WORDS: [&str; 3] = ["any", "free", "place"];
static mut CHOSEN: fn(u32) -> u32 = double;

fn round(n: u32) {
    let [rounds, seed] = *black_box(&CELLS);
    assert!(rounds.fetch_add(1, Relaxed) == n, "another copy counts here");
    assert!(core::ptr::eq(rounds, black_box(&ROUNDS)));
    assert!(seed.load(Relaxed) == 7);
    assert!(black_box(&STEPS).iter().fold(n, |x, f| f(x)) == 2 * n + 1);
    assert!(black_box(&SHAPES).iter().map(|s| s.area()).sum::<u32>() == 37);
    assert!(black_box(&WORDS).iter().map(|w| w.len()).sum::<usize>() == 12);
    // SAFETY: one thread, and nothing else names it.
    let f = unsafe {
        let p = core::ptr::addr_of_mut!(CHOSEN);
        let f = p.read_volatile();
        p.write_volatile(if n.is_multiple_of(2) { next } else { double });
        f
    };
    assert!(f(10) == if n % 2 == 1 { 11 } else { 20 });
    let own: Box<dyn Shape> = if black_box(n) > 9 { Box::new(Square(n)) } else { Box::new(Oblong(n, n)) };
    let many: Vec<u32> = (0..n).map(|i| own.area() + i).collect();
    assert!(many.iter().all(|&a| a >= n * n));
}

fn main(_: Args) {
    for n in 0..20 {
        round(n);
        time::sleep(Duration::from_millis(1)).unwrap();
    }
}
entry!(main);
