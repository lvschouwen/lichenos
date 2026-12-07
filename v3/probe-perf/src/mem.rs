//! Memory the suites share: raw word access, the PSRAM window, the internal-RAM buffers and cache maintenance with its failure count.
use core::ptr::{addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
use lichen_platform_esp32p4::psram::map::{self, CACHED_BASE};

pub use lichen_perflab::window::{CHIP, PSRAM_OFFSETS};
pub const BUF: usize = 16 << 10;

/// 128-byte aligned (the larger L2 line) internal-RAM buffers for the CPU tests and the DMA engine.
#[repr(C, align(128))]
pub struct Buf(pub [u8; BUF]);
#[link_section = ".bss.dma_buf.a"]
pub static mut BUF_A: Buf = Buf([0; BUF]);
#[link_section = ".bss.dma_buf.b"]
pub static mut BUF_B: Buf = Buf([0; BUF]);

pub fn buf_a() -> usize {
    addr_of_mut!(BUF_A) as usize
}
pub fn buf_b() -> usize {
    addr_of_mut!(BUF_B) as usize
}

#[inline(always)]
pub fn rd(addr: usize) -> u32 {
    // SAFETY: callers pass a 4-byte aligned address in the mapped PSRAM window or in the probe's own RAM.
    unsafe { read_volatile(addr as *const u32) }
}
#[inline(always)]
pub fn wr(addr: usize, v: u32) {
    // SAFETY: as `rd`.
    unsafe { write_volatile(addr as *mut u32, v) }
}
pub fn cached(off: usize) -> usize {
    CACHED_BASE + off
}

/// Cache maintenance calls that did not return 0 (a sync that never reported DONE): any is a failure of the run.
pub static CACHE_FAILS: AtomicU32 = AtomicU32::new(0);
fn rc(code: i32) {
    if code != 0 {
        CACHE_FAILS.fetch_add(1, Relaxed);
    }
}
/// Write dirty lines back, then drop the range.
pub fn wb_inv(addr: usize, len: usize) {
    // the ROM sync loops are not known to hold off a prefetch: a line fetched mid-invalidate would read as corruption
    let saved = crate::autoload::suspend();
    // SAFETY: ROM/controller cache maintenance of a range of internal RAM or of the mapped window.
    rc(unsafe { map::cache_writeback_invalidate(addr, len) });
    crate::autoload::resume(saved);
}
/// Drop the range without writing it back.
pub fn inv(addr: usize, len: usize) {
    let saved = crate::autoload::suspend();
    // SAFETY: as `wb_inv`.
    rc(unsafe { map::cache_invalidate(addr, len) });
    crate::autoload::resume(saved);
}

/// One word of the memory itself (the uncached alias), for diagnosing a bad cached read. Reads only: uncached WRITES are out of scope.
pub fn rd_truth(off: usize) -> u32 {
    rd(CACHED_BASE + 0x4000_0000 + off)
}
