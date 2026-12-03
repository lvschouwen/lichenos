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

/// A 720x720 RGB565 view over `pix`, `stride` pixels per row (at least `WIDTH`).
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

    fn put_row(&mut self, y: usize, x0: usize, x1: usize, raw: u16) {
        let start = y.saturating_mul(self.stride).saturating_add(x0);
        let end = y.saturating_mul(self.stride).saturating_add(x1);
        // A short buffer clips here instead of panicking.
        let end = end.min(self.pix.len());
        if start < end {
            self.pix[start..end].fill(raw);
            let y = y as u32;
            self.dirty = Some(self.dirty.map_or((y, y + 1), |(a, b)| (a.min(y), b.max(y + 1))));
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
                let (x, y) = (p.x as usize, p.y as usize);
                self.put_row(y, x, x + 1, RawU16::from(c).into_inner());
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Self::Error> {
        let area = area.intersection(&self.bounding_box());
        if let Some(br) = area.bottom_right() {
            let raw = RawU16::from(color).into_inner();
            for y in area.top_left.y..=br.y {
                self.put_row(y as usize, area.top_left.x as usize, br.x as usize + 1, raw);
            }
        }
        Ok(())
    }
}
