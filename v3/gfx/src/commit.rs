//! The runtime drawing guard (#684 stage 6, #689 audit L3). The CPU draws through the cache; the scan-out DMA reads
//! PSRAM behind it, so a dirty line reaches the glass only on its eviction: a draw without a write-back shows a
//! partly stale frame and nothing reports it. `FrameMut` is a `Frame` that, on `commit` or drop, writes back
//! exactly the rows drawn into, rounded out to whole cache lines. The kernel hands out the framebuffer only as one.
use crate::frame::Frame;
use core::ops::{Deref, DerefMut};

/// The write-back granule: the largest cache line (and the framebuffer's DMA alignment, platform `dma::FB_ALIGN`).
pub const LINE: u32 = 128;

/// Writes `[off, off + len)` of the framebuffer back to memory; false when it failed.
pub trait WriteBack {
    fn write_back(&mut self, off: u32, len: u32) -> bool;
}

/// The byte range to write back for rows `[y0, y1)`: rounded out to `LINE`, cut at `len` (the frame's bytes). None
/// for an empty range.
pub const fn span(rows: (u32, u32), stride_bytes: u32, len: u32) -> Option<(u32, u32)> {
    if rows.1 <= rows.0 {
        return None;
    }
    let lo = (rows.0 as u64 * stride_bytes as u64) / LINE as u64 * LINE as u64;
    let hi = (rows.1 as u64 * stride_bytes as u64).div_ceil(LINE as u64) * LINE as u64;
    let hi = if hi > len as u64 { len as u64 } else { hi };
    if hi <= lo {
        None
    } else {
        Some((lo as u32, (hi - lo) as u32))
    }
}

/// A `Frame` whose drawing is written back when it is committed or dropped.
pub struct FrameMut<'a, W: WriteBack> {
    frame: Frame<'a>,
    wb: W,
    done: bool,
}

impl<'a, W: WriteBack> FrameMut<'a, W> {
    pub fn new(frame: Frame<'a>, wb: W) -> Self {
        FrameMut { frame, wb, done: false }
    }
    /// Write back what was drawn; false when the write-back failed (the display must stop: its frame is stale).
    pub fn commit(mut self) -> bool {
        self.flush()
    }
    fn flush(&mut self) -> bool {
        self.done = true;
        let Some(rows) = self.frame.take_dirty() else { return true };
        match span(rows, self.frame.stride_bytes() as u32, self.frame.len_bytes() as u32) {
            Some((off, len)) => self.wb.write_back(off, len),
            None => true,
        }
    }
}

impl<'a, W: WriteBack> Deref for FrameMut<'a, W> {
    type Target = Frame<'a>;
    fn deref(&self) -> &Frame<'a> {
        &self.frame
    }
}

impl<'a, W: WriteBack> DerefMut for FrameMut<'a, W> {
    fn deref_mut(&mut self) -> &mut Frame<'a> {
        &mut self.frame
    }
}

/// A guard dropped without `commit` still writes back (its result is lost: commit to see it).
impl<W: WriteBack> Drop for FrameMut<'_, W> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.flush();
        }
    }
}
