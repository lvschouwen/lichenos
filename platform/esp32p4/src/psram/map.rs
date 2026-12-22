//! PSRAM address space: the MMU pages that put the chip at 0x4800_0000 (cached) and 0x8800_0000 (uncached alias),
//! and the cache maintenance (ported from IDF's patched write-back, see `sync`). Entries as in ESP-IDF v6.1 `ext_mem_defs.h` (SOC_MMU_PSRAM_VALID
//! bit 11, SOC_MMU_ACCESS_PSRAM bit 10, 64 KB pages, 1024 entries) written through the PSRAM controller's MMU window
//! (index register SPIMEM2 + 0x380, content register + 0x37C), as the #609 probe did.
//!
//! Chip reads past the caches (#917): with the MSPI ECC on, the uncached alias cannot be read (a word load is no whole
//! 16-byte group), so `uncached_read32` and `chip_read32` drop the word's line and read it through the cached alias.
use crate::mmio::write32;
use crate::psram::regs::SPIMEM2;

/// Virtual base of the cached alias (SOC_MMU_PSRAM_VADDR_BASE).
pub const CACHED_BASE: usize = 0x4800_0000;
/// Offset of the uncached alias (SOC_NON_CACHEABLE_OFFSET_PSRAM): the same bytes at CACHED_BASE + 0x4000_0000. Not public:
/// single-word stores through it flip bit 8 on this chip (#620), so PSRAM is written through the cached alias (`cached_addr`) with
/// `cache_writeback_invalidate` where the data must reach the chip. Diagnostic reads go through `uncached_read32` or
/// `chip_read32`, which do not load through it while the ECC is on (#917).
pub(crate) const UNCACHED_OFFSET: usize = 0x4000_0000;
pub const PAGE_BYTES: usize = 0x1_0000;
pub const MMU_ENTRIES: usize = 1024;
/// The chip (MR2 density, 32 MB).
pub const CHIP_BYTES: usize = 32 << 20;
/// What the kernel maps: the cache side's address space with ECC on (#917), 7/8 of the chip (28 MB). Logical addresses
/// past it would convert beyond the chip's end, so their MMU pages stay invalid (`map_pages`).
pub const MAPPED_BYTES: usize = crate::psram::regs::ecc_usable(CHIP_BYTES);

const MMU_CONTENT: usize = SPIMEM2 + 0x37C;
const MMU_INDEX: usize = SPIMEM2 + 0x380;
const MMU_VALID: u32 = 1 << 11;
const MMU_ACCESS_PSRAM: u32 = 1 << 10;

/// Offsets `[EXCLUDED_START, EXCLUDED_END)` (controller addresses: with ECC no longer the chip cells #620 found, see
/// `palloc::HOLE_START`) are never handed out (#620): uncached single-word writes of address-like data
/// corrupt bit 8 there on this chip, and the workaround keeps allocators and DMA out of the range. Its MMU pages stay unmapped.
pub const EXCLUDED_START: usize = 0x54_0000;
pub const EXCLUDED_END: usize = 0x5C_0000;

/// Does `[off, off + len)` touch the excluded range? A range that wraps the address space counts as touching.
pub const fn overlaps_excluded(off: usize, len: usize) -> bool {
    match off.checked_add(len) {
        None => true,
        Some(end) => len != 0 && off < EXCLUDED_END && end > EXCLUDED_START,
    }
}

/// The first offset at or after `off` where `[o, o + len)` avoids the excluded range and fits in `MAPPED_BYTES`; `None` if there
/// is none (or the arithmetic overflows).
pub const fn next_usable(off: usize, len: usize) -> Option<usize> {
    let o = if overlaps_excluded(off, len) {
        if off < EXCLUDED_END {
            EXCLUDED_END
        } else {
            return None; // overflowing or beyond the chip: nothing at or after `off`
        }
    } else {
        off
    };
    match o.checked_add(len) {
        Some(end) if end <= MAPPED_BYTES && !overlaps_excluded(o, len) => Some(o),
        _ => None,
    }
}

/// Cached-alias address of a physical PSRAM offset (the only alias PSRAM is written through); `None` for the excluded range and
/// for offsets outside the mapped chip.
pub const fn cached_addr(off: usize) -> Option<usize> {
    cached_range(off, 1)
}

/// Cached-alias address of the start of `[off, off + len)`; `None` if the range touches the excluded range or leaves the chip.
pub const fn cached_range(off: usize, len: usize) -> Option<usize> {
    if len == 0 || overlaps_excluded(off, len) {
        return None;
    }
    match off.checked_add(len) {
        Some(end) if end <= MAPPED_BYTES => Some(CACHED_BASE + off),
        _ => None,
    }
}

/// Whether the controller runs the MSPI ECC (#917): `psram::init` sets it from the read-back enables.
static ECC_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Record whether the ECC is on (`psram::init`, from the registers it read back).
pub fn set_ecc(on: bool) {
    ECC_ON.store(on, core::sync::atomic::Ordering::Relaxed);
}

/// Whether the ECC is on (the last `psram::init`).
pub fn ecc_on() -> bool {
    ECC_ON.load(core::sync::atomic::Ordering::Relaxed)
}

/// One word as the chip holds it (diagnostics, the framebuffer read-backs). Without ECC a load through the uncached alias,
/// past every cache. With the MSPI ECC (#917) that load returns wrong bytes: the controller decodes whole 16-byte groups
/// only (IDF's MSPI alignment, 16 B in address and size), and only a cache line fill is one. So the word's lines are
/// written back and dropped, and the word read through the cached alias: its line comes from the chip again. The
/// write-back first means a line the CPU changed reaches the chip before it is read (nothing is lost, and a missing
/// write-back of the caller's can no longer show here).
///
/// # Safety
/// The page of `off` must be mapped (`map_identity`, or `map_identity_with_hole` for the excluded range); `off` 4-byte
/// aligned; with ECC on, the cache sync registers' one caller (core 0).
pub unsafe fn uncached_read32(off: usize) -> u32 {
    unsafe {
        assert!(off < MAPPED_BYTES && off & 3 == 0);
        if ecc_on() {
            let a = CACHED_BASE + off;
            let synced = cache_writeback_invalidate(a, 4) == 0;
            let w = core::ptr::read_volatile(a as *const u32);
            // a timed-out sync leaves the cache's copy in place, not the chip's: return its complement, which differs
            // from what the caller wrote, so its check fails rather than pass on bytes the chip was never asked for
            return if synced { w } else { !w };
        }
        core::ptr::read_volatile((CACHED_BASE + UNCACHED_OFFSET + off) as *const u32)
    }
}

/// One word as the chip holds it, for checks that a write-back happened: without ECC the uncached alias (as
/// `uncached_read32`); with the MSPI ECC the word's line is dropped from the data caches *without* a write-back and the
/// word read through the cached alias, so a line the caller changed but never wrote back reads as the chip's old bytes,
/// which the check then catches (review-917b M3). A failed drop returns the complement of the cached word (the check fails).
///
/// # Safety
/// As `uncached_read32`, and the word's line (128 bytes) must hold nothing unwritten that anyone still needs: it is
/// discarded (callers check whole blocks or framebuffers they wrote back themselves).
pub unsafe fn chip_read32(off: usize) -> u32 {
    unsafe {
        assert!(off < MAPPED_BYTES && off & 3 == 0);
        if !ecc_on() {
            return core::ptr::read_volatile((CACHED_BASE + UNCACHED_OFFSET + off) as *const u32);
        }
        let a = CACHED_BASE + off;
        #[cfg(target_arch = "riscv32")]
        // SAFETY: a fence only orders this hart's accesses: earlier loads and stores before the ROM's invalidate
        // (review-917b L5), as `sync` does before its SYNC_CTRL store.
        core::arch::asm!("fence iorw, iorw", options(nostack));
        let dropped = cache_invalidate(a, 4) == 0;
        #[cfg(target_arch = "riscv32")]
        // SAFETY: a fence only orders this hart's accesses: the load below after the ROM's invalidate.
        core::arch::asm!("fence iorw, iorw", options(nostack));
        let w = core::ptr::read_volatile(a as *const u32);
        if dropped {
            w
        } else {
            !w
        }
    }
}

/// MMU content word of a mapping to physical page `ppage` (psram page numbers are below 1024).
pub const fn mmu_word(ppage: u32) -> u32 {
    (ppage & 0x3FF) | MMU_VALID | MMU_ACCESS_PSRAM
}

/// Which window pages are mapped right now (one bit per 64 KB page): the cache lines of a page that is about to lose its entry
/// must be written back and dropped while the entry still exists.
static MAPPED: [core::sync::atomic::AtomicU32; MMU_ENTRIES / 32] =
    [const { core::sync::atomic::AtomicU32::new(0) }; MMU_ENTRIES / 32];

fn is_mapped(p: usize) -> bool {
    MAPPED[p / 32].load(core::sync::atomic::Ordering::Relaxed) & (1 << (p % 32)) != 0
}
fn set_mapped(p: usize, on: bool) {
    let (w, m) = (&MAPPED[p / 32], 1u32 << (p % 32));
    if on {
        w.fetch_or(m, core::sync::atomic::Ordering::Relaxed);
    } else {
        w.fetch_and(!m, core::sync::atomic::Ordering::Relaxed);
    }
}

/// The next run of pages at or after `from` (below `pages`) for which `valid` is true, as `(start, count)`.
pub fn next_run(valid: &dyn Fn(usize) -> bool, from: usize, pages: usize) -> Option<(usize, usize)> {
    let mut p = from;
    while p < pages && !valid(p) {
        p += 1;
    }
    if p >= pages {
        return None;
    }
    let start = p;
    while p < pages && valid(p) {
        p += 1;
    }
    Some((start, p - start))
}

/// Apply `f(address, bytes)` to every run of pages for which `valid` is true; returns the sum of its results.
unsafe fn for_runs(valid: &dyn Fn(usize) -> bool, pages: usize, f: unsafe fn(usize, usize) -> i32) -> i32 {
    unsafe {
        let (mut failed, mut from) = (0, 0);
        while let Some((start, n)) = next_run(valid, from, pages) {
            failed += f(CACHED_BASE + start * PAGE_BYTES, n * PAGE_BYTES);
            from = start + n;
        }
        failed
    }
}

/// What a remap does to the entry of page `p`: `Some(valid)` = write it (the new word, or 0 to clear it). Every page inside
/// the new map is written, and every page outside it is cleared, mapped in the shadow or not: the MMU entries survive a
/// software reset while the shadow starts empty, so an earlier image's 32 MB map would otherwise leave pages past the
/// ECC-usable 28 MB valid (#917), addresses that convert beyond the chip.
pub const fn entry_update(_was_mapped: bool, p: usize, pages: usize, new_valid: bool) -> Option<bool> {
    if p < pages {
        Some(new_valid)
    } else {
        Some(false)
    }
}

/// IDF's order for a remap: write back and invalidate the pages mapped NOW (dirty lines reach PSRAM through the old entries, and
/// pages that lose their entry leave nothing cached), write the new entries, then invalidate the pages that are valid now
/// (nothing of an older mapping survives). Returns the number of failed cache operations (0 = fine).
unsafe fn map_pages(pages: usize, with_hole: bool) -> i32 {
    unsafe {
        assert!(pages <= MMU_ENTRIES);
        let new_valid = |p: usize| with_hole || !overlaps_excluded(p * PAGE_BYTES, PAGE_BYTES);
        let mut failed = for_runs(&is_mapped, MMU_ENTRIES, cache_writeback_invalidate);
        for p in 0..MMU_ENTRIES {
            if let Some(on) = entry_update(is_mapped(p), p, pages, new_valid(p)) {
                write32(MMU_INDEX, p as u32);
                write32(MMU_CONTENT, if on { mmu_word(p as u32) } else { 0 });
                set_mapped(p, on);
            }
        }
        failed += for_runs(&|p| p < pages && new_valid(p), MMU_ENTRIES, cache_invalidate);
        failed
    }
}

/// Map virtual pages `0..pages` of the PSRAM window to physical pages `0..pages` (64 KB pages), leaving the excluded range's pages
/// unmapped (their MMU entries are written invalid).
///
/// # Safety
/// Writes the PSRAM MMU: only after `init` reached `Upto::Tuned`; `pages` at most `MMU_ENTRIES`. Returns 0, or the number of
/// cache syncs that timed out. The shadow of mapped pages starts at zero: that relies on callers running
/// `cache_invalidate_all_l2` first (nothing of an unknown earlier mapping is cached) and on nothing else writing the PSRAM MMU.
pub unsafe fn map_identity(pages: usize) -> i32 {
    unsafe { map_pages(pages, false) }
}

/// As `map_identity` but also maps the excluded range: for the diagnostics that test the hole and nothing else.
///
/// # Safety
/// As `map_identity`; nothing but diagnostics may use the hole.
pub unsafe fn map_identity_with_hole(pages: usize) -> i32 {
    unsafe { map_pages(pages, true) }
}

// ---- cache maintenance ----------------------------------------------------------------------------------------------------
// CACHE_SYNC registers of the cache controller (soc/cache_reg.h, hw_ver1)
const CACHE: usize = 0x3FF1_0000;
const SYNC_CTRL: usize = CACHE + 0x98;
const SYNC_MAP: usize = CACHE + 0x9C;
const SYNC_ADDR: usize = CACHE + 0xA0;
const SYNC_SIZE: usize = CACHE + 0xA4;
const L1D_BLOCKSIZE: usize = CACHE + 0x1C;
const L2_BLOCKSIZE: usize = CACHE + 0x27C;
const WRITEBACK_ENA: u32 = 0x4;
const WRITEBACK_INVALIDATE_ENA: u32 = 0x8;
const SYNC_DONE: u32 = 0x10;

/// Line size in bytes from a `*_BLOCKSIZE_CONF` register (one-hot, bit 2 = 32 B, bit 3 = 64 B, bit 4 = 128 B).
pub const fn line_bytes_from_reg(reg: u32) -> usize {
    if reg == 0 {
        64
    } else {
        1usize << (reg.trailing_zeros() + 3)
    }
}

/// IDF's patched write-back range (`esp_rom/patches/esp_rom_cache_writeback_esp32p4_esp32s31.c`): address down and size up to the
/// larger of the L1 and L2 line.
pub const fn align_to_line(addr: u32, size: u32, line: u32) -> (u32, u32) {
    let plus = addr & (line - 1);
    let size = size + plus;
    (addr - plus, (size + line - 1) & !(line - 1))
}

/// The aligned `(address, size)` a sync operation gets for `[addr, addr + len)`, or `None` for an empty range (SYNC_SIZE 0 means
/// the whole cache). Panics for a range of 128 MB or more or one that runs past the 32-bit address space.
pub const fn sync_range(addr: u32, len: u32, line: u32) -> Option<(u32, u32)> {
    assert!(len < (1 << 27), "cache sync range too large");
    if len == 0 {
        return None;
    }
    if addr.checked_add(len).is_none() {
        panic!("cache sync range wraps");
    }
    let plus = addr & (line - 1);
    let Some(size) = len.checked_add(plus) else { panic!("cache sync range wraps") };
    let Some(rounded) = size.checked_add(line - 1) else { panic!("cache sync range wraps") };
    Some((addr - plus, rounded & !(line - 1)))
}

/// Polls of SYNC_DONE before a sync gives up (50 M polls of a few cycles each: seconds, far beyond the longest legitimate sync).
const SYNC_SPINS: u32 = 50_000_000;

/// The two sync latches (#684). `broken`: a shared sync timed out, the controller may still be busy, so every caller
/// refuses until the program restarts. `display_failed`: a display write-back timed out; only the display stops
/// (scan-out degrades to console-only) and palloc's scrub keeps working.
struct SyncFlags {
    broken: core::sync::atomic::AtomicBool,
    display_failed: core::sync::atomic::AtomicBool,
}
impl SyncFlags {
    const fn new() -> Self {
        use core::sync::atomic::AtomicBool;
        SyncFlags { broken: AtomicBool::new(false), display_failed: AtomicBool::new(false) }
    }
}
static FLAGS: SyncFlags = SyncFlags::new();

/// Who started a sync, i.e. which latch its timeout sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Caller {
    Shared,
    Display,
}

/// The sync registers as the latch logic sees them (review-684 M1): `Regs` on the hardware, a scripted controller in
/// the host tests.
trait SyncRegs {
    /// SYNC_CTRL reports DONE.
    fn done(&mut self) -> bool;
    /// The larger of the L1D and L2 line, in bytes.
    fn line(&mut self) -> u32;
    /// Program SYNC_MAP, SYNC_ADDR and SYNC_SIZE.
    fn set_range(&mut self, addr: u32, size: u32);
    /// Write SYNC_CTRL, which starts the operation.
    fn start(&mut self, op: u32);
}

/// The cache controller itself. Every method is `inline(always)`, so the code stays inside its `.text.ram` caller.
struct Regs;
impl SyncRegs for Regs {
    #[inline(always)]
    fn done(&mut self) -> bool {
        // SAFETY: a read of the cache controller's SYNC_CTRL, no side effect.
        unsafe { core::ptr::read_volatile(SYNC_CTRL as *const u32) & SYNC_DONE != 0 }
    }
    #[inline(always)]
    fn line(&mut self) -> u32 {
        // SAFETY: reads of the cache controller's block-size registers, no side effect.
        let (l1, l2) = unsafe {
            (
                core::ptr::read_volatile(L1D_BLOCKSIZE as *const u32),
                core::ptr::read_volatile(L2_BLOCKSIZE as *const u32),
            )
        };
        line_bytes_from_reg(l1).max(line_bytes_from_reg(l2)) as u32
    }
    #[inline(always)]
    fn set_range(&mut self, addr: u32, size: u32) {
        // SAFETY: the sync registers; the callers (`sync`, `sync_display`) are the controller's only users, one at a time.
        unsafe {
            core::ptr::write_volatile(SYNC_MAP as *mut u32, MAP_DATA);
            core::ptr::write_volatile(SYNC_ADDR as *mut u32, addr);
            core::ptr::write_volatile(SYNC_SIZE as *mut u32, size);
        }
    }
    #[inline(always)]
    fn start(&mut self, op: u32) {
        // SAFETY: as `set_range`.
        unsafe { core::ptr::write_volatile(SYNC_CTRL as *mut u32, op) }
    }
}

/// Poll DONE at most `spins` times; false if it never came.
#[inline(always)]
fn wait_done<R: SyncRegs>(r: &mut R, spins: u32) -> bool {
    let mut n = 0;
    while !r.done() {
        n += 1;
        if n > spins {
            return false;
        }
    }
    true
}

/// One sync operation and its latch decisions (review-684 M1, host-tested): 0 when the controller reported DONE twice,
/// 1 on a timeout or while `broken` is set. A timeout latches `broken` for a shared caller and only `display_failed`
/// for the display. While `display_failed` is set, the timed-out display operation may still run: wait for it first,
/// and if it never ends the controller is broken for everyone.
#[inline(always)]
fn sync_with<R: SyncRegs>(r: &mut R, f: &SyncFlags, who: Caller, op: u32, addr: u32, len: u32, spins: u32) -> i32 {
    use core::sync::atomic::Ordering::Relaxed;
    if f.broken.load(Relaxed) {
        return 1;
    }
    if f.display_failed.load(Relaxed) && !wait_done(r, spins) {
        f.broken.store(true, Relaxed);
        return 1;
    }
    let Some((a, s)) = sync_range(addr, len, r.line()) else { return 0 };
    r.set_range(a, s);
    // IDF issues the operation twice, "to avoid sync loss": the ROM versions do it once and are replaced in IDF on the P4
    for _ in 0..2 {
        r.start(op);
        if !wait_done(r, spins) {
            let latch = match who {
                Caller::Shared => &f.broken,
                Caller::Display => &f.display_failed,
            };
            latch.store(true, Relaxed);
            return 1;
        }
    }
    0
}

/// `display_writeback`'s decisions over a range `ScanoutBuf::range` already checked (None = it left the buffer).
#[inline(always)]
fn display_with<R: SyncRegs>(
    r: &mut R,
    f: &SyncFlags,
    range: Option<(u32, u32)>,
    spins: u32,
) -> Result<(), DisplaySync> {
    use core::sync::atomic::Ordering::Relaxed;
    let (addr, len) = range.ok_or(DisplaySync::Range)?;
    if f.broken.load(Relaxed) {
        return Err(DisplaySync::Broken);
    }
    if f.display_failed.load(Relaxed) {
        return Err(DisplaySync::Failed);
    }
    match sync_with(r, f, Caller::Display, WRITEBACK_ENA, addr, len, spins) {
        0 => Ok(()),
        _ if f.broken.load(Relaxed) => Err(DisplaySync::Broken),
        _ => Err(DisplaySync::Timeout),
    }
}

/// One shared sync operation (sticky failure: after one timeout every later call returns 1 without touching the
/// controller); 0 when the controller reported DONE twice, 1 on a timeout. Lives in RAM (`.text.ram`: the linker script
/// must keep that input section in internal RAM) and touches registers directly, so it stays safe once the code runs from
/// flash or PSRAM and the operation covers the lines of the code itself.
#[inline(never)]
#[unsafe(link_section = ".text.ram.cache_sync")]
unsafe fn sync(ctrl_op: u32, addr: usize, len: usize) -> i32 {
    // The caller's memory stores (a fill, a zeroing) must be ordered before the SYNC_CTRL store that starts the
    // operation (I/O): `rw, rw` would not order them against the device write (as in `cache::sync_icache`, #621 M1).
    #[cfg(target_arch = "riscv32")]
    // SAFETY: a fence touches no state of its own; it only orders this hart's accesses.
    unsafe {
        core::arch::asm!("fence iorw, iorw", options(nostack))
    };
    let rc = sync_with(&mut Regs, &FLAGS, Caller::Shared, ctrl_op, addr as u32, len as u32, SYNC_SPINS);
    // and the caller's loads after the operation (DONE was polled through I/O): a read of a dropped line must not be
    // taken before the drop is complete (review-917b L1)
    #[cfg(target_arch = "riscv32")]
    // SAFETY: as above.
    unsafe {
        core::arch::asm!("fence iorw, iorw", options(nostack))
    };
    rc
}

/// The display's write-back (#684), in RAM like `sync`.
#[inline(never)]
#[unsafe(link_section = ".text.ram.cache_sync_display")]
unsafe fn sync_display(range: Option<(u32, u32)>) -> Result<(), DisplaySync> {
    // As in `sync`: the CPU's pixel stores before the SYNC_CTRL store.
    #[cfg(target_arch = "riscv32")]
    // SAFETY: as in `sync`.
    unsafe {
        core::arch::asm!("fence iorw, iorw", options(nostack))
    };
    let r = display_with(&mut Regs, &FLAGS, range, SYNC_SPINS);
    // As in `sync` (review-917b L9): the caller's accesses after the write-back (the scan-out resume's register writes,
    // which must see the re-armed ring in memory) are ordered after DONE was polled, not left to I/O ordering.
    #[cfg(target_arch = "riscv32")]
    // SAFETY: as in `sync`.
    unsafe {
        core::arch::asm!("fence iorw, iorw", options(nostack))
    };
    r
}

/// Write dirty lines of `[addr, addr + len)` back to PSRAM, keeping them cached (IDF's patched `Cache_WriteBack_Addr`). Returns 0,
/// or 1 if the controller never reported DONE. An empty range does nothing.
///
/// # Safety
/// Cache controller registers; one caller.
pub unsafe fn cache_writeback(addr: usize, len: usize) -> i32 {
    unsafe { sync(WRITEBACK_ENA, addr, len) }
}

/// Write dirty lines back, then drop the range (IDF's patched `Cache_WriteBack_Invalidate_Addr`). Returns 0, or 1 on a timeout.
///
/// # Safety
/// Cache controller registers; one caller.
pub unsafe fn cache_writeback_invalidate(addr: usize, len: usize) -> i32 {
    unsafe { sync(WRITEBACK_INVALIDATE_ENA, addr, len) }
}

/// Why `display_writeback` did not write back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplaySync {
    /// The range is empty or leaves the framebuffer.
    Range,
    /// A display sync timed out earlier (this boot): the display stays off.
    Failed,
    /// This sync timed out now: the display stays off from here.
    Timeout,
    /// The shared controller is marked broken: nothing syncs any more.
    Broken,
}

/// Write the CPU's pixels in `[off, off + len)` of the framebuffer back to PSRAM (L1D and L2; the lines stay cached), so
/// the scan-out DMA, which reads PSRAM behind the caches, sees them (#684). Write-back only: the DMA never writes the
/// framebuffer, so nothing needs invalidating. A timeout latches the display's failure, never the shared one
/// (`display_with`).
///
/// # Safety
/// Cache controller registers, one caller at a time: core 0, outside any trap handler (the kernel's wrapper checks).
pub unsafe fn display_writeback(fb: &crate::dma::ScanoutBuf, off: u32, len: u32) -> Result<(), DisplaySync> {
    unsafe { sync_display(fb.range(off, len)) }
}

/// Write the scan-out ring's items back from the L1 data cache (#917 re-arm, #939 review-917ecc L6): a display sync like
/// `display_writeback`, so a timeout latches only the display's failure and palloc's scrubs and the other syncs keep
/// working. `base`, `len`: the ring (`dma::ring_base`, `dma::RING_BYTES`), which `DmaMap::ring` checks at boot.
///
/// # Safety
/// As `display_writeback`.
pub(crate) unsafe fn ring_writeback(base: u32, len: u32) -> Result<(), DisplaySync> {
    unsafe { sync_display(ring_range(base, len)) }
}

/// The ring's sync range: None (`DisplaySync::Range`) when it is empty or wraps.
const fn ring_range(base: u32, len: u32) -> Option<(u32, u32)> {
    match base.checked_add(len) {
        Some(_) if len != 0 => Some((base, len)),
        _ => None,
    }
}

/// Has a display write-back timed out this boot?
pub fn display_sync_failed() -> bool {
    FLAGS.display_failed.load(core::sync::atomic::Ordering::Relaxed)
}

const ROM_CACHE_INVALIDATE_ADDR: usize = 0x4FC0_03E4;
/// CACHE_MAP_L1_DCACHE | CACHE_MAP_L2_CACHE (rom/cache.h)
const MAP_DATA: u32 = (1 << 4) | (1 << 5);

const ROM_CACHE_SET_L2_MODE: usize = 0x4FC0_03D4;
const ROM_CACHE_INVALIDATE_ALL: usize = 0x4FC0_0404;
/// CACHE_MAP_L2_CACHE
const MAP_L2: u32 = 1 << 5;

/// Invalidate the whole L2 cache (IDF `cache_hal_init_l2_cache`: `Cache_Invalidate_All(CACHE_MAP_L2_CACHE)`). L2 caches only
/// external memory, so no internal-RAM data is lost. The L2 tags are not defined after a download-mode boot: a stale dirty
/// line would be written back to a random PSRAM address when its set is next used.
///
/// # Safety
/// Calls mask ROM code; discards every dirty L2 line.
pub unsafe fn cache_invalidate_all_l2() -> i32 {
    unsafe {
        let f: extern "C" fn(u32) -> i32 = core::mem::transmute(ROM_CACHE_INVALIDATE_ALL);
        f(MAP_L2)
    }
}

/// IDF `cache_hal_init_l2_cache`: `Cache_Set_L2_Cache_Mode(size, ways, line)`. v2 uses 256 KB (`CACHE_SIZE_256K` = 10), 8 ways,
/// 128 B lines (`CACHE_LINE_SIZE_128B` = 4); the ROM state after download mode has 64 B lines. Invalidate L2 afterwards.
///
/// # Safety
/// Calls mask ROM code; reconfigures the L2 cache, so nothing may be cached through it meanwhile.
pub unsafe fn cache_set_l2_mode(size_code: u32, ways: u32, line_code: u32) {
    unsafe {
        let f: extern "C" fn(u32, u32, u32) = core::mem::transmute(ROM_CACHE_SET_L2_MODE);
        f(size_code, ways, line_code)
    }
}

/// Drop `[addr, addr + len)` from the data caches without writing it back (the next cached read fetches PSRAM).
/// Returns the ROM's status (0 = ok).
///
/// # Safety
/// Calls mask ROM code; discards dirty lines in the range.
pub unsafe fn cache_invalidate(addr: usize, len: usize) -> i32 {
    unsafe {
        let f: extern "C" fn(u32, u32, u32) -> i32 = core::mem::transmute(ROM_CACHE_INVALIDATE_ADDR);
        f(MAP_DATA, addr as u32, len as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_range_maths() {
        assert!(!overlaps_excluded(0, EXCLUDED_START));
        assert!(overlaps_excluded(0, EXCLUDED_START + 1));
        assert!(overlaps_excluded(EXCLUDED_START, 4));
        assert!(overlaps_excluded(EXCLUDED_END - 4, 4));
        assert!(!overlaps_excluded(EXCLUDED_END, 4));
        assert!(!overlaps_excluded(EXCLUDED_START, 0));
        assert!(overlaps_excluded(0x50_0000, 0x20_0000));
        // wrap-around counts as touching instead of overflowing
        assert!(overlaps_excluded(usize::MAX - 3, 8));
        assert!(overlaps_excluded(usize::MAX, usize::MAX));
        // the hole is page aligned, so whole 64 KB pages are either in or out
        assert_eq!(EXCLUDED_START & (PAGE_BYTES - 1), 0);
        assert_eq!(EXCLUDED_END & (PAGE_BYTES - 1), 0);
    }

    #[test]
    fn next_usable_skips_the_hole_and_respects_the_end() {
        assert_eq!(next_usable(0x10_0000, 0x1000), Some(0x10_0000));
        assert_eq!(next_usable(EXCLUDED_START - 0x1000, 0x1000), Some(EXCLUDED_START - 0x1000));
        // a range that would run into the hole starts after it
        assert_eq!(next_usable(EXCLUDED_START - 0x1000, 0x2000), Some(EXCLUDED_END));
        assert_eq!(next_usable(EXCLUDED_START, 4), Some(EXCLUDED_END));
        assert_eq!(next_usable(EXCLUDED_END - 1, 4), Some(EXCLUDED_END));
        assert_eq!(next_usable(EXCLUDED_END, 4), Some(EXCLUDED_END));
        // the end of the chip and overflow
        assert_eq!(next_usable(MAPPED_BYTES - 0x1000, 0x1000), Some(MAPPED_BYTES - 0x1000));
        assert_eq!(next_usable(MAPPED_BYTES - 0x1000, 0x2000), None);
        assert_eq!(next_usable(usize::MAX - 1, 8), None);
        assert_eq!(next_usable(0, usize::MAX), None);
    }

    #[test]
    fn cached_addresses_refuse_the_hole_and_the_end() {
        assert_eq!(cached_addr(0x1000), Some(0x4800_1000));
        assert_eq!(cached_addr(EXCLUDED_START), None);
        assert_eq!(cached_addr(EXCLUDED_END - 1), None);
        assert_eq!(cached_addr(EXCLUDED_END), Some(CACHED_BASE + EXCLUDED_END));
        assert_eq!(cached_addr(MAPPED_BYTES), None);
        assert_eq!(cached_range(0, MAPPED_BYTES), None); // touches the hole
        assert_eq!(cached_range(EXCLUDED_END, MAPPED_BYTES - EXCLUDED_END), Some(CACHED_BASE + EXCLUDED_END));
        assert_eq!(cached_range(EXCLUDED_END, MAPPED_BYTES - EXCLUDED_END + 1), None);
        assert_eq!(cached_range(0, 0), None);
        assert_eq!(cached_range(usize::MAX, 2), None);
    }

    #[test]
    fn cache_line_maths_follows_the_idf_patch() {
        assert_eq!(line_bytes_from_reg(0x08), 64);
        assert_eq!(line_bytes_from_reg(0x10), 128);
        assert_eq!(line_bytes_from_reg(0x04), 32);
        // addr down to the line, size up: 0x48000010 + 0x30 with 128 B lines is the whole first line
        assert_eq!(align_to_line(0x4800_0010, 0x30, 128), (0x4800_0000, 128));
        assert_eq!(align_to_line(0x4800_0000, 0x1_0000, 128), (0x4800_0000, 0x1_0000));
        assert_eq!(align_to_line(0x4800_007F, 2, 64), (0x4800_0040, 128)); // straddles two lines
        assert_eq!(align_to_line(0x4800_0040, 1, 64), (0x4800_0040, 64));
    }

    #[test]
    fn remap_clears_what_the_new_map_drops() {
        // smaller remap: a page past the new end is cleared, also one the shadow does not know (an earlier image's map)
        assert_eq!(entry_update(true, 300, 200, false), Some(false));
        assert_eq!(entry_update(false, 300, 200, false), Some(false));
        // inside the new map every page is written, valid or not
        assert_eq!(entry_update(true, 10, 200, true), Some(true));
        assert_eq!(entry_update(true, 10, 200, false), Some(false));
        assert_eq!(entry_update(false, 10, 200, false), Some(false));
    }

    #[test]
    fn runs_follow_the_valid_pages() {
        let hole = |p: usize| !(0x540000 / PAGE_BYTES..0x5C0000 / PAGE_BYTES).contains(&p);
        assert_eq!(next_run(&hole, 0, 512), Some((0, 0x540000 / PAGE_BYTES)));
        assert_eq!(
            next_run(&hole, 0x540000 / PAGE_BYTES, 512),
            Some((0x5C0000 / PAGE_BYTES, 512 - 0x5C0000 / PAGE_BYTES))
        );
        assert_eq!(next_run(&hole, 0x5C0000 / PAGE_BYTES, 0x5C0000 / PAGE_BYTES), None);
        // with the hole mapped the old mapping is one run, so a remap without it writes the hole's lines back first
        let all = |p: usize| p < 512;
        assert_eq!(next_run(&all, 0, 512), Some((0, 512)));
        assert_eq!(next_run(&|_| false, 0, 512), None);
    }

    #[test]
    fn sync_range_maths() {
        assert_eq!(sync_range(0x4800_0000, 0, 128), None);
        assert_eq!(sync_range(0x4800_0010, 1, 128), Some((0x4800_0000, 128)));
        assert_eq!(sync_range(0x4800_007F, 2, 128), Some((0x4800_0000, 256)));
        assert_eq!(sync_range(0x4800_0000, 4096, 64), Some((0x4800_0000, 4096)));
    }

    #[test]
    #[should_panic(expected = "too large")]
    fn sync_range_refuses_huge() {
        sync_range(0, 1 << 27, 128);
    }

    #[test]
    #[should_panic(expected = "wraps")]
    fn sync_range_refuses_wrap() {
        sync_range(0xFFFF_FFF0, 0x20, 128);
    }

    #[test]
    fn mmu_words() {
        assert_eq!(mmu_word(0), 0xC00);
        assert_eq!(mmu_word(0x10), 0xC10);
        assert_eq!(mmu_word(511), 0xC00 | 511);
        assert_eq!(mmu_word(0xFFFF), 0xC00 | 0x3FF); // page numbers are 10 bits
    }

    /// A scripted cache controller (review-684 M1). `left` = polls until DONE (an operation still running), refilled
    /// with `busy` on every start; `stuck` = DONE never comes.
    #[derive(Default)]
    struct Ctl {
        left: u32,
        busy: u32,
        stuck: bool,
        polls: u32,
        starts: u32,
        polls_before_start: Option<u32>,
    }
    impl SyncRegs for Ctl {
        fn done(&mut self) -> bool {
            self.polls += 1;
            if self.stuck || self.left > 0 {
                self.left = self.left.saturating_sub(1);
                return false;
            }
            true
        }
        fn line(&mut self) -> u32 {
            128
        }
        fn set_range(&mut self, _: u32, _: u32) {}
        fn start(&mut self, _: u32) {
            self.polls_before_start.get_or_insert(self.polls);
            self.starts += 1;
            self.left = self.busy;
        }
    }

    const SPINS: u32 = 100;
    const FB: Option<(u32, u32)> = Some((0x4801_0000, 1440));

    fn flags(broken: bool, display_failed: bool) -> SyncFlags {
        let f = SyncFlags::new();
        f.broken.store(broken, core::sync::atomic::Ordering::Relaxed);
        f.display_failed.store(display_failed, core::sync::atomic::Ordering::Relaxed);
        f
    }
    fn latches(f: &SyncFlags) -> (bool, bool) {
        use core::sync::atomic::Ordering::Relaxed;
        (f.broken.load(Relaxed), f.display_failed.load(Relaxed))
    }
    fn shared(c: &mut Ctl, f: &SyncFlags) -> i32 {
        sync_with(c, f, Caller::Shared, WRITEBACK_ENA, 0x4800_0000, 4096, SPINS)
    }

    #[test]
    fn a_display_timeout_latches_only_the_display() {
        let (mut c, f) = (Ctl { stuck: true, ..Ctl::default() }, flags(false, false));
        assert_eq!(display_with(&mut c, &f, FB, SPINS), Err(DisplaySync::Timeout));
        assert_eq!(latches(&f), (false, true), "SYNC_BROKEN stays clear: palloc's scrub keeps working");
        assert_eq!(display_with(&mut c, &f, FB, SPINS), Err(DisplaySync::Failed));
        assert_eq!(c.starts, 1, "the display never touches the controller again");
    }

    #[test]
    fn a_shared_sync_after_a_display_timeout_waits_for_it_then_runs() {
        let (mut c, f) = (Ctl { left: 30, busy: 3, ..Ctl::default() }, flags(false, true));
        assert_eq!(shared(&mut c, &f), 0);
        assert_eq!(c.polls_before_start, Some(31), "waited out the display's operation before starting");
        assert_eq!(c.starts, 2);
        assert_eq!(latches(&f), (false, true));
        // Without an earlier display timeout nothing is polled before the start.
        let (mut c, f) = (Ctl { busy: 3, ..Ctl::default() }, flags(false, false));
        assert_eq!(shared(&mut c, &f), 0);
        assert_eq!(c.polls_before_start, Some(0));
    }

    #[test]
    fn a_display_operation_that_never_ends_breaks_the_shared_syncs() {
        let (mut c, f) = (Ctl { stuck: true, ..Ctl::default() }, flags(false, true));
        assert_eq!(shared(&mut c, &f), 1);
        assert_eq!(c.starts, 0, "no operation started on a busy controller");
        assert_eq!(latches(&f), (true, true));
        assert_eq!(shared(&mut c, &f), 1);
        assert_eq!(display_with(&mut c, &f, FB, SPINS), Err(DisplaySync::Broken));
        assert_eq!(c.starts, 0);
    }

    #[test]
    fn a_shared_timeout_breaks_everything() {
        let (mut c, f) = (Ctl { stuck: true, ..Ctl::default() }, flags(false, false));
        assert_eq!(shared(&mut c, &f), 1);
        assert_eq!(latches(&f), (true, false));
        let polls = c.polls;
        assert_eq!(shared(&mut c, &f), 1);
        assert_eq!(display_with(&mut c, &f, FB, SPINS), Err(DisplaySync::Broken));
        assert_eq!((c.starts, c.polls), (1, polls), "nothing touches the controller after it broke");
    }

    /// #939 (review-917ecc L6): a ring write-back that never finishes stops the display, not every sync.
    #[test]
    fn a_ring_timeout_latches_only_the_display() {
        let ring = ring_range(0x4FF2_0000, crate::dma::RING_BYTES);
        assert_eq!(ring, Some((0x4FF2_0000, 2048)));
        let (mut c, f) = (Ctl { stuck: true, ..Ctl::default() }, flags(false, false));
        assert_eq!(display_with(&mut c, &f, ring, SPINS), Err(DisplaySync::Timeout));
        assert_eq!(latches(&f), (false, true), "the shared syncs (palloc's scrub) keep working");
        assert_eq!(display_with(&mut c, &f, ring, SPINS), Err(DisplaySync::Failed), "no re-arm after it");
        assert_eq!(ring_range(0x4FF2_0000, 0), None);
        assert_eq!(ring_range(u32::MAX - 63, 128), None);
    }

    #[test]
    fn display_ranges_and_successes() {
        let (mut c, f) = (Ctl { busy: 2, ..Ctl::default() }, flags(false, false));
        assert_eq!(display_with(&mut c, &f, None, SPINS), Err(DisplaySync::Range));
        assert_eq!(c.starts, 0);
        assert_eq!(display_with(&mut c, &f, FB, SPINS), Ok(()));
        assert_eq!(c.starts, 2, "issued twice, as IDF does");
        assert_eq!(latches(&f), (false, false));
        // A range check comes first: even a broken controller reports Range for a bad range.
        assert_eq!(display_with(&mut c, &flags(true, true), None, SPINS), Err(DisplaySync::Range));
        assert_eq!(display_with(&mut c, &flags(true, true), FB, SPINS), Err(DisplaySync::Broken));
        assert_eq!(display_with(&mut c, &flags(false, true), FB, SPINS), Err(DisplaySync::Failed));
    }
}
