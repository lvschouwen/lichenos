//! The framebuffer as an embedded-graphics DrawTarget. Behind this one type so the drawing library can be replaced.
use embedded_graphics::{
    geometry::{Dimensions, OriginDimensions, Size},
    pixelcolor::{raw::RawU16, Rgb565},
    prelude::*,
    primitives::Rectangle,
    Pixel,
};

pub const WIDTH: u32 = 720;
pub const HEIGHT: u32 = 720;

/// Where logical (upright) pixel `(x, y)` lies in the framebuffer: `(column, row)`. The panel is mounted on its side
/// and shows the framebuffer turned 90 degrees counter-clockwise (owner's eyes on the badge, 2026-12-03: unrotated
/// text ran bottom to top), so the frame is drawn turned 90 degrees clockwise: the logical top edge is the
/// framebuffer's right column, the logical left edge its top row.
pub const fn to_phys(x: u32, y: u32) -> (u32, u32) {
    (WIDTH - 1 - y, x)
}

/// A 720x720 RGB565 view over `pix`, `stride` pixels per row (at least `WIDTH`). Drawing takes logical (upright)
/// coordinates; every path (`draw_iter`, `fill_solid` and what embedded-graphics builds on them) goes through
/// `fill_logical`, which writes the turned rectangle (`to_phys`) and books its physical rows.
pub struct Frame<'a> {
    pix: &'a mut [u16],
    stride: usize,
    /// Rows `[first, end)` written since the last `take_dirty` (#689 L3: what the write-back must cover).
    dirty: Option<(u32, u32)>,
}

impl<'a> Frame<'a> {
    /// None for a stride below `WIDTH` (rows would overlap, review-684-gfx L1). A short `pix` is fine: drawing clips.
    pub fn new(pix: &'a mut [u16], stride: usize) -> Option<Self> {
        (stride >= WIDTH as usize).then_some(Frame { pix, stride, dirty: None })
    }

    /// The rows written since the last call, `[first, end)`, and forget them.
    pub(crate) fn take_dirty(&mut self) -> Option<(u32, u32)> {
        self.dirty.take()
    }

    /// Bytes per row.
    pub fn stride_bytes(&self) -> usize {
        self.stride * 2
    }

    /// Bytes of pixels behind the frame.
    pub fn len_bytes(&self) -> usize {
        self.pix.len() * 2
    }

    /// Fill logical columns `[x0, x1)` of logical rows `[y0, y1)` (already inside the panel): physical rows
    /// `[x0, x1)`, physical columns `(WIDTH - y1, WIDTH - y0]`.
    fn fill_logical(&mut self, x0: u32, x1: u32, y0: u32, y1: u32, raw: u16) {
        let (c0, c1) = ((WIDTH - y1) as usize, (WIDTH - y0) as usize);
        for row in x0..x1 {
            let base = (row as usize).saturating_mul(self.stride);
            // A short buffer clips here instead of panicking.
            let (start, end) = (base.saturating_add(c0), base.saturating_add(c1).min(self.pix.len()));
            if start < end {
                self.pix[start..end].fill(raw);
                self.dirty = Some(self.dirty.map_or((row, row + 1), |(a, b)| (a.min(row), b.max(row + 1))));
            }
        }
    }
}

impl OriginDimensions for Frame<'_> {
    fn size(&self) -> Size {
        Size::new(WIDTH, HEIGHT)
    }
}

impl DrawTarget for Frame<'_> {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(&mut self, pixels: I) -> Result<(), Self::Error> {
        for Pixel(p, c) in pixels {
            if p.x >= 0 && p.y >= 0 && (p.x as u32) < WIDTH && (p.y as u32) < HEIGHT {
                let (x, y) = (p.x as u32, p.y as u32);
                self.fill_logical(x, x + 1, y, y + 1, RawU16::from(c).into_inner());
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Self::Error> {
        let area = area.intersection(&self.bounding_box());
        if let Some(br) = area.bottom_right() {
            let (x0, y0) = (area.top_left.x as u32, area.top_left.y as u32);
            self.fill_logical(x0, br.x as u32 + 1, y0, br.y as u32 + 1, RawU16::from(color).into_inner());
        }
        Ok(())
    }
}
