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

/// Where logical (upright) pixel `(x, y)` lies in the framebuffer: `(column, row)`. The panel is mounted on its side;
/// the frame is drawn turned 90 degrees counter-clockwise, v2's mapping (LVGL rotate90, host_tests/display_rot_test.c:
/// UI (x, y) at panel column y, row 719 - x), confirmed on the glass (2026-12-03: the clockwise turn showed upside
/// down). The logical top edge is the framebuffer's left column, the logical left edge its bottom row.
pub const fn to_phys(x: u32, y: u32) -> (u32, u32) {
    (y, WIDTH - 1 - x)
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

    /// Row stride in pixels and pixels in the buffer, for the text blitter's bounds check.
    pub(crate) fn raw_geometry(&self) -> (usize, usize) {
        (self.stride, self.pix.len())
    }

    /// The pixels, for the text blitter (which has checked its bounds and then calls `mark_rows`).
    pub(crate) fn raw_pixels(&mut self) -> &mut [u16] {
        self.pix
    }

    /// Book physical rows `[a, b)` as written.
    pub(crate) fn mark_rows(&mut self, a: u32, b: u32) {
        self.dirty = Some(self.dirty.map_or((a, b), |(x, y)| (x.min(a), y.max(b))));
    }

    /// Bytes per row.
    pub fn stride_bytes(&self) -> usize {
        self.stride * 2
    }

    /// Bytes of pixels behind the frame.
    pub fn len_bytes(&self) -> usize {
        self.pix.len() * 2
    }

    /// Fill the logical rectangle at `(x, y)`, `w x h`, clipped to the panel (#632 compositor).
    pub(crate) fn fill_rect(&mut self, x: u32, y: u32, w: u32, h: u32, raw: u16) {
        let (x1, y1) = (x.saturating_add(w).min(WIDTH), y.saturating_add(h).min(HEIGHT));
        if x < x1 && y < y1 {
            self.fill_logical(x, x1, y, y1, raw);
        }
    }

    /// Copy the logical rectangle at `(x, y)`, `w x h` (clipped to the panel), from `src`, rows of `sstride` pixels,
    /// whose pixel `(sx, sy)` lands at `(x, y)` (#632 compositor). Source rows past `src` are not copied. A logical
    /// column is one run of a physical row, so the copy walks the source in bands of `BAND` rows: per logical column,
    /// a short strided read of the band (cache lines the next column reuses) and one contiguous write.
    #[allow(clippy::too_many_arguments)] // a rectangle, a picture and an origin: grouping them hides nothing
    pub(crate) fn blit_rect(&mut self, x: u32, y: u32, w: u32, h: u32, src: &[u16], sstride: usize, sx: u32, sy: u32) {
        // 64 pixels: one 128-byte line of a physical row (the framebuffer is 128-aligned, a row 1440 bytes, so band
        // edges at multiples of 64 logical rows are line edges only every 4th row; aligned bands still halve the
        // partial-line writes of 32-pixel ones). The source's working set is BAND lines per surface row band.
        const BAND: u32 = 64;
        let (x1, y1) = (x.saturating_add(w).min(WIDTH), y.saturating_add(h).min(HEIGHT));
        // Rows the source holds whole from (sx, sy): the rest is clipped.
        let row_len = (x1.saturating_sub(x)) as usize;
        let src_rows = match src.len().checked_sub(sx as usize + row_len) {
            Some(room) if sstride > 0 => (room / sstride) as u32 + 1,
            _ => 0,
        };
        let y1 = y1.min(y.saturating_add(src_rows.saturating_sub(sy)));
        if x >= x1 || y >= y1 {
            return;
        }
        let len = self.pix.len();
        let mut band = y;
        while band < y1 {
            // Band edges at multiples of BAND (absolute), so interior bands start on a line boundary.
            let end = ((band / BAND + 1) * BAND).min(y1);
            for lx in x..x1 {
                let base = ((WIDTH - 1 - lx) as usize).saturating_mul(self.stride);
                let (d0, d1) = (base + band as usize, (base + end as usize).min(len));
                if d0 >= d1 {
                    continue;
                }
                // The source column, one pixel per source row: a stepped iterator, no per-pixel index maths or bounds
                // check (the row count was clipped to the source above).
                let s0 = (sy + band - y) as usize * sstride + (sx + lx - x) as usize;
                for (d, v) in self.pix[d0..d1].iter_mut().zip(src[s0..].iter().step_by(sstride)) {
                    *d = *v;
                }
            }
            band = end;
        }
        let (r0, r1) = (WIDTH - x1, WIDTH - x);
        let r1 = r1.min(len.div_ceil(self.stride) as u32);
        if r0 < r1 {
            self.mark_rows(r0, r1);
        }
    }

    /// Copy the logical rectangle at `(x, y)`, `w x h` (clipped to the panel), from a picture stored in the panel's own
    /// orientation (#632 `Layout::Panel`, the compositor's surface order): logical column c of the `sw x sh` picture is the run `src[(sw - 1 - c) * sh..]`
    /// of `sh` pixels, top to bottom, so each logical column is one contiguous copy into one physical row. `(sx, sy)`
    /// lands at `(x, y)`. Columns past `src` are not copied.
    #[allow(clippy::too_many_arguments)] // as blit_rect
    pub(crate) fn blit_native_rect(
        &mut self,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        src: &[u16],
        sw: u32,
        sh: u32,
        sx: u32,
        sy: u32,
    ) {
        let (x1, y1) = (x.saturating_add(w).min(WIDTH), y.saturating_add(h).min(HEIGHT));
        let run = y1.saturating_sub(y) as usize;
        if x >= x1 || run == 0 || sy as usize + run > sh as usize {
            return;
        }
        let len = self.pix.len();
        let mut rows: Option<(u32, u32)> = None;
        for lx in x..x1 {
            let c = sx + lx - x;
            if c >= sw {
                break;
            }
            let s0 = (sw - 1 - c) as usize * sh as usize + sy as usize;
            let pr = WIDTH - 1 - lx;
            let d0 = (pr as usize).saturating_mul(self.stride) + y as usize;
            if s0 + run > src.len() || d0 + run > len {
                continue;
            }
            self.pix[d0..d0 + run].copy_from_slice(&src[s0..s0 + run]);
            rows = Some(rows.map_or((pr, pr + 1), |(a, b)| (a.min(pr), b.max(pr + 1))));
        }
        if let Some((a, b)) = rows {
            self.mark_rows(a, b);
        }
    }

    /// Fill logical columns `[x0, x1)` of logical rows `[y0, y1)` (already inside the panel): physical rows
    /// `[WIDTH - x1, WIDTH - x0)`, physical columns `[y0, y1)`.
    fn fill_logical(&mut self, x0: u32, x1: u32, y0: u32, y1: u32, raw: u16) {
        let (c0, c1) = (y0 as usize, y1 as usize);
        let (r0, r1) = ((WIDTH - x1) as usize, (WIDTH - x0) as usize);
        let len = self.pix.len();
        // Whole rows (the full-frame fill): one span, no per-row start and end maths.
        if c0 == 0 && c1 == self.stride {
            let (start, end) = (r0.saturating_mul(self.stride), r1.saturating_mul(self.stride).min(len));
            if start < end {
                fill_u16(&mut self.pix[start..end], raw);
                // Only the rows the (possibly clipped) span reached; a partly written last row counts, as per row.
                let r1 = r1.min(end.div_ceil(self.stride));
                self.mark_rows(r0 as u32, r1 as u32);
            }
            return;
        }
        let mut booked: Option<(u32, u32)> = None;
        for row in r0..r1 {
            let base = row.saturating_mul(self.stride);
            // A short buffer clips here instead of panicking.
            let (start, end) = (base.saturating_add(c0), base.saturating_add(c1).min(len));
            if start < end {
                fill_u16(&mut self.pix[start..end], raw);
                let row = row as u32;
                booked = Some(booked.map_or((row, row + 1), |(a, b)| (a.min(row), b.max(row + 1))));
            }
        }
        if let Some((a, b)) = booked {
            self.mark_rows(a, b);
        }
    }
}

/// `s` filled with `raw`, two pixels per store: the u16 fill is one halfword store per pixel, and the framebuffer is
/// PSRAM, where the store count is the cost (#700, a full-frame fill was 12 ms at ~86 MB/s of a 106 MB/s bus).
fn fill_u16(s: &mut [u16], raw: u16) {
    // SAFETY: u32 has no invalid bit patterns and align_to_mut returns a correctly aligned middle.
    let (head, mid, tail) = unsafe { s.align_to_mut::<u32>() };
    head.fill(raw);
    mid.fill(u32::from(raw) | u32::from(raw) << 16);
    tail.fill(raw);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A whole-row fill into a short buffer books only the rows it reached (rev-700 L2): 400 full rows and 5 pixels
    /// of the next make rows 0..401, not the 720 the rectangle names.
    #[test]
    fn a_clipped_whole_row_fill_books_only_the_rows_it_wrote() {
        let mut px = vec![0u16; 720 * 400 + 5];
        let mut f = Frame::new(&mut px, 720).unwrap();
        let _ = f.fill_solid(&Rectangle::new(Point::zero(), Size::new(WIDTH, HEIGHT)), Rgb565::new(1, 2, 3));
        assert_eq!(f.take_dirty(), Some((0, 401)));
    }
}
