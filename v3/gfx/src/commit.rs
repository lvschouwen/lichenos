//! The runtime drawing guard (#684 stage 6, #689 audit L3). The CPU draws through the cache; the scan-out DMA reads
//! PSRAM behind it, so a dirty line reaches the glass only on its eviction: a draw without a write-back shows a
//! partly stale frame and nothing reports it. `FrameMut` is a `Frame` that, on `commit` or drop, writes back
//! exactly the rows drawn into, rounded out to whole cache lines. The kernel hands out the framebuffer only as one.
use crate::frame::Frame;
use embedded_graphics::mono_font::MonoFont;
use embedded_graphics::{
    geometry::{OriginDimensions, Size},
    pixelcolor::Rgb565,
    prelude::*,
    primitives::Rectangle,
    Pixel,
};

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

/// A `Frame` whose drawing is written back when it is committed or dropped. It is a `DrawTarget` itself and gives no
/// way to the `Frame` inside:
///
/// ```
/// use lichen_gfx::*;
/// struct Wb(Vec<(u32, u32)>);
/// impl WriteBack for &mut Wb {
///     fn write_back(&mut self, off: u32, len: u32) -> bool {
///         self.0.push((off, len));
///         true
///     }
/// }
/// let (mut px, mut wb) = (vec![0u16; 720 * 720], Wb(Vec::new()));
/// let mut g = FrameMut::new(Frame::new(&mut px, 720).unwrap(), &mut wb);
/// render_field(&mut g, 2, &Field::EMPTY);
/// assert!(g.commit());
/// assert_eq!(wb.0.len(), 1);
/// ```
///
/// Neither the dirty rows nor the frame can be reached through it:
///
/// ```compile_fail
/// use lichen_gfx::*;
/// struct Wb;
/// impl WriteBack for Wb {
///     fn write_back(&mut self, _: u32, _: u32) -> bool { true }
/// }
/// let mut px = vec![0u16; 720 * 720];
/// let mut g = FrameMut::new(Frame::new(&mut px, 720).unwrap(), Wb);
/// let _ = g.take_dirty();
/// ```
///
/// ```compile_fail
/// use lichen_gfx::*;
/// struct Wb;
/// impl WriteBack for Wb {
///     fn write_back(&mut self, _: u32, _: u32) -> bool { true }
/// }
/// let mut px = vec![0u16; 720 * 720];
/// let mut g = FrameMut::new(Frame::new(&mut px, 720).unwrap(), Wb);
/// let f: &mut Frame = &mut g;
/// ```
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

/// Drawing goes through the guard itself, never through a `&mut Frame` (review-684-s6 L2): with one, a caller could
/// take the dirty rows or swap the frame and skip the write-back.
impl<W: WriteBack> OriginDimensions for FrameMut<'_, W> {
    fn size(&self) -> Size {
        self.frame.size()
    }
}

impl<W: WriteBack> DrawTarget for FrameMut<'_, W> {
    type Color = Rgb565;
    type Error = core::convert::Infallible;
    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(&mut self, pixels: I) -> Result<(), Self::Error> {
        self.frame.draw_iter(pixels)
    }
    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Self::Error> {
        self.frame.fill_solid(area, color)
    }
}

/// Text blits straight into the frame; the guard still writes back the rows it touched.
impl<W: WriteBack> crate::text::Target for FrameMut<'_, W> {
    fn draw_text(&mut self, pos: Point, s: &str, font: &MonoFont, scale: u32, fg: Rgb565, bg: Option<Rgb565>) {
        self.frame.draw_text(pos, s, font, scale, fg, bg);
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

/// The compositor draws through the guard too (#632): its fills and blits are written back like any drawing.
impl<W: WriteBack> crate::compose::Canvas for FrameMut<'_, W> {
    fn fill(&mut self, r: crate::compose::Rect, raw: u16) {
        self.frame.fill(r, raw);
    }
    fn blit(&mut self, r: crate::compose::Rect, src: &[u16], stride: usize, sx: u32, sy: u32) {
        self.frame.blit(r, src, stride, sx, sy);
    }
    fn blit_native(&mut self, r: crate::compose::Rect, src: &[u16], sw: u32, sh: u32, sx: u32, sy: u32) {
        self.frame.blit_native(r, src, sw, sh, sx, sy);
    }
}
