//! Cold kernel code in PSRAM (#793; format, install core and call table in `lichen_kcore::kcold`, the region in
//! `palloc::KCOLD`, the lock in `pma::kcold_lock`). Slot-boot images only (`feature = "kcold"`).
//!
//! The one byte source is the booted slot's flash blob at `kcold::SLOT_OFFSET`, vouched for by the descriptor the image
//! carries (`.lichen.kcold`, patched after the link by `tools/kcold_pack.py`). The order, once, on core 0 after core 1 is up
//! and before any app or service starts:
//! 1. the descriptor decodes, the header is read and checked against it (`kcold::plan`);
//! 2. the body is read straight into the still-writable region, written back, both ICaches dropped;
//! 3. both hashes are taken over the PSRAM bytes as the chip holds them: the region's data-cache lines are dropped and
//!    the bytes read again through the cached alias, each line filled from the chip (`kcold::verify_placed`). Not through
//!    the uncached alias: under the MSPI ECC (#917) the controller only reads whole 16-byte groups, and a word load there
//!    returns wrong bytes (IDF's `SOC_MEMSPI_ENCRYPTION_ALIGNMENT`, 16 B in address and size);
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

// The slot's inside (#734) is the layout's; this crate is where the layout and kcore meet.
const _: () = assert!(kcold::SLOT_OFFSET == boot_core::layout::SLOT_KCOLD_OFFSET);
const _: () = assert!(lichen_kcore::sysimg::BUNDLE_OFFSET == boot_core::layout::SLOT_BUNDLE_OFFSET);

const OFF: usize = palloc::KCOLD.0;
const BASE: usize = hw::mem::PSRAM_CACHED + OFF;

/// The image's descriptor: all zero in the link, patched into the ELF before it is made an image. Read with
/// `read_volatile` so the compiler never folds the zeros in.
#[unsafe(link_section = ".lichen.kcold")]
#[used]
static DESC: [u8; kcold::DESC_LEN] = [0; kcold::DESC_LEN];

/// Entry addresses by call id, 0 = none. Written once by core 0 at boot before anything calls.
static ENTRY: [AtomicUsize; kcold::MAX_ENTRIES] = [const { AtomicUsize::new(0) }; kcold::MAX_ENTRIES];

/// The address of call id `id`, or `NotReady`.
pub fn entry(id: usize) -> Result<usize, super::NotReady> {
    match ENTRY.get(id).map(|a| a.load(Ordering::Acquire)) {
        Some(a) if a != 0 => Ok(a),
        _ => Err(super::NotReady),
    }
}

crate::kcold_fn!(0, __kcold_entry_0, ping(x: u32) -> u32 { x ^ 0xC01D_C01D });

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
    let at = boot_core::layout::KERNEL_SLOTS[(slot.unwrap_or(0) & 1) as usize].offset + kcold::SLOT_OFFSET;
    // a flash read or a PSRAM write that did not stick fails a read or a hash once (a known fault class on this board, and the
    // same reads inside `svc::load` are retried): try the whole read-and-verify a few times before the cold code is
    // given up for the boot, which would withhold GOOD from a good image
    let mut tried = Err("flash busy");
    for _ in 0..ATTEMPTS {
        tried = place(&desc, at);
        if tried.is_ok() {
            break;
        }
    }
    let (plan, n) = match tried {
        Ok(p) => p,
        Err(why) => return Outcome::Refused(why),
    };
    let Some((i, e)) = pma::kcold_lock(BASE as u32, palloc::KCOLD.1 as u64) else {
        // verified but never locked: it stays writable, so it does not stay readable code either
        // SAFETY: the region is still unlocked kernel PSRAM, `n` bytes of it were just placed.
        unsafe { core::slice::from_raw_parts_mut(BASE as *mut u8, n) }.fill(0);
        return Outcome::Refused("no lock for the region");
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

/// Read attempts: one try and two more.
const ATTEMPTS: usize = 3;

/// One try: the header and the body from the slot into the (still writable) region, written back, and both hashes over the
/// bytes where they now sit. Returns the plan and the body length; on any failure the region is zeroed.
fn place(desc: &Desc, at: u32) -> Result<(kcold::Plan, usize), &'static str> {
    let mut f = hw::flash::SpiFlash::take().ok_or("flash busy")?;
    let mut head = [0u8; kcold::HEADER_LEN];
    f.read(at, &mut head).map_err(|_| "slot header unreadable")?;
    let plan = kcold::plan(desc, &head).map_err(|_| "header differs from the descriptor")?;
    let n = plan.body_len();
    // SAFETY: KCOLD is kernel PSRAM nothing else uses, mapped, and the entry is not locked yet (the PSRAM entry is RWX).
    let region = unsafe { core::slice::from_raw_parts_mut(BASE as *mut u8, n) };
    let placed = (|| {
        f.read(at + kcold::HEADER_LEN as u32, region).map_err(|_| "slot body unreadable")?;
        drop(f);
        // SAFETY: core 0, one caller; the range is the region's own lines, not executing yet.
        if unsafe { hw::cache::sync_icache(BASE, n) } != 0 {
            return Err("cache sync failed");
        }
        // the bytes that will run, read where they now sit (not the cache's copy): drop the region's data-cache lines (all
        // clean after the write-back above), so every read below fills its line from the chip, a whole aligned burst the
        // ECC decodes (#917; an uncached word load is no such burst)
        // SAFETY: core 0, one caller; the region's own lines, nothing else uses them.
        if unsafe { hw::psram::map::cache_writeback_invalidate(BASE, n) } != 0 {
            return Err("cache sync failed");
        }
        // read through the region itself (a reborrow, no second slice over the same bytes); the cache calls' `fence` asm
        // is a compiler memory barrier, so these are fresh loads
        let seen: &[u8] = region;
        kcold::verify_placed(desc, &head, &plan, seen).map_err(|_| "SHA-256 of the placed code differs")?;
        // as app placement does (`psram::CachedZero`): a sticky MSPI FIFO fault means a write-back or a fill may not have
        // been what it reported, so bytes that hashed right are not trusted either (review-917b M1)
        if crate::psram::mspi_errors() != 0 {
            return Err("MSPI FIFO error flags set");
        }
        Ok(())
    })();
    match placed {
        Ok(()) => Ok((plan, n)),
        Err(why) => {
            // nothing verified these bytes: zero them (the region was never locked)
            region.fill(0);
            Err(why)
        }
    }
}

fn lock_core1(l: &mut Link, cfg: u32, addr: u32) -> bool {
    // `call` drops a stale reply of an earlier timed-out call instead of taking it for this answer
    matches!(l.call_boot(smp::OP_KLOCK, [cfg, addr, 0, 0, 0, 0], 100), Some(m) if m.a[0] == 1)
}
