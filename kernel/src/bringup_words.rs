//! #976: a word at any address. The images are built so that the compiler reads and writes a number that does not lie on a
//! multiple of its size with one instruction, and not byte by byte (`WORDS` in build.sh): the P4's cores do that in
//! hardware, and ESP-IDF builds for them in the same way. These rows prove it on the chip, in the memories that hold the
//! data of the kernel and of the apps, in M mode on both harts and in U mode.
//!
//! A pass copies words, or halves, from odd addresses to odd addresses with one load and one store each, in assembly, so it
//! does not depend on how the image was built. The copy is then compared byte by byte, and the bytes around it must be as
//! they were. The PSRAM areas are four times the L2 cache together and the words come in an order that jumps, so the cache
//! lines are cold, also both lines of a word that lies across two.
//!
//! - `words.l2mem`, `words.psram`: core 0. The first also says what a word costs in cycles, on a multiple of four and off it.
//! - `core1.words.l2mem`, `core1.words.psram`: the same passes on core 1.
//! - `psram.u.words`: an app copies inside its own block while a tick interrupts it all the time (`user`, called by the
//!   PSRAM rows with the app's view loaded).
//! - `psram.deny.split-*`: an app's word or half that lies partly outside its block ends the run and changes nothing out there
//!   (`split`, called like `user`).
use crate::bringup::{begin, record};
use crate::global::Global;
use crate::smp::{self, Link};
use crate::{csr, mtrap, psram, timebase};
use lichen_kcore::check::Tally;
use lichen_kcore::palloc::{Kind, Life, Purpose, CACHED_BASE};
use lichen_kcore::trap;

core::arch::global_asm!(
    r#"
    .section .utext, "ax"
    .balign 4
# A word and two halves at a time from a0 to a1, up to and with the first word that is 0.
    .global bw_copy
bw_copy:
    lw   t0, 0(a0)
    sw   t0, 0(a1)
    lhu  t1, 4(a0)
    sh   t1, 4(a1)
    lhu  t2, 6(a0)
    sh   t2, 6(a1)
    addi a0, a0, 8
    addi a1, a1, 8
    bnez t0, bw_copy
    li   a7, 1
    ecall
# `u_load` and `u_store` for a half.
    .global bw_load_half
bw_load_half:
    lhu  a0, 0(a0)
    li   a7, 1
    ecall
    .global bw_store_half
bw_store_half:
    sh   a1, 0(a0)
    li   a7, 1
    ecall
"#
);

unsafe extern "C" {
    fn bw_copy();
    fn bw_load_half();
    fn bw_store_half();
    fn u_load();
    fn u_store();
}

/// Words of a pass in L2MEM (a check image has no room for more in its bss) and in PSRAM; powers of two, so that `STEP`
/// reaches every one.
const SMALL: usize = 1 << 6;
const LARGE: usize = 1 << 17;
/// Bytes of an area that no pass writes: up to three before the copy, the rest behind it.
const EDGE: usize = 8;
/// Odd, so its multiples visit every index of a power of two once.
const STEP: usize = 0x9E37_79B1;
/// What an area holds where nothing was copied.
const FILL: u8 = 0xA5;
/// How far the source and the destination of a pass lie from a multiple of four, and whether it copies halves.
const LANES: [(usize, usize, bool); 5] = [(1, 2, false), (2, 3, false), (3, 1, false), (1, 1, true), (3, 3, true)];

static AREAS: Global<[[u32; SMALL + EDGE / 4]; 2]> = Global::new([[0; SMALL + EDGE / 4]; 2]);

/// Byte `i` of a source: neighbours always differ, so no four in a row are 0.
fn pattern(i: usize) -> u8 {
    ((i as u32).wrapping_mul(STEP as u32) >> 24) as u8
}

/// Copy `words` words, or as many bytes in halves, from `src` to `dst`. On either hart.
///
/// # Safety
/// `src` and `dst` are the starts of two ranges of `4 * words` bytes in mapped memory that nothing else uses, `words` a power
/// of two.
unsafe fn copy(src: usize, dst: usize, words: usize, halves: bool) {
    let n = if halves { 2 * words } else { words };
    for i in 0..n {
        let k = i.wrapping_mul(STEP) & (n - 1);
        // SAFETY: k < n, so both addresses lie in the caller's ranges.
        unsafe {
            if halves {
                core::arch::asm!("lhu {t}, 0({s})", "sh {t}, 0({d})", s = in(reg) src + 2 * k, d = in(reg) dst + 2 * k,
                    t = out(reg) _, options(nostack));
            } else {
                core::arch::asm!("lw {t}, 0({s})", "sw {t}, 0({d})", s = in(reg) src + 4 * k, d = in(reg) dst + 4 * k,
                    t = out(reg) _, options(nostack));
            }
        }
    }
}

/// Core 1, OP_WORDS: a = [source, destination, words, halves]. Reply [1, ...].
pub fn core1(a: [u32; 6]) -> [u32; 6] {
    // SAFETY: core 0's rows name two areas of their own and wait for the reply.
    unsafe { copy(a[0] as usize, a[1] as usize, a[2] as usize, a[3] != 0) };
    [1, 0, 0, 0, 0, 0]
}

/// The two areas of a row, `bytes` each with `EDGE` more behind them.
#[derive(Clone, Copy)]
struct Areas {
    src: usize,
    dst: usize,
    bytes: usize,
}

impl Areas {
    fn fill(&self) {
        for i in 0..self.bytes + EDGE {
            // SAFETY: inside the source area, which is the row's own.
            unsafe { core::ptr::write_volatile((self.src + i) as *mut u8, pattern(i)) };
        }
        self.clear();
    }

    fn clear(&self) {
        // SAFETY: the destination area, the row's own.
        unsafe { core::ptr::write_bytes(self.dst as *mut u8, FILL, self.bytes + EDGE) };
    }

    /// Bytes of the destination that are wrong after a copy of `len` bytes from `from` to `to` bytes into the areas, and the
    /// first of them.
    fn wrong(&self, from: usize, to: usize, len: usize) -> (u32, Option<Wrong>) {
        let (mut n, mut first) = (0, None);
        for at in 0..self.bytes + EDGE {
            let copied = (to..to + len).contains(&at);
            let want = if copied { pattern(at - to + from) } else { FILL };
            // SAFETY: inside the destination area.
            let got = unsafe { core::ptr::read_volatile((self.dst + at) as *const u8) };
            if got != want {
                n += 1;
                first = first.or(Some(Wrong { at, got, want }));
            }
        }
        (n, first)
    }
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // printed
struct Wrong {
    at: usize,
    got: u8,
    want: u8,
}

/// Every pass over `areas`, on core 1 with a link and on this hart without. Returns the wrong bytes and the first, or None
/// when core 1 did not answer.
fn passes(areas: &Areas, mut on: Option<&mut Link>) -> Option<(u32, Option<Wrong>)> {
    let words = areas.bytes / 4;
    let (mut n, mut first) = (0, None);
    for (from, to, halves) in LANES {
        areas.clear();
        let (src, dst) = (areas.src + from, areas.dst + to);
        match on.as_mut() {
            Some(l) => {
                l.call(smp::OP_WORDS, [src as u32, dst as u32, words as u32, halves as u32, 0, 0], 3000)?;
            }
            // SAFETY: both ranges lie in the areas (from and to are under EDGE), which this row holds.
            None => unsafe { copy(src, dst, words, halves) },
        }
        let (bad, at) = areas.wrong(from, to, areas.bytes);
        n += bad;
        first = first.or(at);
    }
    Some((n, first))
}

/// The row `id` on core 1 with a link and on this hart without. False when core 1 did not answer: it may still be writing.
fn row(t: &mut Tally, id: &str, areas: &Areas, on: Option<&mut Link>) -> bool {
    begin(id);
    let got = passes(areas, on);
    let ok = matches!(got, Some((0, None)));
    record(
        t,
        id,
        Some(ok),
        format_args!("{} bytes in {} passes; wrong bytes and the first: {got:?}", areas.bytes, LANES.len()),
    );
    got.is_some()
}

/// `row` on core 1. When that core is not up the row fails: this hart must not stand in for it.
fn row_core1(t: &mut Tally, id: &str, areas: &Areas, core1: &mut Option<Link>) -> bool {
    if let Some(l) = core1 {
        return row(t, id, areas, Some(l));
    }
    record(t, id, Some(false), format_args!("core 1 is not up"));
    true
}

/// Cycles a word of `copy` in L2MEM, on a multiple of four and off it. Both runs find their lines in the cache.
fn cost(areas: &Areas) -> (u32, u32) {
    let words = areas.bytes / 4;
    let run = |lane: usize| {
        let mut best = u32::MAX;
        for _ in 0..3 {
            let t0 = csr::mcycle() as u32;
            // SAFETY: as in `passes`.
            unsafe { copy(areas.src + lane, areas.dst + lane, words, false) };
            best = best.min((csr::mcycle() as u32).wrapping_sub(t0));
        }
        best * 10 / words as u32
    };
    (run(0), run(1))
}

/// After the PSRAM rows, with core 1 still up.
pub fn run(t: &mut Tally, psram_up: bool, core1: &mut Option<Link>) {
    // SAFETY: core 0's rows, the only user; core 1 writes it only inside a call these rows wait for.
    let small = unsafe { AREAS.get() };
    let small = Areas { src: small[0].as_ptr() as usize, dst: small[1].as_mut_ptr() as usize, bytes: 4 * SMALL };
    small.fill();
    let (on, off) = cost(&small);
    record(
        t,
        "words.cost",
        None,
        format_args!(
            "a word copied in L2MEM: {}.{} cycles on a multiple of 4, {}.{} off it",
            on / 10,
            on % 10,
            off / 10,
            off % 10
        ),
    );
    row(t, "words.l2mem", &small, None);
    let mut quiet = row_core1(t, "core1.words.l2mem", &small, core1);
    let block = || psram::alloc_kernel(Kind::Data, 4 * LARGE + EDGE, Purpose::Bench, Life::Service);
    let (a, b) = if psram_up { (block().ok(), block().ok()) } else { (None, None) };
    if let (Some(a), Some(b)) = (a, b) {
        let large = Areas { src: CACHED_BASE + a.1.off, dst: CACHED_BASE + b.1.off, bytes: 4 * LARGE };
        large.fill();
        row(t, "words.psram", &large, None);
        quiet &= row_core1(t, "core1.words.psram", &large, core1);
    } else {
        record(t, "words.psram", Some(false), format_args!("no memory for it, PSRAM up {psram_up}"));
    }
    // a core 1 that did not answer may still write there, so the blocks stay taken
    for (h, _) in [a, b].into_iter().flatten().filter(|_| quiet) {
        let _ = psram::free_kernel(h);
    }
}

/// `psram.u.words`: the app whose view is loaded copies from the first half of its block, `len` bytes at the cached address
/// `base`, into the second.
pub fn user(t: &mut Tally, base: usize, len: usize, sp: usize) {
    const TICK_US: u64 = 20;
    begin("psram.u.words");
    let half = Areas { src: base, dst: base + len / 2, bytes: len / 2 - 2 * EDGE };
    // the end mark and the two halves behind it are copied too
    let copied = half.bytes;
    let (mut wrong, mut preempts, mut exits) = ((0, None), 0, 0);
    let lanes = [(1, 2), (2, 3), (3, 1), (1, 1)];
    for (from, to) in lanes {
        half.fill();
        let mark = half.src + from + copied - 8;
        for i in 0..4 {
            // SAFETY: inside the source area, the app's own block, while it does not run.
            unsafe { core::ptr::write_volatile((mark + i) as *mut u8, 0) };
        }
        mtrap::tick_start(timebase::us_to_ticks(TICK_US), u32::MAX);
        let u = mtrap::run_u(bw_copy as *const () as usize, sp, half.src + from, half.dst + to);
        mtrap::tick_stop();
        exits += (u.exit == Some(half.src + from + copied)) as usize;
        preempts += u.preempts;
        // the mark's four bytes are 0 and not the pattern: put them right before the comparison
        for i in 0..4 {
            let at = half.dst + to + copied - 8 + i;
            // SAFETY: inside the destination area, as above.
            unsafe {
                if core::ptr::read_volatile(at as *const u8) == 0 {
                    core::ptr::write_volatile(at as *mut u8, pattern(from + copied - 8 + i));
                }
            }
        }
        let (n, first) = half.wrong(from, to, copied);
        wrong = (wrong.0 + n, wrong.1.or(first));
    }
    record(
        t,
        "psram.u.words",
        Some(exits == lanes.len() && wrong.0 == 0 && preempts >= 3),
        format_args!(
            "{} KiB in {} passes, {exits} ended well, {preempts} preemption(s); wrong bytes and the first: {wrong:?}",
            copied / 1024,
            lanes.len()
        ),
    );
}

/// `psram.deny.split-*`: the app whose view is loaded reads and writes a number of which one part lies in its block, `len`
/// bytes at the cached address `base`, and one part outside it. The run must end with a fault, and the bytes outside must be as
/// they were. A part of the store may have reached the app's own bytes: that is its own memory.
pub fn split(t: &mut Tally, base: usize, len: usize, sp: usize) {
    const VALUE: usize = 0xBAD1_BAD3;
    let end = base + len;
    // the row, the stub, where it reads or writes, whether it writes, and the word outside
    let cases: [(&str, unsafe extern "C" fn(), usize, bool, usize); 6] = [
        ("psram.deny.split-load", u_load, end - 2, false, end),
        ("psram.deny.split-store", u_store, end - 2, true, end),
        ("psram.deny.split-load-half", bw_load_half, end - 1, false, end),
        ("psram.deny.split-store-half", bw_store_half, end - 1, true, end),
        ("psram.deny.split-load-front", u_load, base - 2, false, base - 4),
        ("psram.deny.split-store-front", u_store, base - 2, true, base - 4),
    ];
    for (id, stub, at, store, outside) in cases {
        begin(id);
        // SAFETY: an aligned word of mapped PSRAM next to the block; the kernel only reads it.
        let look = || unsafe { core::ptr::read_volatile(outside as *const u32) };
        let before = look();
        let u = mtrap::run_u(stub as *const () as usize, sp, at, VALUE);
        let after = look();
        let (code, tval) = u.fault.map_or((0xFFF, 0), |f| (trap::decode(f.cause).code, f.tval as usize));
        // refused as a forbidden address or as one that is not aligned: either ends the app
        let want: [u16; 2] = if store { [7, 6] } else { [5, 4] };
        record(
            t,
            id,
            Some(want.contains(&code) && u.exit.is_none() && before == after),
            format_args!(
                "A at {at:#010x}: code {code} (want {want:?}) mtval {tval:#x}, outside {before:#x} then {after:#x}"
            ),
        );
    }
}
