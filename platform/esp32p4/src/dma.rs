//! DMA policy (#622). A DMA master is not a CPU access: neither the PMP nor the UM bits of `apm.rs` see it. So:
//!
//! 1. U never starts DMA. Every DMA engine (GDMA, AHB-DMA, AXI-DMA, DMA2D, H264-DMA2D) and every peripheral with its
//!    own bus master (SDMMC, USB, EMAC, JPEG, PPA, ISP, ...) is a window whose UM bit the kernel clears at boot, behind
//!    a PMP that grants U no MMIO at all. REGDMA (0x5008_2000) is gated by HP UM REG1 bit 4, a bit the v1.0 header
//!    does not name (bench control row, #622).
//! 2. The kernel builds descriptors only from a `KernelBuf`, and `KernelBuf::new` is the only way to get one: the whole
//!    range lies in memory the kernel owns and outside every range a process can be granted. A process pointer never
//!    reaches a descriptor; a syscall that wants DMA copies into a `KernelBuf` first. The kernel builds them through
//!    one `DmaMap` (kernel `dma.rs`), and the raw-address `psram::dma` copy exists only in probe builds.
//! 3. DMA_PMS (0x500A_6000, per-master region filters) is NOT a fence on rev v1.0 (APM-560/885): Lichen never relies
//!    on it, and its configuration is left as the ROM left it.
//!
//! Descriptor layout (`dma_descriptor_t`, as `psram/dma.rs`): dw0 = size [11:0], length [23:12], suc_eof bit 30,
//! owner (1 = DMA) bit 31; then the buffer and the next-descriptor words.

/// A byte range `[lo, hi)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub lo: u32,
    pub hi: u32,
}
impl Span {
    /// Panics (at compile time for a const) on `lo > hi`: an inverted span would hold nothing and touch nothing, so a
    /// process span written that way would fail open (review-622 A5).
    pub const fn new(lo: u32, hi: u32) -> Span {
        assert!(lo <= hi, "inverted DMA span");
        Span { lo, hi }
    }
    const fn holds(&self, lo: u64, hi: u64) -> bool {
        self.lo as u64 <= lo && hi <= self.hi as u64
    }
    const fn touches(&self, lo: u64, hi: u64) -> bool {
        lo < self.hi as u64 && (self.lo as u64) < hi
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmaError {
    Empty,
    /// The range wraps past 4 GiB.
    Overflow,
    Unaligned,
    /// Not inside one of the kernel's own spans (another alias, a peripheral, unowned memory).
    NotKernel,
    /// Touches a span a process can be granted.
    ProcessMemory,
    /// More descriptors needed than the caller gave.
    TooLong,
}

/// A buffer the kernel may hand to a DMA engine. Private fields and no Clone/Copy: outside this crate only `DmaMap::buf`
/// makes one, and a transfer borrows it.
#[derive(Debug, PartialEq, Eq)]
pub struct KernelBuf {
    addr: u32,
    len: u32,
}

impl KernelBuf {
    /// Validate `[addr, addr + len)`: non-empty, no wrap, `addr` and `len` multiples of `align` (a power of two),
    /// inside one span of `kernel`, and touching no span of `process` (checked even inside `kernel`, so an
    /// overlapping table fails closed).
    pub(crate) fn new(
        addr: u32,
        len: u32,
        align: u32,
        kernel: &[Span],
        process: &[Span],
    ) -> Result<KernelBuf, DmaError> {
        if len == 0 {
            return Err(DmaError::Empty);
        }
        let (lo, hi) = (addr as u64, addr as u64 + len as u64);
        if hi > 1 << 32 {
            return Err(DmaError::Overflow);
        }
        if align == 0 || !align.is_power_of_two() || addr & (align - 1) != 0 || len & (align - 1) != 0 {
            return Err(DmaError::Unaligned);
        }
        if process.iter().any(|s| s.touches(lo, hi)) {
            return Err(DmaError::ProcessMemory);
        }
        if !kernel.iter().any(|s| s.holds(lo, hi)) {
            return Err(DmaError::NotKernel);
        }
        Ok(KernelBuf { addr, len })
    }
    pub const fn addr(&self) -> u32 {
        self.addr
    }
    pub const fn len(&self) -> u32 {
        self.len
    }
    /// Always false: `new` refuses an empty range.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// The one table every kernel DMA buffer is checked against (review-622 A4): DMA may use the kernel image and its
/// NOLOAD memory except the U stub page; it may never touch the U stub page, any app slot (check images only, #852) or the PSRAM arena.
///
/// One exception (#684, #632): the two display framebuffers, fixed regions of kernel PSRAM inside the arena span. `buf`
/// still refuses them like any PSRAM; only `display`, given the once-per-boot `DisplayFb` capability, returns them, as
/// `ScanoutBuf`s that `chain` and `link` do not take. It is checked against the exact process-grantable ranges (stub
/// page, slots, both PSRAM arenas). No hardware fence backs it: DMA_PMS is not a fence on rev v1.0 (module doc, 3)
/// and stays as the ROM left it, so the fence is that only core-0 kernel code programs the scan-out engine and its
/// source address comes from here.
#[derive(Debug, PartialEq, Eq)]
pub struct DmaMap {
    kernel: [Span; 2],
    process: [Span; 3],
    fb: [Span; 2],
    grantable: [Span; 4],
}

impl DmaMap {
    /// `image` = the kernel's loaded image through its NOLOAD end, `utext` = the U stub page inside it, `slots` =
    /// every app slot (text and data; empty in an image without them, #852), `arena` = the PSRAM memory processes are granted (the whole cached window: the
    /// deny `buf` uses). `exec` and `data` = the two PSRAM arenas exactly, `fb` = the two display framebuffers (#684,
    /// #632): inside `arena`, apart, touching none of `utext`, `slots`, `exec`, `data` (a const panic otherwise).
    pub const fn new(
        image: Span,
        utext: Span,
        slots: Span,
        arena: Span,
        exec: Span,
        data: Span,
        fb: [Span; 2],
    ) -> DmaMap {
        assert!(image.lo <= utext.lo && utext.hi <= image.hi, "the U stub page lies outside the kernel image");
        assert!(!fb[0].touches(fb[1].lo as u64, fb[1].hi as u64), "the framebuffers overlap");
        let grantable = [utext, slots, exec, data];
        let mut f = 0;
        while f < fb.len() {
            let b = fb[f];
            assert!(b.lo < b.hi && arena.holds(b.lo as u64, b.hi as u64), "the framebuffer is not in the PSRAM window");
            let mut i = 0;
            while i < grantable.len() {
                assert!(!grantable[i].touches(b.lo as u64, b.hi as u64), "the framebuffer touches process memory");
                i += 1;
            }
            f += 1;
        }
        DmaMap {
            kernel: [Span::new(image.lo, utext.lo), Span::new(utext.hi, image.hi)],
            process: [utext, slots, arena],
            fb,
            grantable,
        }
    }
    pub fn buf(&self, addr: u32, len: u32, align: u32) -> Result<KernelBuf, DmaError> {
        KernelBuf::new(addr, len, align, &self.kernel, &self.process)
    }
    /// The two whole display framebuffers, nothing else (no address or length to pass): the scan-out engine's sources
    /// (#632: FB0 is the boot frame, FB1 the second buffer of the flip). Takes the capability by value (review-684 L1):
    /// one claim yields exactly these two `ScanoutBuf`s. A region smaller than one frame is `TooLong`.
    pub fn display(&self, cap: DisplayFb) -> Result<[ScanoutBuf; 2], DmaError> {
        let DisplayFb { _p: () } = cap;
        let one = |fb: Span| {
            let b = KernelBuf::new(fb.lo, fb.hi - fb.lo, FB_ALIGN, &[fb], &self.grantable)?;
            if b.len < FRAME_BYTES {
                return Err(DmaError::TooLong);
            }
            Ok(ScanoutBuf { addr: b.addr, len: b.len })
        };
        Ok([one(self.fb[0])?, one(self.fb[1])?])
    }
    /// The scan-out ring as a DMA buffer (#939, review-917ecc L7): the engine fetches its list items from it, so it must be
    /// kernel memory like any `buf`. The kernel checks it before it hands out the framebuffers (`dma::scanout`): a ring
    /// that left the kernel image, or lies on memory a process can be granted, keeps the display off.
    pub fn ring(&self) -> Result<KernelBuf, DmaError> {
        self.ring_at(ring_base())
    }
    fn ring_at(&self, base: u32) -> Result<KernelBuf, DmaError> {
        KernelBuf::new(base, RING_BYTES, RING_ALIGN, &self.kernel, &self.process)
    }
}

/// Whether this is core 0 (read from mhartid; the host build is core 0).
fn core0() -> bool {
    #[cfg(target_arch = "riscv32")]
    {
        crate::trap::mhartid() == 0
    }
    #[cfg(not(target_arch = "riscv32"))]
    {
        true
    }
}

/// Items in the double-buffer scan-out ring (#632): item k goes on to item k + 1, the last back to the first, so 32
/// frames (about 0.5 s at 60 Hz) pass between two fetches of the same item. The engine writes each finished item back
/// with its valid bit clear (ESP32-P4 TRM 7.5, #917), so every frame block re-arms the ring (`rearm_ring`, from the
/// kernel's frame counter); 32 items let scan-out ride out a core-0 stall of up to about half a second.
pub const RING: u32 = 32;
/// The ring's bytes.
pub const RING_BYTES: u32 = RING * crate::dsi::video::LLI_BYTES;

/// The ring's memory: internal SRAM (L2MEM, kernel bss), 64-byte aligned items, as IDF keeps DW-GDMA list items
/// (`MALLOC_CAP_INTERNAL | MALLOC_CAP_DMA`). It sat in FB0's slack in PSRAM until #917: under the MSPI ECC the engine's
/// list-item fetch from PSRAM reads an item whose valid bit is clear (`SHADOWREG_OR_LLI_INVALID_ERR`, CH0_INTSTATUS
/// 0x2000 on the bench, no block moved), the fetch being no whole 16-byte ECC group read; the TRM (7.5) also says not to
/// keep LLIs in PSRAM without SSTAT/DSTAT write-back. 2 KiB of SRAM.
#[repr(C, align(64))]
struct RingMem(core::cell::UnsafeCell<[u32; (RING_BYTES / 4) as usize]>);
// SAFETY: written only through `ScanoutBuf::write_ring` (`&mut` of the one FB0 buffer, core 0) and read by the DMA.
unsafe impl Sync for RingMem {}
/// The items' alignment (`RingMem`'s), which `DmaMap::ring` checks.
const RING_ALIGN: u32 = 64;
const _: () = assert!(
    core::mem::align_of::<RingMem>() == RING_ALIGN as usize && core::mem::size_of::<RingMem>() == RING_BYTES as usize
);
static RING_MEM: RingMem = RingMem(core::cell::UnsafeCell::new([0; (RING_BYTES / 4) as usize]));

/// The frame every item points at (`write_ring`'s last `src`), for `rearm_ring`; 0 before the first `write_ring`.
static RING_SRC: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Mark every item valid again (#917): the engine clears an item's valid bit when it writes the finished item back. The
/// items are written whole, unconditionally (the CPU's cached copy still reads valid: it never saw the engine's write),
/// then written back from the L1 data cache. Nothing before the first `write_ring`. False when the write-back timed out or a display sync failed earlier (the display is off).
///
/// # Safety
/// Core 0 (the cache sync registers' one caller), the same caller as `write_ring` (not concurrently with it).
pub unsafe fn rearm_ring() -> bool {
    let src = RING_SRC.load(core::sync::atomic::Ordering::Relaxed);
    if src == 0 {
        return true;
    }
    // SAFETY: as above.
    unsafe { fill_ring(src) }
}

/// Write all `RING` items for frames from `src` and write them back.
///
/// # Safety
/// As `rearm_ring`.
unsafe fn fill_ring(src: u32) -> bool {
    unsafe {
        let base = ring_base();
        let p = base as *mut u32;
        for k in 0..RING {
            let w = ring_item(base, k, src);
            for (i, v) in w.iter().enumerate() {
                core::ptr::write_volatile(p.add((k * 16) as usize + i), *v);
            }
        }
        // A display sync (#939): a timeout stops the display, never palloc's syncs.
        crate::psram::map::ring_writeback(base, RING_BYTES).is_ok()
    }
}

/// The ring's first item, the address the engine's LLP takes (list mode, #632).
pub fn ring_base() -> u32 {
    RING_MEM.0.get() as usize as u32
}

/// Item `k`'s CTL hi word (valid is bit 31) through the cached address and through L2MEM's uncached alias (what the
/// engine sees), and its word 0 (SAR) through the uncached alias: the `disp.ring` row after a failed scan (#917).
///
/// # Safety
/// `k < RING`; reads only.
#[cfg(target_arch = "riscv32")]
pub unsafe fn ring_item_words(k: u32) -> (u32, u32, u32) {
    unsafe {
        let a = ring_base() as usize + (k * crate::dsi::video::LLI_BYTES) as usize;
        let w9 = a + 4 * crate::dsi::video::LLI_CTL_HI_WORD;
        (
            core::ptr::read_volatile(w9 as *const u32),
            crate::mailbox::read_uncached(w9),
            crate::mailbox::read_uncached(a),
        )
    }
}

/// Item `k` of the ring at `base` (its first item's address): a frame from `src`, then item k + 1 (the last item
/// back to the first).
pub const fn ring_item(base: u32, k: u32, src: u32) -> [u32; 16] {
    let next = base + ((k + 1) % RING) * crate::dsi::video::LLI_BYTES;
    crate::dsi::video::lli_words(src, next, FRAME_BYTES / 8)
}

/// The framebuffer's DMA alignment: one 16-beat burst of 64-bit items (the DW-GDMA source, #684), also the largest
/// cache line.
pub const FB_ALIGN: u32 = 128;
/// One 720x720 RGB565 frame (`mem::FB_BYTES`, 8100 bursts): what the scan-out engine reads per frame, less than the
/// region (review-684 L2).
pub const FRAME_BYTES: u32 = crate::mem::FB_BYTES as u32;
const _: () = assert!(FRAME_BYTES.is_multiple_of(FB_ALIGN));

/// The right to scan out of the display framebuffer (#684). Private field, neither Clone nor Copy: `claim` hands out
/// the only one, once per boot, on core 0 (core 0 owns the display). No syscall or handle ever names it.
#[derive(Debug)]
pub struct DisplayFb {
    _p: (),
}
#[cfg_attr(not(target_arch = "riscv32"), allow(dead_code))]
static FB_CLAIMED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
impl DisplayFb {
    /// The capability, if the calling hart is core 0 (read here from mhartid, never taken from the caller: review-684
    /// L1) and nobody claimed it before (this boot).
    #[cfg(target_arch = "riscv32")]
    pub fn claim() -> Option<DisplayFb> {
        claim_from(&FB_CLAIMED, crate::trap::mhartid() as usize)
    }
}
#[cfg_attr(not(target_arch = "riscv32"), allow(dead_code))]
fn claim_from(flag: &core::sync::atomic::AtomicBool, hart: usize) -> Option<DisplayFb> {
    use core::sync::atomic::Ordering::AcqRel;
    (hart == 0 && !flag.swap(true, AcqRel)).then_some(DisplayFb { _p: () })
}

/// The framebuffer's address, opaque (review-684-s6b L3). It prints (`{:#010x}`) and compares, but outside this crate
/// it never becomes an integer or a pointer, so the framebuffer's pixels are reached only through `ScanoutBuf`'s
/// `unsafe` views (`region_words`, `draw_parts`), and the kernel's callers of those are pinned (v3/tools/test_fb_access.py).
///
/// ```
/// fn show(fb: &lichen_platform_esp32p4::dma::ScanoutBuf) -> lichen_platform_esp32p4::dma::FbAddr {
///     fb.addr()
/// }
/// ```
/// ```compile_fail
/// fn ptr(fb: &lichen_platform_esp32p4::dma::ScanoutBuf) -> *mut u16 {
///     fb.addr() as *mut u16
/// }
/// ```
/// ```compile_fail
/// fn int(fb: &lichen_platform_esp32p4::dma::ScanoutBuf) -> usize {
///     fb.addr() as usize
/// }
/// ```
/// ```compile_fail
/// fn split(fb: &lichen_platform_esp32p4::dma::ScanoutBuf) -> *mut u16 {
///     let a = fb.addr();
///     a.0 as *mut u16
/// }
/// ```
/// ```compile_fail
/// fn get(fb: &lichen_platform_esp32p4::dma::ScanoutBuf) -> u32 {
///     fb.addr().get()
/// }
/// ```
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FbAddr(u32);
impl FbAddr {
    pub(crate) const fn new(a: u32) -> FbAddr {
        FbAddr(a)
    }
    pub(crate) const fn get(self) -> u32 {
        self.0
    }
}
impl core::fmt::LowerHex for FbAddr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::LowerHex::fmt(&self.0, f)
    }
}
impl core::fmt::Debug for FbAddr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:#010x}", self.0)
    }
}

/// The validated scan-out source (#684): the framebuffer's cached-alias range. A type of its own, so it cannot reach
/// `chain`/`link` (which take a `KernelBuf`), and no Clone/Copy. `len` is one frame (what the engine reads),
/// `region_len` the whole region (what `range` bounds).
#[derive(Debug, PartialEq, Eq)]
pub struct ScanoutBuf {
    addr: u32,
    len: u32,
}
impl ScanoutBuf {
    /// The cached-alias address, opaque (`FbAddr`).
    pub const fn addr(&self) -> FbAddr {
        FbAddr(self.addr)
    }
    /// The physical PSRAM offset (the address less the cached window's base), opaque: for logs.
    pub const fn phys(&self) -> FbAddr {
        FbAddr(self.addr - crate::psram::map::CACHED_BASE as u32)
    }
    /// The whole region as words: the boot paint's view (clear, mark the slack), before the DMA reads it.
    ///
    /// # Safety
    /// PSRAM is up and the region mapped (its cached alias); nothing reads the region through the DMA yet, or the
    /// caller writes back before it does. The `&mut` makes it the only view.
    pub unsafe fn region_words(&mut self) -> &mut [u32] {
        unsafe { core::slice::from_raw_parts_mut(self.addr as *mut u32, self.len as usize / 4) }
    }
    /// The frame's pixels and the buffer itself (for the write-back after drawing): the only way to draw into it.
    ///
    /// # Safety
    /// As `region_words`; what is drawn reaches the DMA only after a write-back of its rows (the kernel's
    /// `dma::frame_mut` guard does it).
    pub unsafe fn draw_parts(&mut self) -> (&mut [u16], &Self) {
        unsafe {
            let px = core::slice::from_raw_parts_mut(self.addr as *mut u16, FRAME_BYTES as usize / 2);
            (px, &*self)
        }
    }
    /// The region's word at byte `off` as the chip holds it (what the DMA sees: `psram::map::uncached_read32`, which with
    /// the ECC on writes the word's line back, drops it and reads it again, #917); None past the region, unaligned, or
    /// off core 0 (the cache sync registers' one caller, review-917b L3).
    ///
    /// # Safety
    /// PSRAM is up and the region mapped.
    pub unsafe fn uncached_word(&self, off: u32) -> Option<u32> {
        unsafe {
            let a = self.word_at(off)?;
            Some(crate::psram::map::uncached_read32(a as usize - crate::psram::map::CACHED_BASE))
        }
    }
    /// As `uncached_word`, but for a check that the buffer was written back: with the ECC on the line is dropped without
    /// a write-back first (`psram::map::chip_read32`), so pixels the CPU drew and never wrote back read as the chip's old
    /// ones (review-917b M3). The word's line is discarded: only for a buffer its caller wrote back whole.
    ///
    /// # Safety
    /// As `uncached_word`, and nothing unwritten in the word's line is needed any more.
    pub unsafe fn chip_word(&self, off: u32) -> Option<u32> {
        unsafe {
            let a = self.word_at(off)?;
            Some(crate::psram::map::chip_read32(a as usize - crate::psram::map::CACHED_BASE))
        }
    }
    /// Write `[off, off + len)` (bytes) back and drop it from the data caches, so the next `read_pixels` there reads what
    /// the chip holds, one line fill each (the frame captures, #916, review-917b L4; under the ECC a fill is the only
    /// read the controller decodes, #917). False past the region, off core 0, or when the sync timed out.
    ///
    /// # Safety
    /// PSRAM is up and the region mapped.
    pub unsafe fn drop_lines(&self, off: u32, len: u32) -> bool {
        unsafe {
            let Some((a, n)) = self.range(off, len) else { return false };
            core0() && crate::psram::map::cache_writeback_invalidate(a as usize, n as usize) == 0
        }
    }
    /// The absolute address of the word at `off`, on core 0 only.
    fn word_at(&self, off: u32) -> Option<u32> {
        let (a, _) = self.range(off, 4)?;
        (off & 3 == 0 && core0()).then_some(a)
    }
    /// The frame's pixels from `off` (a pixel index), `out.len()` of them, read through the cached alias (#632's
    /// correctness rows). After a write-back the cache and PSRAM agree on every clean line, and a CPU write into the
    /// buffer shows here as it would after its write-back: cheap where `uncached_word` costs a PSRAM round trip per
    /// word (bench b98c57e4: 2 880 uncached reads were ~8 ms). Reads past the frame stop short; the count read.
    ///
    /// # Safety
    /// PSRAM is up and the region mapped.
    pub unsafe fn read_pixels(&self, off: u32, out: &mut [u16]) -> usize {
        unsafe {
            let frame = FRAME_BYTES / 2;
            let n = (frame.saturating_sub(off) as usize).min(out.len());
            let p = (self.addr as usize + off as usize * 2) as *const u16;
            for (i, o) in out[..n].iter_mut().enumerate() {
                *o = core::ptr::read_volatile(p.add(i));
            }
            n
        }
    }
    /// Write the double-buffer ring (#632, `RING_MEM` in internal SRAM): `RING` items, each a frame from the buffer at `src`
    /// (`addr()` of a `ScanoutBuf`), valid, chained in a circle, then written back from the L1 data cache so the engine
    /// reads them. Rewriting it is the flip (and the re-arm): the engine fetches each item from memory at a frame's end,
    /// so the next frame after the write-back comes from `src`. False when the write-back timed out or a display sync failed earlier (the display is off). Called on FB0's
    /// buffer only (`&mut`: one writer).
    ///
    /// # Safety
    /// Core 0 (the cache sync registers' one caller).
    pub unsafe fn write_ring(&mut self, src: FbAddr) -> bool {
        RING_SRC.store(src.0, core::sync::atomic::Ordering::Relaxed);
        // SAFETY: as above.
        unsafe { fill_ring(src.0) }
    }
    /// One frame, `FRAME_BYTES` (720x720x2): the scan-out transfer length. Never the region (review-684 L2).
    pub const fn len(&self) -> u32 {
        FRAME_BYTES
    }
    /// The whole framebuffer region (16 MMU pages), of which the frame is the start.
    pub const fn region_len(&self) -> u32 {
        self.len
    }
    /// Always false: `display` refuses a region smaller than a frame.
    pub const fn is_empty(&self) -> bool {
        false
    }
    /// The absolute range of `[off, off + len)` inside the buffer, or None if it leaves it (or is empty). Crate-only:
    /// the address stays inside the platform.
    pub(crate) const fn range(&self, off: u32, len: u32) -> Option<(u32, u32)> {
        match off.checked_add(len) {
            Some(end) if len != 0 && end <= self.len => Some((self.addr + off, len)),
            _ => None,
        }
    }
}

/// Bytes one descriptor can carry (12-bit size and length fields).
pub const DESC_MAX: u32 = 4095;

/// One descriptor's dw0 (owner = DMA).
pub const fn dw0(size: u32, length: u32, eof: bool) -> u32 {
    (size & 0xFFF) | ((length & 0xFFF) << 12) | ((eof as u32) << 30) | (1 << 31)
}

/// The words of one descriptor; `next` is filled by `link`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct DescWords {
    pub dw0: u32,
    pub buffer: u32,
    pub next: u32,
}

/// Fill `out` with a chain over `buf` in segments of at most `seg` bytes (1..=DESC_MAX). `tx` sets length = size
/// (the engine reads that many bytes); an RX descriptor starts with length 0. The last one carries EOF. Returns the
/// number used.
pub fn chain(buf: &KernelBuf, seg: u32, tx: bool, out: &mut [DescWords]) -> Result<usize, DmaError> {
    if seg == 0 || seg > DESC_MAX {
        return Err(DmaError::Unaligned);
    }
    let n = buf.len.div_ceil(seg) as usize;
    if n > out.len() {
        return Err(DmaError::TooLong);
    }
    for (i, d) in out[..n].iter_mut().enumerate() {
        let off = i as u32 * seg;
        let size = seg.min(buf.len - off);
        *d = DescWords { dw0: dw0(size, if tx { size } else { 0 }, i + 1 == n), buffer: buf.addr + off, next: 0 };
    }
    Ok(n)
}

/// Link `n` descriptors that sit 16 bytes apart starting at `table`, itself a validated kernel buffer (the engine
/// reads and writes them). The last one ends the chain (next = 0).
pub fn link(table: &KernelBuf, out: &mut [DescWords], n: usize) -> Result<(), DmaError> {
    if n > out.len() || n as u64 * 16 > table.len as u64 {
        return Err(DmaError::TooLong);
    }
    for (i, d) in out[..n].iter_mut().enumerate() {
        d.next = if i + 1 == n { 0 } else { table.addr + 16 * (i as u32 + 1) };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KERNEL: [Span; 1] = [Span::new(0x4FF0_1000, 0x4FF6_0000)]; // #740: the image from 0x4FF01000
    const PROCESS: [Span; 2] = [Span::new(0x4FF6_0000, 0x4FF8_0000), Span::new(0x4800_0000, 0x4A00_0000)];

    fn buf(a: u32, l: u32) -> Result<KernelBuf, DmaError> {
        KernelBuf::new(a, l, 8, &KERNEL, &PROCESS)
    }

    #[test]
    fn only_kernel_memory_outside_process_spans_is_a_buffer() {
        assert_eq!(buf(0x4FF4_0000, 64).map(|b| (b.addr(), b.len())), Ok((0x4FF4_0000, 64)));
        assert_eq!(buf(0x4FF5_FFC0, 64).map(|b| b.len()), Ok(64)); // ends exactly at the slot boundary
        assert_eq!(buf(0x4FF7_0000, 64), Err(DmaError::ProcessMemory)); // an app slot
        assert_eq!(buf(0x4FF5_FFC0, 128), Err(DmaError::ProcessMemory)); // straddles into it
        assert_eq!(buf(0x4800_1000, 64), Err(DmaError::ProcessMemory)); // the K0 guard page: PSRAM, refused (#748)
        assert_eq!(buf(0x8FF4_0000, 64), Err(DmaError::NotKernel)); // the uncached alias of a kernel buffer
        assert_eq!(buf(0x500C_A000, 64), Err(DmaError::NotKernel)); // a peripheral
        assert_eq!(buf(0x4FF0_0000, 0x2000), Err(DmaError::NotKernel)); // starts below the kernel span
        assert_eq!(buf(0x4FF0_0C00, 128), Err(DmaError::NotKernel)); // the handoff page (BootInfo), #740
        assert_eq!(buf(0x4FF0_1000, 64).map(|b| b.addr()), Ok(0x4FF0_1000)); // the image's first bytes
        assert_eq!(buf(0x4FF4_0000, 0), Err(DmaError::Empty));
        assert_eq!(buf(0x4FF4_0004, 64), Err(DmaError::Unaligned));
        assert_eq!(buf(0x4FF4_0000, 12), Err(DmaError::Unaligned));
        assert_eq!(buf(0xFFFF_FFF8, 16), Err(DmaError::Overflow));
        assert_eq!(KernelBuf::new(0x4FF4_0000, 64, 3, &KERNEL, &PROCESS), Err(DmaError::Unaligned));
    }

    #[test]
    fn a_process_span_inside_the_kernel_table_still_refuses() {
        let k = [Span::new(0x4FF0_0000, 0x4FFC_0000)];
        assert_eq!(KernelBuf::new(0x4FF7_0000, 64, 8, &k, &PROCESS), Err(DmaError::ProcessMemory));
    }

    // The P4 layout (#748): framebuffer 0x1_0000 + 1 MB, exec arena 0x28_0000..0x54_0000, data arena from 0x5C_0000.
    const EXEC: Span = Span::new(0x4828_0000, 0x4854_0000);
    const DATA: Span = Span::new(0x485C_0000, 0x4A00_0000);
    const FB: Span = Span::new(0x4801_0000, 0x4811_0000);
    const FB1: Span = Span::new(0x4812_0000, 0x4822_0000);

    fn p4_map() -> DmaMap {
        DmaMap::new(
            Span::new(0x4FF0_1000, 0x4FF5_0000),
            Span::new(0x4FF2_A000, 0x4FF2_B000),
            Span::new(0x4FF6_0000, 0x4FF8_0000),
            Span::new(0x4800_0000, 0x4A00_0000),
            EXEC,
            DATA,
            [FB, FB1],
        )
    }

    #[test]
    fn without_app_slots_kernel_bss_above_them_is_a_buffer_and_nothing_else_opens() {
        // #852: a prod kernel's image runs past 0x4FF60000 and its map names no slot span (an empty one)
        let m = DmaMap::new(
            Span::new(0x4FF0_1000, 0x4FF6_8000),
            Span::new(0x4FF2_A000, 0x4FF2_A000),
            Span::new(0, 0),
            Span::new(0x4800_0000, 0x4A00_0000),
            EXEC,
            DATA,
            [FB, FB1],
        );
        assert_eq!(m.buf(0x4FF6_4000, 512, 64).map(|b| b.addr()), Ok(0x4FF6_4000), "a bounce buffer in high bss");
        assert_eq!(m.buf(0x4FF5_FFC0, 128, 8).map(|b| b.len()), Ok(128), "straddling the old slot boundary");
        assert_eq!(m.buf(0x4FF6_8000, 64, 8), Err(DmaError::NotKernel), "past the image: nobody's");
        assert_eq!(m.buf(0x4900_0000, 64, 8), Err(DmaError::ProcessMemory), "PSRAM stays refused");
    }

    #[test]
    fn the_map_keeps_the_u_stub_page_slots_and_arena_out() {
        let m = p4_map();
        assert_eq!(m.buf(0x4FF4_0000, 64, 8).map(|b| b.addr()), Ok(0x4FF4_0000));
        assert_eq!(m.buf(0x4FF2_A800, 64, 8), Err(DmaError::ProcessMemory)); // the U stub page
        assert_eq!(m.buf(0x4FF2_9FC0, 128, 8), Err(DmaError::ProcessMemory)); // straddles into it
        assert_eq!(m.buf(0x4FF2_B000, 64, 8).map(|b| b.len()), Ok(64)); // just past it
        assert_eq!(m.buf(0x4FF7_8000, 64, 8), Err(DmaError::ProcessMemory)); // slot 1 data
        assert_eq!(m.buf(0x4900_0000, 64, 8), Err(DmaError::ProcessMemory));
        assert_eq!(m.buf(0x4FF5_0000, 64, 8), Err(DmaError::NotKernel)); // past the image
    }

    #[test]
    #[should_panic(expected = "inverted DMA span")]
    fn an_inverted_span_is_refused() {
        let hi = core::hint::black_box(0x4FF1_0000);
        let _ = Span::new(0x4FF2_0000, hi);
    }

    #[test]
    #[should_panic(expected = "outside the kernel image")]
    fn a_stub_page_outside_the_image_is_refused() {
        let lo = core::hint::black_box(0x4FF0_0000);
        let _ = DmaMap::new(
            Span::new(0x4FF0_1000, 0x4FF5_0000),
            Span::new(lo, 0x4FF0_1000),
            Span::new(0, 0),
            Span::new(0x4800_0000, 0x4A00_0000),
            EXEC,
            DATA,
            [FB, FB1],
        );
    }

    /// #684: the generic path refuses the framebuffer like any PSRAM; only the capability returns it, whole.
    #[test]
    fn buf_refuses_the_framebuffer_and_display_returns_exactly_it() {
        let m = p4_map();
        assert_eq!(m.buf(FB.lo, 64, 8), Err(DmaError::ProcessMemory));
        assert_eq!(m.buf(FB.lo, FB.hi - FB.lo, FB_ALIGN), Err(DmaError::ProcessMemory));
        assert_eq!(m.buf(FB.hi - 64, 64, 8), Err(DmaError::ProcessMemory));
        assert_eq!(m.buf(0x4828_0000, 64, 8), Err(DmaError::ProcessMemory)); // the exec arena's bottom page
        let cap = claim_from(&core::sync::atomic::AtomicBool::new(false), 0).unwrap();
        let [fb, fb1] = m.display(cap).unwrap();
        assert_eq!((fb.addr().get(), fb.region_len()), (0x4801_0000, 0x10_0000));
        assert_eq!(fb.phys().get(), 0x1_0000);
        assert_eq!((fb1.addr().get(), fb1.region_len()), (0x4812_0000, 0x10_0000));
        assert_eq!(m.buf(FB1.lo, 64, 8), Err(DmaError::ProcessMemory));
        for b in [&fb, &fb1] {
            assert!(!EXEC.touches(b.addr().get() as u64, (b.addr().get() + b.region_len()) as u64));
            assert!(!DATA.touches(b.addr().get() as u64, (b.addr().get() + b.region_len()) as u64));
        }
    }

    #[test]
    #[should_panic(expected = "the framebuffers overlap")]
    fn overlapping_framebuffers_are_refused() {
        let _ = map_with_fb(Span::new(core::hint::black_box(0x4818_0000), 0x4828_0000));
    }

    /// #939 (review-917ecc L7): the ring is a kernel buffer only in the kernel's own memory, whole and aligned.
    #[test]
    fn the_ring_passes_the_kernel_buffer_check() {
        let m = p4_map();
        let ok = m.ring_at(0x4FF2_0000).unwrap();
        assert_eq!((ok.addr(), ok.len()), (0x4FF2_0000, RING_BYTES));
        assert_eq!(m.ring_at(0x4FF2_A000), Err(DmaError::ProcessMemory), "the U stub page");
        assert_eq!(m.ring_at(0x4FF6_0000), Err(DmaError::ProcessMemory), "an app slot");
        assert_eq!(m.ring_at(FB.lo + FRAME_BYTES), Err(DmaError::ProcessMemory), "FB0's slack, its pre-#917 home");
        assert_eq!(m.ring_at(0x4FF5_0000 - RING_BYTES / 2), Err(DmaError::NotKernel), "past the image's end");
        assert_eq!(m.ring_at(0x4FF2_0020), Err(DmaError::Unaligned));
    }

    /// review-684 L2: the scan-out length is one frame, not the 1 MiB region (11 776 bytes, about 8 lines, more).
    #[test]
    fn the_scanout_length_is_one_frame() {
        let cap = claim_from(&core::sync::atomic::AtomicBool::new(false), 0).unwrap();
        let [fb, _] = p4_map().display(cap).unwrap();
        assert_eq!(fb.len(), 1_036_800);
        assert_eq!(fb.len(), 720 * 720 * 2);
        assert_eq!(fb.len() % FB_ALIGN, 0);
        assert_eq!(fb.region_len() - fb.len(), 11_776);
        assert!(!fb.is_empty());
    }

    #[test]
    fn a_region_smaller_than_a_frame_is_refused() {
        let cap = claim_from(&core::sync::atomic::AtomicBool::new(false), 0).unwrap();
        let m = map_with_fb(Span::new(0x4801_0000, 0x4801_0000 + 0xF_0000));
        assert_eq!(m.display(cap), Err(DmaError::TooLong));
    }

    #[test]
    fn the_capability_is_claimed_once_and_only_on_core_0() {
        let f = core::sync::atomic::AtomicBool::new(false);
        assert!(claim_from(&f, 1).is_none(), "core 1 never gets it");
        assert!(claim_from(&f, 0).is_some());
        assert!(claim_from(&f, 0).is_none(), "a second claim");
        assert!(claim_from(&f, 1).is_none());
    }

    /// #632: the ring is a circle of `RING` items, each a whole frame from the given buffer.
    #[test]
    fn the_ring_is_a_circle_of_frames_from_one_buffer() {
        let base = 0x4FF2_0000;
        for k in 0..RING {
            let w = ring_item(base, k, 0x4812_0000);
            assert_eq!(w[0], 0x4812_0000);
            assert_eq!(w[4], FRAME_BYTES / 8 - 1);
            let next = w[6] & !0x3F;
            assert_eq!(next, base + (k + 1) % RING * 64);
            assert!(next >= base && next < base + RING_BYTES);
            assert_ne!(w[crate::dsi::video::LLI_CTL_HI_WORD] & crate::dsi::video::LLI_VALID, 0);
        }
        assert_eq!(ring_item(base, RING - 1, 0)[6] & !0x3F, base, "the last item closes the circle");
    }

    #[test]
    fn scanout_ranges_stay_inside_the_buffer() {
        let b = ScanoutBuf { addr: 0x4801_0000, len: 0x10_0000 };
        assert_eq!(b.range(0, 1440), Some((0x4801_0000, 1440)));
        assert_eq!(b.range(0x10_0000 - 4, 4), Some((0x4810_FFFC, 4)));
        assert_eq!(b.range(0x10_0000 - 4, 8), None);
        assert_eq!(b.range(0, 0), None);
        assert_eq!(b.range(u32::MAX, 2), None);
    }

    fn map_with_fb(fb: Span) -> DmaMap {
        DmaMap::new(
            Span::new(0x4FF0_1000, 0x4FF5_0000),
            Span::new(0x4FF2_A000, 0x4FF2_B000),
            Span::new(0x4FF6_0000, 0x4FF8_0000),
            Span::new(0x4800_0000, 0x4A00_0000),
            EXEC,
            DATA,
            [fb, FB1],
        )
    }

    #[test]
    #[should_panic(expected = "the framebuffer touches process memory")]
    fn a_framebuffer_in_the_exec_arena_is_refused() {
        let _ = map_with_fb(Span::new(core::hint::black_box(0x4827_0000), 0x4837_0000));
    }

    #[test]
    #[should_panic(expected = "the framebuffer touches process memory")]
    fn a_framebuffer_in_the_data_arena_is_refused() {
        let _ = map_with_fb(Span::new(core::hint::black_box(0x485B_0000), 0x486B_0000));
    }

    #[test]
    #[should_panic(expected = "the framebuffer is not in the PSRAM window")]
    fn a_framebuffer_outside_psram_is_refused() {
        let _ = map_with_fb(Span::new(core::hint::black_box(0x4FF4_0000), 0x4FF5_0000));
    }

    #[test]
    fn chain_splits_and_ends_with_eof() {
        let b = buf(0x4FF4_0000, 5000).unwrap();
        let mut d = [DescWords::default(); 4];
        assert_eq!(chain(&b, 2048, true, &mut d), Ok(3));
        assert_eq!(d[0], DescWords { dw0: dw0(2048, 2048, false), buffer: 0x4FF4_0000, next: 0 });
        assert_eq!(d[2].dw0, dw0(904, 904, true));
        assert_eq!(d[2].buffer, 0x4FF4_1000);
        assert_eq!(chain(&b, 2048, false, &mut d), Ok(3));
        assert_eq!(d[1].dw0 & 0x00FF_F000, 0); // RX: length 0
        assert_eq!(chain(&b, 1024, true, &mut d), Err(DmaError::TooLong));
        assert_eq!(chain(&b, 4096, true, &mut d), Err(DmaError::Unaligned));
        assert_eq!(dw0(4095, 4095, true) >> 30, 3);
    }

    #[test]
    fn link_uses_the_table_buffer() {
        let b = buf(0x4FF4_0000, 5000).unwrap();
        let t = buf(0x4FF5_0000, 48).unwrap();
        let mut d = [DescWords::default(); 3];
        let n = chain(&b, 2048, true, &mut d).unwrap();
        assert_eq!(link(&t, &mut d, n), Ok(()));
        assert_eq!([d[0].next, d[1].next, d[2].next], [0x4FF5_0010, 0x4FF5_0020, 0]);
        let small = buf(0x4FF5_0000, 32).unwrap();
        assert_eq!(link(&small, &mut d, n), Err(DmaError::TooLong));
    }
}
