//! The caller's pixels: RGB565 with a clip window that widgets set around their own text. Upright row-major
//! (`Surface::new`), or the panel's scan order (`Surface::new_panel`, #805): widgets still draw with a top-left origin and
//! the surface writes each pixel where the panel wants it, so an app draws straight into a mapped gfx surface with no
//! staging picture.
use crate::geom::Rect;
use crate::sprite::{blend, Sprite};
use embedded_graphics::{
    geometry::{OriginDimensions, Size},
    pixelcolor::{raw::RawU16, Rgb565},
    prelude::*,
    primitives::Rectangle,
    Pixel,
};
use lichen_gfx::{blit_text_panel, blit_text_upright, Clip, Target};

/// Largest side accepted: keeps every index product far from overflow.
const SIDE_MAX: u32 = 4096;

/// `w` x `h` pixels at `stride` pixels per row inside `pix`. Every write is clipped to the surface and the clip window.
pub struct Surface<'a> {
    pix: &'a mut [u16],
    w: i32,
    h: i32,
    stride: usize,
    /// Panel order: logical column `x` is the run of `h` pixels at `(w - 1 - x) * h`, top to bottom (abi.md, gfx).
    panel: bool,
    clip: Rect,
}

/// The index of upright pixel `(x, y)` in a `w x h` surface stored in panel order. The same arithmetic as the SDK's
/// `gfx::panel_index` and lichen-gfx `Layout::Panel` (a lichen-home test pins the three).
pub const fn panel_index(w: usize, h: usize, x: usize, y: usize) -> usize {
    (w - 1 - x) * h + y
}

impl<'a> Surface<'a> {
    /// None for a zero or oversized side, a stride below `w`, or a slice too short for the last row.
    pub fn new(pix: &'a mut [u16], w: u32, h: u32, stride: usize) -> Option<Self> {
        if w == 0 || h == 0 || w > SIDE_MAX || h > SIDE_MAX || stride < w as usize {
            return None;
        }
        let need = stride.checked_mul(h as usize - 1).and_then(|n| n.checked_add(w as usize));
        if need.is_none_or(|n| pix.len() < n) {
            return None;
        }
        let (w, h) = (w as i32, h as i32);
        Some(Surface { pix, w, h, stride, panel: false, clip: Rect::new(0, 0, w, h) })
    }

    /// A `w` x `h` surface stored in panel order over `pix` (at least `w * h` words): the caller's mapped gfx surface.
    /// None for a zero or oversized side or a short slice.
    pub fn new_panel(pix: &'a mut [u16], w: u32, h: u32) -> Option<Self> {
        let mut s = Surface::new(pix, w, h, w as usize)?;
        // the upright check above needs only (h - 1) * w + w words; the panel layout needs all w * h
        if s.pix.len() < (w as usize) * (h as usize) {
            return None;
        }
        s.panel = true;
        Some(s)
    }

    /// The index of `(x, y)`, which the caller has checked to be inside the surface.
    fn at(&self, x: i32, y: i32) -> usize {
        if self.panel {
            panel_index(self.w as usize, self.h as usize, x as usize, y as usize)
        } else {
            y as usize * self.stride + x as usize
        }
    }

    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    /// Restrict drawing to `r` (intersected with the surface); `clear_clip` lifts it.
    pub fn set_clip(&mut self, r: Rect) {
        self.clip = r.intersect(self.bounds());
    }

    pub fn clear_clip(&mut self) {
        self.clip = self.bounds();
    }

    /// The pixel at `(x, y)` as raw RGB565, None outside the surface.
    pub fn pixel(&self, x: i32, y: i32) -> Option<u16> {
        let inside = x >= 0 && y >= 0 && x < self.w && y < self.h;
        inside.then(|| self.pix[self.at(x, y)])
    }

    pub fn fill_rect(&mut self, r: Rect, c: Rgb565) {
        let r = r.intersect(self.clip);
        if r.is_empty() {
            return;
        }
        let v = RawU16::from(c).into_inner();
        if self.panel {
            // one slice fill per column
            for x in r.x..r.right() {
                let col = self.at(x, 0);
                self.pix[col + r.y as usize..col + r.bottom() as usize].fill(v);
            }
            return;
        }
        for y in r.y..r.bottom() {
            let o = y as usize * self.stride + r.x as usize;
            self.pix[o..o + r.w as usize].fill(v);
        }
    }

    /// `sp` with its top-left at `(x, y)`, clipped; masked pixels leave what is there, alpha blends over it.
    pub fn blit(&mut self, x: i32, y: i32, sp: &Sprite) {
        let r = Rect::new(x, y, sp.width(), sp.height()).intersect(self.clip);
        if self.panel {
            self.blit_panel(x, y, sp, r);
            return;
        }
        for dy in r.y..r.bottom() {
            let sy = (dy - y) as usize;
            let dst = &mut self.pix[dy as usize * self.stride + r.x as usize..][..r.w as usize];
            let src = &sp.row(sy)[(r.x - x) as usize..][..r.w as usize];
            if sp.is_opaque() {
                dst.copy_from_slice(src);
                continue;
            }
            for (i, (d, s)) in dst.iter_mut().zip(src).enumerate() {
                match sp.alpha((r.x - x) as usize + i, sy) {
                    0 => {}
                    255 => *d = *s,
                    a => *d = blend(*s, *d, a),
                }
            }
        }
    }

    /// `blit` for a panel-order surface: `r` is the clipped rectangle, pixel by pixel (a sprite row is not contiguous there).
    fn blit_panel(&mut self, x: i32, y: i32, sp: &Sprite, r: Rect) {
        for dy in r.y..r.bottom() {
            let sy = (dy - y) as usize;
            let src = &sp.row(sy)[(r.x - x) as usize..][..r.w as usize];
            for (i, s) in src.iter().enumerate() {
                let sx = (r.x - x) as usize + i;
                let at = self.at(r.x + i as i32, dy);
                match if sp.is_opaque() { 255 } else { sp.alpha(sx, sy) } {
                    0 => {}
                    255 => self.pix[at] = *s,
                    a => self.pix[at] = blend(*s, self.pix[at], a),
                }
            }
        }
    }

    /// A `t` px outline just inside `r`.
    pub fn stroke_rect(&mut self, r: Rect, t: i32, c: Rgb565) {
        let (b, rt) = (r.bottom().saturating_sub(t), r.right().saturating_sub(t));
        let side = r.h.saturating_sub(t.saturating_mul(2));
        self.fill_rect(Rect::new(r.x, r.y, r.w, t), c);
        self.fill_rect(Rect::new(r.x, b, r.w, t), c);
        self.fill_rect(Rect::new(r.x, r.y.saturating_add(t), t, side), c);
        self.fill_rect(Rect::new(rt, r.y.saturating_add(t), t, side), c);
    }

    /// Text with its top-left at `(x, y)` over whatever is there, clipped to the clip window. The run-based blitter
    /// draws it at the exact pixel; what it declines (line breaks) goes the generic way, position snapped to the scale.
    pub fn text(&mut self, x: i32, y: i32, s: &str, size: crate::TextSize, c: Rgb565) {
        let (font, scale) = (size.font(), size.scale());
        let k = self.clip;
        let clip = Clip { x0: k.x, y0: k.y, x1: k.right(), y1: k.bottom() };
        if k.is_empty() {
            return;
        }
        let drawn = if self.panel {
            blit_text_panel(
                self.pix,
                (self.w as usize, self.h as usize),
                clip,
                Point::new(x, y),
                s,
                font,
                scale,
                c,
                None,
            )
        } else {
            blit_text_upright(self.pix, self.stride, clip, Point::new(x, y), s, font, scale, c, None)
        };
        if drawn.is_some() {
            return;
        }
        lichen_gfx::draw_text(self, Point::new(x, y), s, font, scale, c, None);
    }

    pub fn text_width(s: &str, size: crate::TextSize) -> i32 {
        lichen_gfx::text_width(s, size.font(), size.scale()) as i32
    }
}

impl OriginDimensions for Surface<'_> {
    fn size(&self) -> Size {
        Size::new(self.w as u32, self.h as u32)
    }
}

impl DrawTarget for Surface<'_> {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(&mut self, pixels: I) -> Result<(), Self::Error> {
        for Pixel(p, c) in pixels {
            self.fill_rect(Rect::new(p.x, p.y, 1, 1), c);
        }
        Ok(())
    }

    fn fill_solid(&mut self, a: &Rectangle, c: Rgb565) -> Result<(), Self::Error> {
        let (x, y) = (a.top_left.x, a.top_left.y);
        self.fill_rect(
            Rect::new(x, y, a.size.width.min(i32::MAX as u32) as i32, a.size.height.min(i32::MAX as u32) as i32),
            c,
        );
        Ok(())
    }
}

impl Target for Surface<'_> {}
