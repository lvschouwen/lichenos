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
/// NOLOAD memory except the U stub page; it may never touch the U stub page, any app slot or the PSRAM arena.
#[derive(Debug, PartialEq, Eq)]
pub struct DmaMap {
    kernel: [Span; 2],
    process: [Span; 3],
}

impl DmaMap {
    /// `image` = the kernel's loaded image through its NOLOAD end, `utext` = the U stub page inside it, `slots` =
    /// every app slot (text and data), `arena` = the PSRAM memory processes are granted.
    pub const fn new(image: Span, utext: Span, slots: Span, arena: Span) -> DmaMap {
        assert!(image.lo <= utext.lo && utext.hi <= image.hi, "the U stub page lies outside the kernel image");
        DmaMap {
            kernel: [Span::new(image.lo, utext.lo), Span::new(utext.hi, image.hi)],
            process: [utext, slots, arena],
        }
    }
    pub fn buf(&self, addr: u32, len: u32, align: u32) -> Result<KernelBuf, DmaError> {
        KernelBuf::new(addr, len, align, &self.kernel, &self.process)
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

    const KERNEL: [Span; 1] = [Span::new(0x4FF1_0000, 0x4FF6_0000)];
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
        assert_eq!(buf(0x4800_1000, 64), Err(DmaError::ProcessMemory)); // the PSRAM app arena
        assert_eq!(buf(0x8FF4_0000, 64), Err(DmaError::NotKernel)); // the uncached alias of a kernel buffer
        assert_eq!(buf(0x500C_A000, 64), Err(DmaError::NotKernel)); // a peripheral
        assert_eq!(buf(0x4FF0_F000, 0x2000), Err(DmaError::NotKernel)); // starts below the kernel span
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

    #[test]
    fn the_map_keeps_the_u_stub_page_slots_and_arena_out() {
        let m = DmaMap::new(
            Span::new(0x4FF1_0000, 0x4FF5_0000),
            Span::new(0x4FF2_A000, 0x4FF2_B000),
            Span::new(0x4FF6_0000, 0x4FF8_0000),
            Span::new(0x4800_0000, 0x4A00_0000),
        );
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
            Span::new(0x4FF1_0000, 0x4FF5_0000),
            Span::new(lo, 0x4FF0_1000),
            Span::new(0, 0),
            Span::new(0, 0),
        );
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
