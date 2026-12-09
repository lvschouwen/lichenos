//! Cold kernel code in PSRAM (#793; format, install core and call table in `lichen_kcore::kcold`, the region in
//! `palloc::KCOLD`, the lock in `pma::kcold_lock`). Slot-boot images only (`feature = "kcold"`).
//!
//! The one byte source is the booted slot's flash blob at `kcold::SLOT_OFFSET`, vouched for by the descriptor the image
//! carries (`.lichen.kcold`, patched after the link by `tools/kcold_pack.py`). The order, once, on core 0 after core 1 is up
//! and before any app or service starts:
//! 1. the descriptor decodes, the header is read and checked against it (`kcold::plan`);
//! 2. the body is read straight into the still-writable region, written back, both ICaches dropped;
//! 3. both hashes are taken over the PSRAM bytes through the uncached alias (`kcold::verify_placed`);
//! 4. the region is locked R+X on core 0 (its own write and `fence.i`), then on core 1 (`OP_KLOCK`, its own);
//! 5. only then the entries become callable.
//!
//! Any refusal leaves the table empty and the region zeroed and unlocked; a cold call then answers `NotReady` (ENOTREADY)
//! and never jumps anywhere. A load-ram boot has no slot: it installs nothing and every cold call answers `NotReady`.
use crate::kprintln;
use crate::platform::hw;
use crate::smp::{self, Link};
use boot_core::flash::FlashRead;
use core::sync::atomic::{AtomicUsize, Ordering};
use lichen_kcore::kcold::{self, Desc};
use lichen_kcore::{palloc, pma};

const OFF: usize = palloc::KCOLD.0;
const BASE: usize = hw::mem::PSRAM_CACHED + OFF;
const ALIAS: usize = hw::mem::PSRAM_UNCACHED + OFF;

/// The image's descriptor: all zero in the link, patched into the ELF before it is made an image. Read with
/// `read_volatile` so the compiler never folds the zeros in.
#[link_section = ".lichen.kcold"]
#[used]
static DESC: [u8; kcold::DESC_LEN] = [0; kcold::DESC_LEN];

/// A cold call found no installed code: a load-ram boot, a refused install, or a call before the install ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotReady;

/// Entry addresses by call id, 0 = none. Written once by core 0 at boot before anything calls.
static ENTRY: [AtomicUsize; kcold::MAX_ENTRIES] = [const { AtomicUsize::new(0) }; kcold::MAX_ENTRIES];

/// The address of call id `id`, or `NotReady`.
pub fn entry(id: usize) -> Result<usize, NotReady> {
    match ENTRY.get(id).map(|a| a.load(Ordering::Acquire)) {
        Some(a) if a != 0 => Ok(a),
        _ => Err(NotReady),
    }
}

/// Define a cold function and its resident trampoline. `kcold_fn!(ID, symbol, trampoline(args) -> ret { body })`:
/// - with the `kcold` feature the body is the function `symbol` (`extern "C"`, `.kcold.entry`, never inlined) and the
///   trampoline calls it through the table (`Err(NotReady)` before the install);
/// - without it the body is resident and the trampoline calls it directly, so images that boot from RAM are unchanged.
///
/// `symbol` must be `__kcold_entry_<ID>`: `tools/kcold_pack.py` finds the entry offsets by that name. No resident code
/// names the symbol (`check_image` refuses a direct call into KCOLD); only the table's data does.
#[macro_export]
macro_rules! kcold_fn {
    ($id:literal, $sym:ident, $tramp:ident($($a:ident: $t:ty),*) -> $r:ty $body:block) => {
        #[cfg(feature = "kcold")]
        #[no_mangle]
        #[link_section = ".kcold.entry"]
        #[inline(never)]
        extern "C" fn $sym($($a: $t),*) -> $r $body
        // A binary crate exports nothing, so LTO would drop an entry nothing names; this `#[used]` pointer keeps it (and its
        // symbol, which `kcold_pack` reads) without any resident code calling the address.
        #[cfg(feature = "kcold")]
        const _: () = {
            #[used]
            static KEEP: extern "C" fn($($t),*) -> $r = $sym;
        };
        #[cfg(feature = "kcold")]
        pub fn $tramp($($a: $t),*) -> Result<$r, $crate::kcold::NotReady> {
            let at = $crate::kcold::entry($id)?;
            // SAFETY: `entry` only returns an address from an installed, hash-verified and locked blob, whose entry
            // `$id` is this function (`kcold_pack` takes the offset of `$sym`); it is `extern "C"` with this signature.
            let f: extern "C" fn($($t),*) -> $r = unsafe { core::mem::transmute(at) };
            Ok(f($($a),*))
        }
        #[cfg(not(feature = "kcold"))]
        #[allow(dead_code)]
        pub fn $tramp($($a: $t),*) -> Result<$r, $crate::kcold::NotReady> {
            #[allow(clippy::redundant_closure_call)]
            Ok((|| -> $r { $body })())
        }
    };
}

kcold_fn!(0, __kcold_entry_0, ping(x: u32) -> u32 { x ^ 0xC01D_C01D });

fn desc() -> Result<Desc, kcold::Error> {
    let mut b = [0u8; kcold::DESC_LEN];
    for (i, o) in b.iter_mut().enumerate() {
        // SAFETY: inside DESC; volatile so the patched bytes are read, not the zeros the compiler saw.
        *o = unsafe { core::ptr::read_volatile(DESC.as_ptr().add(i)) };
    }
    Desc::decode(&b)
}

/// Core 1, `OP_KLOCK`: write the lock into this hart's PMA, `fence.i`, read it back. a = [cfg, addr].
pub fn core1_lock(a: [u32; 6]) -> [u32; 6] {
    hw::pma::write(pma::KCOLD_INDEX, a[0], a[1]);
    hw::pma::fence();
    [(hw::pma::read(pma::KCOLD_INDEX) == (a[0], a[1])) as u32, 0, 0, 0, 0, 0]
}

/// What an install did, for the boot line.
enum Outcome {
    Installed { body: usize, entries: usize },
    NoSlot,
    NoDescriptor,
    Refused(&'static str),
}

/// Core 0, after core 1's UP and before any app or service: install, and say what happened.
#[inline(never)]
pub fn boot(l: &mut Link, psram_up: bool) {
    match install(l, psram_up) {
        Outcome::Installed { body, entries } => {
            let ok = ping(0x1234_5678) == Ok(0x1234_5678 ^ 0xC01D_C01D);
            kprintln!(
                "kcold: installed, {body} bytes, {entries} entries, locked R+X on both cores, call {}",
                if ok { "ok" } else { "FAILED" }
            );
            if !ok {
                fail_closed();
            }
        }
        Outcome::NoSlot => kprintln!("kcold: not installed (no boot slot: load-ram), cold calls answer ENOTREADY"),
        Outcome::NoDescriptor => {
            kprintln!("kcold: not installed (the image has no descriptor), cold calls answer ENOTREADY")
        }
        Outcome::Refused(why) => kprintln!("kcold: refused ({why}), cold calls answer ENOTREADY"),
    }
}

/// No entry is callable any more. The region stays as it is: locked R+X it cannot be written, and unlocked it was zeroed.
fn fail_closed() {
    for e in &ENTRY {
        e.store(0, Ordering::Release);
    }
}

#[inline(never)]
fn install(l: &mut Link, psram_up: bool) -> Outcome {
    let slot = crate::bootstate::booted_slot();
    let desc = match kcold::start(psram_up, desc(), slot.is_some()) {
        kcold::Start::Go(d) => d,
        kcold::Start::NoDescriptor => return Outcome::NoDescriptor,
        kcold::Start::NoSlot => return Outcome::NoSlot,
        kcold::Start::Refused(why) => return Outcome::Refused(why),
    };
    let slot = slot.unwrap_or(0);
    let at = boot_core::layout::KERNEL_SLOTS[(slot & 1) as usize].offset + kcold::SLOT_OFFSET;
    let Some(mut f) = hw::flash::SpiFlash::take() else { return Outcome::Refused("flash busy") };
    let mut head = [0u8; kcold::HEADER_LEN];
    if f.read(at, &mut head).is_err() {
        return Outcome::Refused("slot header unreadable");
    }
    let plan = match kcold::plan(&desc, &head) {
        Ok(p) => p,
        Err(_) => return Outcome::Refused("header differs from the descriptor"),
    };
    let n = plan.body_len();
    // SAFETY: KCOLD is kernel PSRAM nothing else uses, mapped, and the entry is not locked yet (the PSRAM entry is RWX).
    let region = unsafe { core::slice::from_raw_parts_mut(BASE as *mut u8, n) };
    if f.read(at + kcold::HEADER_LEN as u32, region).is_err() {
        return scrub(region, "slot body unreadable");
    }
    drop(f);
    // SAFETY: core 0, one caller; the range is the region's own lines, not executing yet.
    if unsafe { hw::cache::sync_icache(BASE, n) } != 0 {
        return scrub(region, "cache sync failed");
    }
    // the bytes that will run, read where they now sit (not the cache's copy)
    // SAFETY: the uncached alias of the same bytes, read-only for M; mapped.
    let placed = unsafe { core::slice::from_raw_parts(ALIAS as *const u8, n) };
    if kcold::verify_placed(&desc, &head, &plan, placed).is_err() {
        return scrub(region, "SHA-256 of the placed code differs");
    }
    let Some((i, e)) = pma::kcold_lock(BASE as u32, palloc::KCOLD.1 as u64) else {
        return scrub(region, "no lock for the region");
    };
    hw::pma::write(i, e.cfg, e.addr);
    hw::pma::fence();
    let c1 = lock_core1(l, e.cfg, e.addr);
    if hw::pma::read(i) != (e.cfg, e.addr) || !c1 {
        // locked on one hart and not the other, or not at all: nothing may call in. R+X, so it cannot be written either.
        return Outcome::Refused("PMA lock did not read back on both cores");
    }
    let mut t = kcold::Table::new();
    if t.adopt(&plan, BASE).is_err() {
        return Outcome::Refused("table");
    }
    let mut entries = 0;
    for (id, slot) in ENTRY.iter().enumerate() {
        if let Some(a) = t.addr(id) {
            slot.store(a, Ordering::Release);
            entries += 1;
        }
    }
    Outcome::Installed { body: n, entries }
}

fn lock_core1(l: &mut Link, cfg: u32, addr: u32) -> bool {
    // `call` drops a stale reply of an earlier timed-out call instead of taking it for this answer
    matches!(l.call_boot(smp::OP_KLOCK, [cfg, addr, 0, 0, 0, 0], 100), Some(m) if m.a[0] == 1)
}

/// A refused install: the region holds bytes nothing verified, so zero them (it was never locked).
fn scrub(region: &mut [u8], why: &'static str) -> Outcome {
    region.fill(0);
    Outcome::Refused(why)
}
