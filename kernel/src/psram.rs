//! PSRAM in the kernel (#621): bring-up, the kernel-only MMU map, and app memory from `lichen_kcore::palloc`.
//!
//! - **Clock:** PSRAM at 120 MHz, brought up only after the CPU reached 360 MHz (#655, bringup `clock` ends the run
//!   otherwise): IDF wants CPU >= PSRAM MHz (the MSPI write FIFO can overflow otherwise, #620). Every zeroing still
//!   checks the controller's RX overflow and TX underflow flags and fails closed (pages stay dirty, nothing is
//!   granted) if either is ever set; at 360/120 they read 0 (`psram.mspi`). The bit-8 flips #620 found are uncached
//!   single-word stores, which this module never does.
//! - **MMU:** `map_identity` puts physical page n at virtual page n of the window, once: a physical page has exactly
//!   one cached address and the hardware's uncached alias of it. The MMU registers are SPIMEM2 MMIO, which no U view
//!   grants. The excluded range (#620) stays unmapped.
//! - **U access:** only through `grant(owner, handle, hart)`, which looks the live block up in the allocator: a stale,
//!   revoked or another owner's handle gets nothing. The region is the block's cached alias, refused if
//!   `palloc::u_region_ok` refuses it (the uncached alias, the hole, W+X).
//! - **Reclaim (#664):** `release_owner` revokes the owner's blocks (no grant after), then frees and zeroes them only
//!   when no view on either hart can reach them: every hart a block was granted to must have dropped the views built
//!   from it (`pmp::view_dropped`, the tag comes from the view) and completed a verified PMP reload since
//!   (`pmp::Published`, the fence in `palloc::fence`). Until then it returns None and keeps them; a grant never
//!   acknowledged keeps its block for good (fails closed). Enforced on the hart side: a view reaches PSRAM only as a
//!   view built by `view` (`Palloc::view`: one live view per owner and hart, a replacement consumes the old one,
//!   #670), and `pmp` halts rather than load one on another hart or one a drop covers. Both
//!   harts' shadows are checked as well (defence in depth). The process side (#659) has to call
//!   `pmp::view_dropped` for every view it drops; a view never reported keeps its block.
//! - **Metadata:** the allocator is a zero-initialised static, so it lives in bss in L2MEM. Nothing in-band in PSRAM.
//! - **Single context:** core 0 only and never from a trap handler, both enforced (`with` halts on another hart or
//!   inside `m_trap`/`trap_handler`, `global::in_trap`); its callers are the bring-up, the loader and the reaper.
//!   `end_proc` runs in a trap and must leave the reaping to core 0's thread context.
//! - **Core 1:** the exec zeroing drops both cores' ICaches, but `fence.i` runs on core 0 only. Core 1 programs its
//!   own PMA (smp.rs `kmain1`, #659 W2 A) and runs `fence.i` when it installs a process core 0 loaded
//!   (`loader::control`, and once before its first process at boot).
use crate::global::Global;
use crate::kprintln;
use crate::platform::{self, hw};
use hw::psram::{self, map};
use lichen_kcore::palloc::stats::Stats;
use lichen_kcore::palloc::{self, Block, Error, Grant, Handle, Kind, Life, Palloc, Purpose, Scrub, UNCACHED_BASE};
use lichen_kcore::pmp::Region;
use lichen_kcore::view::View;

const PAGES: usize = map::MAPPED_BYTES / map::PAGE_BYTES;
pub use palloc::{DATA_ARENA, EXEC_ARENA};

const _: () = assert!(palloc::CACHED_BASE == map::CACHED_BASE && palloc::PSRAM_BYTES == map::MAPPED_BYTES);
const _: () = assert!(palloc::HOLE_START == map::EXCLUDED_START && palloc::HOLE_END == map::EXCLUDED_END);

/// SPIMEM2 `mem_int_raw` (probe-psram `regs`): bit 26 RX overflow, bit 27 TX underflow. Never set in #620's runs.
const MSPI_INT_RAW: usize = hw::psram::regs::SPIMEM2 + 0xC8;
pub const MSPI_FIFO_ERRORS: u32 = (1 << 26) | (1 << 27);

static ALLOC: Global<Palloc> = Global::new(Palloc::EMPTY);

/// The controller's FIFO error flags (raw, sticky).
pub fn mspi_errors() -> u32 {
    // SAFETY: a read of a PSRAM controller status register, no side effects.
    unsafe { hw::mmio::read32(MSPI_INT_RAW) & MSPI_FIFO_ERRORS }
}

/// Zeroing through the cached alias, then written back and dropped from the data caches (`map::sync` orders the stores
/// before the operation with `fence iorw, iorw`): the chip holds zeros and no cached line holds the old data. Exec
/// blocks are also dropped from both cores' L1 ICache (`sync_icache`: ROM `Cache_Invalidate_Addr` with the ICache
/// map, then `fence.i`): the next owner must not run the last owner's code. Fails if the MSPI FIFO flags are set.
/// (The uncached alias is never written: #620's bit-8 flips.)
struct CachedZero;
impl Scrub for CachedZero {
    fn zero(&mut self, off: usize, len: usize, kind: Kind) -> bool {
        let Some(a) = map::cached_range(off, len) else { return false };
        // SAFETY: [off, off + len) is mapped PSRAM inside an arena (the allocator only names its own pages). Callers
        // are `with` (core 0, enforced) and the allocator frees only blocks no view on either hart reaches (#664);
        // a fresh grant's pages belong to no one yet.
        let ok = unsafe {
            core::ptr::write_bytes(a as *mut u8, 0, len);
            map::cache_writeback_invalidate(a, len) == 0 && (kind == Kind::Data || hw::cache::sync_icache(a, len) == 0)
        };
        // Fail closed on the controller's sticky FIFO error flags (one MMIO read; review-655 M1): 0x0 at CPU 360 /
        // PSRAM 120 on the bench (#655), but a zeroing that may not have reached the chip must never count as done.
        ok && mspi_errors() == 0
    }
}

/// Bring PSRAM up at 120 MHz and map it, with the L2 at 256 KB / 128 B lines first (`l2_line`). Returns the init
/// summary, or why it failed.
pub fn up() -> Result<psram::Info, &'static str> {
    on_core0();
    l2_line()?;
    // ECC on (#917): this chip flips held bits in one band at 120 MHz; the 16-to-18 code corrects a single flip.
    let log = &mut |a: core::fmt::Arguments| kprintln!("psram: {a}");
    // SAFETY: the one caller, core 0 during bring-up; nothing else uses PSRAM, MPLL or the MSPI pins.
    let info = unsafe { psram::init(psram::Upto::Tuned, psram::TuneOverride::default(), psram::Ecc::On, log) }
        .map_err(|_| "init")?;
    // SAFETY: init reached Tuned. The L2 tags are undefined after a download-mode boot: invalidate before the first map.
    let rc = unsafe { map::cache_invalidate_all_l2() | map::map_identity(PAGES) };
    if rc != 0 {
        return Err("map");
    }
    let scrubbed = info.ecc;
    if scrubbed {
        scrub()?;
    }
    with(|a| a.configure(EXEC_ARENA, DATA_ARENA)).map_err(|_| "arenas")?;
    if scrubbed {
        // every arena page is zero on the chip and in no cache: the first grants need no zeroing (#940)
        with(|a| a.mark_scrubbed()).map_err(|_| "arenas")?;
    }
    UP.store(true, core::sync::atomic::Ordering::Release);
    Ok(info)
}

/// #940 (#917): every mapped PSRAM page written once through the cache, then written back and dropped, before anything
/// uses PSRAM. With the ECC on, a byte nobody wrote since power-up has check bytes that do not match it: its first read
/// (a cache line fill, also the fill before a first write) counts an ECC error, and a fill that meets an error may be
/// slow. After this every check byte is valid, the error counter counts only real flips (its boot count is read and
/// cleared here), and the first touches of fresh memory are ordinary fills. Zeros, so nothing of an earlier boot
/// survives in PSRAM either. The excluded range is not mapped and is skipped. Fails closed: a sync that timed out or a
/// set MSPI FIFO error flag keeps PSRAM down.
fn scrub() -> Result<(), &'static str> {
    let t0 = crate::timebase::now_us();
    let mut written = 0;
    for off in (0..map::MAPPED_BYTES).step_by(map::PAGE_BYTES) {
        let Some(a) = map::cached_range(off, map::PAGE_BYTES) else { continue };
        // SAFETY: a mapped page outside the hole (cached_range), core 0, before PSRAM has any user (no arena yet).
        let rc = unsafe {
            core::ptr::write_bytes(a as *mut u8, 0, map::PAGE_BYTES);
            map::cache_writeback_invalidate(a, map::PAGE_BYTES)
        };
        if rc != 0 {
            return Err("scrub write-back");
        }
        written += map::PAGE_BYTES;
    }
    if mspi_errors() != 0 {
        return Err("scrub MSPI FIFO error");
    }
    // SAFETY: PSRAM is up with ECC; core 0, the counter's one reader (ecc_poll runs only once UP is set).
    let counted = unsafe { hw::psram::regs::ecc_take() }.map_or(0, |(n, _, _)| n);
    let us = crate::timebase::now_us() - t0;
    kprintln!(
        "psram: ECC scrub: {} KB written and written back in {} ms ({} KB/s); {counted} errors counted before it (63 = at \
         least), cleared",
        written / 1024,
        us / 1000,
        (written as u64 * 1_000_000 / us.max(1)) / 1024
    );
    Ok(())
}

/// The L2 line this image runs with: prod's 128 B (#701), or the ROM's 64 B in the gfx-bench comparison image.
const L2_LINE: usize = if cfg!(feature = "gfx-bench-l2-64") { 64 } else { lichen_kcore::l2::LINE };
/// The row's want, one literal per variant (only the chosen one is in the image): check.sh greps it in each image, so
/// the 64 B variant is tied to its line, not just to differing bytes (review-701 L7).
const L2_WANT: &str =
    if cfg!(feature = "gfx-bench-l2-64") { "want 256 KB / 64 B lines" } else { "want 256 KB / 128 B lines" };

/// #701: the L2 at 256 KB / 8 ways / 128 B lines (`Cache_Set_L2_Cache_Mode(10, 8, 4)`, as v2 and #648 C4), then an
/// invalidate-all, before PSRAM init; the `l2.line` row reads it back. A failed read-back is an Err: PSRAM stays down
/// (no init, no map), so prod's degraded-boot gate starts no app (`gate::Degraded::Psram`) and the 10 s confirm counts
/// the boot as SAFE (no GOOD, the backstop cleared: `bootstate_write::confirm_boot`), and the
/// check kernel's `psram.init` row fails. Never a silent 64 B line, and nothing here resets.
fn l2_line() -> Result<(), &'static str> {
    use lichen_kcore::check::Verdict::{Fail, Pass};
    use lichen_kcore::l2;
    let rom = (hw::cache::l2_cachesize_reg(), hw::cache::l2_blocksize_reg());
    let plan = l2::plan(rom.0, rom.1, L2_LINE);
    let mut rc = 0;
    if plan == l2::Plan::Switch {
        // SAFETY: core 0 (checked by `up`), before PSRAM init and before any map this boot. The callers:
        // - prod boot (`prod::boot`): core 1 not started yet;
        // - check-a (`bringup_psram`) and check-b (`bringup_life`): core 1 is up but waits in its mailbox loop, which
        //   runs from and polls L2MEM; L2MEM sits behind L1 only (`pma::L2_WINDOWS`: L2 serves the flash and PSRAM
        //   windows), and core 1 has not touched either (its PSRAM work comes after this, from core 0's requests).
        // Nothing reads flash through the cache: the kernel is a RAM-only image and maps no flash (#662, SPI1
        // register transactions only), and the ROM and the stage do no MMU or PSRAM work. So what L2 holds is clean
        // flash lines from the ROM's or the stage's loads, undefined tags after a download-mode boot, or, after a
        // warm reset of a flashed boot (crash, RWDT), possibly the last kernel's dirty PSRAM lines. The invalidate-all
        // drops all of it without a write-back; that boot's PSRAM data is dead anyway (palloc zeroes every block
        // before it grants it). Mode then invalidate-all is IDF's `cache_hal_init_l2_cache` order, and the one the
        // #689 bench ran. The size stays 256 KB (`plan` refuses any other), so the L2MEM carve the stage checked does
        // not move. This holds the same on a flashed stage boot as under load-ram.
        // Core 1 in check-a/b: the ROM routine reconfigures L2 only; core 1's fetches and mailbox polls stay in L2MEM
        // through L1. Bench: check-a and check-b at 886093c9 passed l2.line, the core 1 rows after it and END ok.
        // Keep path (no switch, so no invalidate here): a reset that left the L2 at 128 B gets no invalidate before
        // init, which needs none (init talks to the chip through the MSPI registers, not the cache); `up` invalidates
        // all of L2 after init and before the first map, so no line from before the reset survives into the map.
        rc = unsafe {
            map::cache_set_l2_mode(l2::MODE.0, l2::MODE.1, l2::MODE.2);
            map::cache_invalidate_all_l2()
        };
    }
    let now = (hw::cache::l2_cachesize_reg(), hw::cache::l2_blocksize_reg());
    let ok = plan != l2::Plan::Refuse && rc == 0 && l2::readback_ok(now.0, now.1, L2_LINE);
    crate::kcheck!(
        "l2.line",
        if ok { Pass } else { Fail },
        "size_reg={:#x} block_reg={:#x} (ROM's {:#x}), {L2_WANT}",
        now.0,
        now.1,
        rom.1
    );
    if ok {
        Ok(())
    } else {
        Err("L2 line read-back")
    }
}

/// Set once `up` succeeded: PSRAM initialised, the window mapped, the arenas configured.
static UP: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Whether `up` succeeded this boot. The display (#684) asks before it touches its framebuffer: with PSRAM down the
/// window may be unmapped, and a store there would fault instead of degrading.
#[cfg_attr(feature = "check", allow(dead_code))] // the display is prod-only so far
pub fn is_up() -> bool {
    UP.load(core::sync::atomic::Ordering::Acquire)
}

/// The PSRAM ECC book (#917): the controller's 6-bit count stops at 63 and is cleared on read, so core 0 drains it
/// every serve pass (`ecc_poll`) into this total; the last address and bit are the controller's for the last drain.
static ECC_ERRORS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static ECC_ADDR: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static ECC_BIT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Drain the controller's ECC error count into the book: one register read when there is nothing. Core 0 only (the
/// read and the clear are not atomic against a second reader).
#[cfg_attr(feature = "check", allow(dead_code))]
pub fn ecc_poll() {
    use core::sync::atomic::Ordering::Relaxed;
    if !is_up() || crate::smp::hartid() != 0 {
        return;
    }
    // SAFETY: PSRAM is up with ECC (`up`), and core 0 is the one caller.
    if let Some((n, bit, addr)) = unsafe { hw::psram::regs::ecc_take() } {
        let total = ECC_ERRORS.load(Relaxed).saturating_add(n);
        ECC_ERRORS.store(total, Relaxed);
        ECC_ADDR.store(addr, Relaxed);
        ECC_BIT.store(bit, Relaxed);
    }
}

/// The ECC book after a drain: (errors since boot, last address, last bit).
#[cfg_attr(feature = "check", allow(dead_code))]
pub fn ecc() -> (u32, u32, u32) {
    use core::sync::atomic::Ordering::Relaxed;
    ecc_poll();
    (ECC_ERRORS.load(Relaxed), ECC_ADDR.load(Relaxed), ECC_BIT.load(Relaxed))
}

/// Halt unless on core 0 outside any trap handler: the allocator's `Global` is unlocked (a trap that used it would
/// alias the caller's reference) and the cache sync registers take one caller.
fn on_core0() {
    let why = if crate::smp::hartid() != 0 {
        "off core 0"
    } else if crate::global::in_trap() {
        "from a trap handler"
    } else {
        return;
    };
    platform::enter_fatal();
    kprintln!("KERNEL: PSRAM allocator used {why}: halting");
    platform::exit(4);
}

fn with<R>(f: impl FnOnce(&mut Palloc) -> R) -> R {
    on_core0();
    // SAFETY: core 0 outside any trap handler (both checked above), so this is the only live reference.
    f(unsafe { ALLOC.get() })
}

pub fn set_quota(owner: usize, bytes: usize) -> Result<(), Error> {
    with(|a| a.set_quota(owner, bytes))
}
pub fn alloc(owner: usize, kind: Kind, len: usize) -> Result<(Handle, Block), Error> {
    with(|a| a.alloc(owner, kind, len, &mut CachedZero))
}
/// One budgeted pass of the deferred zeroing (`Palloc::scrub_some`, #750 L3): at most `SCRUB_PASS` bytes of freed
/// large blocks and queued start ranges. Returns the bytes zeroed.
pub fn scrub_some() -> usize {
    with(|a| a.scrub_some(palloc::SCRUB_PASS, &mut CachedZero))
}
/// (fallbacks, failed passes) of the deferred zeroing since boot (`Palloc::scrub_counts`).
pub fn scrub_counts() -> (u32, u32) {
    with(|a| a.scrub_counts())
}
/// Bytes still queued for the deferred zeroing (`Palloc::scrub_pending`).
#[allow(dead_code)] // only check-b's fault diagnostics (perf) read it
pub fn scrub_pending() -> usize {
    with(|a| a.scrub_pending())
}
/// A zeroed block for `owner` holding `req` bytes, zeroing at most one chunk now (`Palloc::alloc_scrubbed`, #750 L3):
/// `Dirty` while the block's range waits for the scrub passes; retry.
pub fn alloc_scrubbed(
    owner: usize,
    kind: Kind,
    req: usize,
    purpose: Purpose,
    life: Life,
    within: (usize, usize),
) -> Result<(Handle, Block), Error> {
    with(|a| a.alloc_scrubbed(owner, kind, req, purpose, life, within, &mut CachedZero))
}
/// The block of `len` bytes at physical `off` for `owner`: an image's link place (#659, `Palloc::alloc_at`).
pub fn alloc_at(owner: usize, kind: Kind, off: usize, len: usize) -> Result<(Handle, Block), Error> {
    with(|a| a.alloc_at(owner, kind, off, len, &mut CachedZero))
}
/// A zeroed block of the kernel's own (#742): no quota, never in an app's view. Free it with `free_kernel`.
#[cfg_attr(feature = "check", allow(dead_code))] // the gfx bench is prod-only
pub fn alloc_kernel(kind: Kind, req: usize, purpose: Purpose, life: Life) -> Result<(Handle, Block), Error> {
    with(|a| a.alloc_kernel(kind, req, purpose, life, &mut CachedZero))
}
/// `alloc_kernel`, zeroing at most `budget` bytes now (`Palloc::alloc_kernel_stepped`, #967): `Dirty` while there is more
/// to zero; call again.
#[cfg_attr(not(shm_palloc), allow(dead_code))]
pub fn alloc_kernel_stepped(
    kind: Kind,
    req: usize,
    purpose: Purpose,
    life: Life,
    budget: usize,
) -> Result<(Handle, Block), Error> {
    with(|a| a.alloc_kernel_stepped(kind, req, purpose, life, budget, &mut CachedZero))
}
/// Give a kernel block back, zeroed. Ok(false): freed, but the zeroing failed (the pages are zeroed before reuse).
#[cfg_attr(feature = "check", allow(dead_code))]
pub fn free_kernel(h: Handle) -> Result<bool, Error> {
    with(|a| a.free_kernel(h, &mut CachedZero))
}
/// Give an SHM object's block back (#792): `Palloc::free_shm` (a live SHM kernel block of this generation, else `BadHandle`).
#[cfg_attr(not(shm_palloc), allow(dead_code))]
pub fn free_shm(h: Handle) -> Result<bool, Error> {
    with(|a| a.free_shm(h, &mut CachedZero))
}
/// The allocator's books (#742).
#[allow(dead_code)] // the console's `mem` line reads it (#741 W1-b)
pub fn stats() -> Stats {
    with(|a| a.stats())
}
/// The app memory counters (#659 W2 A): bytes held and live blocks, over the processes' (the kernel's own blocks, the
/// gfx bench's scratch among them, are in `stats()`).
pub fn mem() -> lichen_kcore::life::Mem {
    with(|a| {
        let apps = |b: &Block| b.owner < palloc::OWNERS;
        lichen_kcore::life::Mem {
            bytes: a.blocks().filter(apps).map(|b| b.len).sum(),
            blocks: a.blocks().filter(apps).count(),
        }
    })
}
/// Whether `at` lies just below a data block of process `owner` (`Palloc::below_data`).
#[cfg_attr(feature = "check", allow(dead_code))]
#[inline(never)] // else it lands in the serve loop, and that grows by more
pub fn below_data(owner: usize, at: usize) -> bool {
    with(|a| a.below_data(owner, at))
}
pub fn usage(owner: usize) -> usize {
    with(|a| a.usage(owner))
}
fn block(owner: usize, h: Handle) -> Option<Block> {
    with(|a| a.block(owner, h))
}

/// `owner`'s live block `h` for a view that `hart` loads: its U region (the cached alias, `u_region_ok`) and tag.
/// Build the view with `view`, load it only on `hart`, and pass it to `pmp::view_dropped` when it goes. None for a
/// stale, revoked or foreign handle.
pub fn grant(owner: usize, h: Handle, hart: usize) -> Option<Grant> {
    with(|a| a.grant(owner, h, hart)).ok()
}

/// The PSRAM view of `regions` (the grants' regions among them) from `grants`, all of one owner for one hart
/// (`Palloc::view`, #670): one live view per owner and hart, so the owner's current view there must be handed in
/// `replaces` (taken on success, left on an error). `ViewLive` without it, `BadView` for an unsafe plan, PSRAM no
/// grant covers, a stale grant, or one the hart already acknowledged.
#[must_use = "the view must be kept (and later passed to pmp::view_dropped), or its blocks are never reaped"]
pub fn view(regions: &[Region], grants: &[Grant], replaces: &mut Option<View>) -> Result<View, Error> {
    let g = crate::pmp::gran();
    let plan = lichen_kcore::pmp::plan(regions, g).map_err(|_| Error::BadView)?;
    with(|a| a.view(plan, g, grants, replaces, &crate::pmp::Published))
}

/// Copy `code` into `owner`'s exec block `h` and make it visible to instruction fetch (both ICaches, `fence.i` on
/// core 0). False for a stale or foreign handle, a data block, code that does not fit, or a failed cache operation
/// (the code must not run then).
pub fn load_code(owner: usize, h: Handle, code: &[u32]) -> bool {
    let Some(b) = block(owner, h).filter(|b| b.kind == Kind::Exec && code.len() * 4 <= b.len) else { return false };
    let Some(a) = map::cached_range(b.off, b.len) else { return false };
    // SAFETY: the owner's live exec block (looked up above), mapped; on core 0 with no U running.
    let synced = unsafe {
        core::ptr::copy_nonoverlapping(code.as_ptr(), a as *mut u32, code.len());
        hw::cache::sync_icache(a, code.len() * 4) == 0
    };
    // Like the zeroing: code whose writes may not have reached the chip must not run (review-621 low). The flags are
    // sticky (nothing clears them), so once set, every code load and every zeroing fails until the next boot: fail
    // closed on purpose, a controller that dropped data once is not trusted again (review-664 F6).
    synced && mspi_errors() == 0
}

/// `load_code` for an image as the build embeds it (bytes, any alignment): copied into `owner`'s exec block `h` and
/// made visible to instruction fetch on both cores. Loading while core 1 runs other processes from PSRAM is fine: the
/// block belongs to no live process yet (no view reaches it), and `sync_icache` drops only this range.
pub fn load_image(owner: usize, h: Handle, img: &[u8]) -> bool {
    let Some(b) = block(owner, h).filter(|b| b.kind == Kind::Exec && img.len() <= b.len) else { return false };
    let Some(a) = map::cached_range(b.off, b.len) else { return false };
    // SAFETY: the owner's live exec block (looked up above), mapped; on core 0 (`block` checked it); no view of any
    // hart reaches it yet, so nothing executes or reads it meanwhile.
    let synced = unsafe {
        core::ptr::copy_nonoverlapping(img.as_ptr(), a as *mut u8, img.len());
        hw::cache::sync_icache(a, img.len()) == 0
    };
    synced && mspi_errors() == 0
}

/// Write the cached lines of `[off, off + len)` back to the chip (they stay cached). False if the range is not an
/// arena's or the sync failed.
pub fn writeback(off: usize, len: usize) -> bool {
    on_core0();
    // SAFETY: core 0 (checked), the one user of the cache sync registers.
    map::cached_range(off, len).is_some_and(|a| unsafe { map::cache_writeback(a, len) } == 0)
}

/// Do `len` bytes at the cached address `addr` lie wholly inside one data block of process `owner`'s own (`Palloc::owns_data`,
/// #874)? Core 0 only.
#[cfg_attr(not(feature = "blk"), allow(dead_code))] // the sound output, cold code of the images with `blk`, asks
pub fn owns_data(owner: usize, addr: usize, len: usize) -> bool {
    with(|a| a.owns_data(owner, addr, len))
}

/// Does either hart's loaded view (per the shadows) reach `b` through either alias?
fn reachable(b: &Block) -> bool {
    let c = palloc::CACHED_BASE + b.off;
    let u = UNCACHED_BASE + b.off;
    crate::pmp::any_shadow_grants(c, c + b.len) || crate::pmp::any_shadow_grants(u, u + b.len)
}

/// Every block of `owner` back, zeroed: the reaper for a process's end, run by core 0. Revokes them first (no grant
/// after, even when nothing is freed; the owner gets no new block until the reap went through). Nothing is freed on
/// `Err(Visible)` (a hart's loaded view, per its shadow, still reaches one: that hart must load another view) or
/// `Err(InView)` (a hart it was granted to has not acknowledged: `pmp::view_dropped` there, then a switch or
/// `pmp::ack_drops`). Ok(false): freed, but a zeroing failed, so those pages stay dirty and are zeroed before the
/// next grant.
pub fn release_owner(owner: usize) -> Result<bool, Error> {
    with(|a| {
        a.revoke(owner);
        if a.blocks().any(|b| b.owner == owner && reachable(&b)) {
            return Err(Error::Visible);
        }
        a.release_owner(owner, &crate::pmp::Published, &mut CachedZero)
    })
}

/// M's cached view of physical offset `off` (one word).
pub fn read_cached(off: usize) -> u32 {
    assert!(off & 3 == 0, "unaligned PSRAM word");
    let a = map::cached_addr(off).unwrap_or_else(|| platform::exit(4));
    // SAFETY: `a` is the mapped cached alias of `off` (cached_addr refuses the hole and the end), 4-byte aligned.
    unsafe { core::ptr::read_volatile(a as *const u32) }
}

/// The chip's content at `off` (diagnostics): `map::uncached_read32`, which with the ECC on writes the word's line back,
/// drops it and reads it through the cached alias (#917). Core 0 only (the cache sync registers, review-917b L3). The
/// #917 diagnostic word's read; no prod path uses it.
#[allow(dead_code)]
pub fn read_uncached(off: usize) -> u32 {
    on_core0();
    // SAFETY: `off` is in a mapped page (callers pass arena offsets) and 4-byte aligned (asserted inside); core 0.
    unsafe { map::uncached_read32(off) }
}

/// The chip's content at `off`, for checks that a write-back happened: `map::chip_read32`, which with the ECC on drops
/// the word's line *without* writing it back, so a missing write-back still shows (review-917b M3). The line's unwritten
/// bytes are lost: only for blocks the caller wrote back whole. Core 0 only.
#[cfg_attr(not(feature = "check"), allow(dead_code))]
pub fn read_chip(off: usize) -> u32 {
    on_core0();
    // SAFETY: as `read_uncached`; the callers' blocks are their own and written back.
    unsafe { map::chip_read32(off) }
}
