//! The text path of the UI (#700): a glyph blitter for `Frame`, and the generic embedded-graphics path it falls back
//! to. Text is the only drawing that bypasses embedded-graphics' per-pixel `DrawTarget` calls: with a background
//! colour it costs one `Pixel` per font pixel, each turned into a rotated `fill_solid` (80 ms for a status screen).
//!
//! The panel is turned (`to_phys`): a logical column is a run of consecutive framebuffer pixels in one physical
//! row. So a glyph is written column by column: one run of `char_h * scale` pixels is built from the glyph bits
//! once and copied to the `scale` physical rows the column covers. Rotation and bounds checks happen once per
//! text, not per pixel.
use crate::frame::{Frame, HEIGHT, WIDTH};
use embedded_graphics::{
    geometry::OriginDimensions,
    image::{ImageDrawable, ImageDrawableExt},
    mono_font::{MonoFont, MonoTextStyleBuilder},
    pixelcolor::{raw::RawU16, BinaryColor, Rgb565},
    prelude::*,
    primitives::Rectangle,
    text::{Baseline, Text},
    Pixel,
};

/// The longest glyph run (character height x scale) the blitter holds on the stack; taller text takes the slow path.
const RUN_MAX: usize = 160;
/// The widest glyph (columns) the blitter takes; it keeps a glyph's rows as bits of a `u32`, so also at most 32 rows.
const COLS_MAX: usize = 16;

/// Anything text can be drawn on. `Frame` and `FrameMut` blit; the default is the generic per-pixel path, so any
/// other `DrawTarget` gets the same pixels, only slowly.
pub trait Target: DrawTarget<Color = Rgb565> {
    /// Text at pixel `pos` (top-left), `scale` times `font`, `fg` on `bg` (see `draw_text`).
    fn draw_text(&mut self, pos: Point, s: &str, font: &MonoFont, scale: u32, fg: Rgb565, bg: Rgb565)
    where
        Self: Sized,
    {
        draw_text_generic(self, pos, s, font, scale, fg, bg);
    }
}

/// Text at pixel `pos` (top-left), `scale` times `font`, `fg` on `bg` (every pixel of the text box is written once).
/// `pos` is divided by `scale` (truncating) first, so a position that is not a multiple of it moves down to one.
/// Text partly off the panel is clipped. A `scale` of 0 draws nothing.
pub fn draw_text(fb: &mut impl Target, pos: Point, s: &str, font: &MonoFont, scale: u32, fg: Rgb565, bg: Rgb565) {
    fb.draw_text(pos, s, font, scale, fg, bg);
}

impl Target for Frame<'_> {
    fn draw_text(&mut self, pos: Point, s: &str, font: &MonoFont, scale: u32, fg: Rgb565, bg: Rgb565) {
        if !blit(self, pos, s, font, scale, fg, bg) {
            draw_text_generic(self, pos, s, font, scale, fg, bg);
        }
    }
}

/// embedded-graphics' text through `Scaled`: any target, any clipping.
pub(crate) fn draw_text_generic<D: DrawTarget<Color = Rgb565>>(
    fb: &mut D,
    pos: Point,
    s: &str,
    font: &MonoFont,
    scale: u32,
    fg: Rgb565,
    bg: Rgb565,
) {
    if scale == 0 {
        return;
    }
    let st = MonoTextStyleBuilder::new().font(font).text_color(fg).background_color(bg).build();
    let mut t = Scaled { fb, scale };
    let at = Point::new(pos.x / scale as i32, pos.y / scale as i32);
    let _ = Text::with_baseline(s, at, st, Baseline::Top).draw(&mut t);
}

/// Draws through a DrawTarget at an integer pixel scale (the built-in fonts have one size).
struct Scaled<'a, D> {
    fb: &'a mut D,
    scale: u32,
}

impl<D> OriginDimensions for Scaled<'_, D> {
    fn size(&self) -> Size {
        Size::new(WIDTH / self.scale, HEIGHT / self.scale)
    }
}

impl<D: DrawTarget<Color = Rgb565>> DrawTarget for Scaled<'_, D> {
    type Color = Rgb565;
    type Error = core::convert::Infallible;
    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(&mut self, pixels: I) -> Result<(), Self::Error> {
        let s = self.scale as i32;
        for Pixel(p, c) in pixels {
            let _ =
                self.fb.fill_solid(&Rectangle::new(Point::new(p.x * s, p.y * s), Size::new(self.scale, self.scale)), c);
        }
        Ok(())
    }
}

/// Receives one glyph's pixels (row-major, `cw` wide) and keeps them as one bit mask per column (bit `gy` = row
/// `gy` is foreground). The font's bitmap is private to embedded-graphics, so its own image drawing is the way in.
struct Columns {
    cols: [u32; COLS_MAX],
    cw: usize,
}

impl OriginDimensions for Columns {
    fn size(&self) -> Size {
        Size::new(self.cw as u32, 32)
    }
}

impl DrawTarget for Columns {
    type Color = BinaryColor;
    type Error = core::convert::Infallible;
    fn draw_iter<I: IntoIterator<Item = Pixel<BinaryColor>>>(&mut self, _: I) -> Result<(), Self::Error> {
        Ok(())
    }
    fn fill_contiguous<I: IntoIterator<Item = BinaryColor>>(
        &mut self,
        _: &Rectangle,
        colors: I,
    ) -> Result<(), Self::Error> {
        self.cols = [0; COLS_MAX];
        for (k, c) in colors.into_iter().enumerate() {
            if c == BinaryColor::On {
                self.cols[k % self.cw] |= 1 << (k / self.cw);
            }
        }
        Ok(())
    }
}

/// Blit `s` into `f`; false when the text is not wholly inside the panel and the buffer (or the font has spacing,
/// or the run is too tall): nothing is written then and the generic path draws it, clipped.
fn blit(f: &mut Frame, pos: Point, s: &str, font: &MonoFont, scale: u32, fg: Rgb565, bg: Rgb565) -> bool {
    let (cw, ch) = (font.character_size.width as usize, font.character_size.height as usize);
    let sc = scale as usize;
    let n = s.chars().count();
    if scale == 0 || n == 0 {
        return true;
    }
    if font.character_spacing != 0
        || cw == 0
        || cw > COLS_MAX
        || ch > 32
        || ch * sc > RUN_MAX
        || pos.x < 0
        || pos.y < 0
        || s.contains(['\n', '\r'])
    {
        // Also a string with a line break: embedded-graphics' `Text` starts a new line at '\n' and drops '\r'.
        return false;
    }
    let (x0, y0) = ((pos.x / scale as i32) as usize * sc, (pos.y / scale as i32) as usize * sc);
    let (w, h) = (n * cw * sc, ch * sc);
    let (stride, len) = f.raw_geometry();
    // The last physical row written is WIDTH - 1 - x0; its run ends at column y0 + h.
    if x0 + w > WIDTH as usize || y0 + h > HEIGHT as usize || (WIDTH as usize - 1 - x0) * stride + y0 + h > len {
        return false;
    }
    let (fg, bg) = (RawU16::from(fg).into_inner(), RawU16::from(bg).into_inner());
    let per_row = font.image.size().width as usize / cw;
    let pix = f.raw_pixels();
    let mut run = [0u16; RUN_MAX];
    let mut glyph = Columns { cols: [0; COLS_MAX], cw };
    for (i, c) in s.chars().enumerate() {
        let g = font.glyph_mapping.index(c);
        let (gx0, gy0) = (g % per_row * cw, g / per_row * ch);
        let cell = Rectangle::new(Point::new(gx0 as i32, gy0 as i32), font.character_size);
        let _ = font.image.sub_image(&cell).draw(&mut glyph);
        for gx in 0..cw {
            for gy in 0..ch {
                let v = if glyph.cols[gx] >> gy & 1 != 0 { fg } else { bg };
                run[gy * sc..(gy + 1) * sc].fill(v);
            }
            let x = x0 + (i * cw + gx) * sc;
            for sx in 0..sc {
                let base = (WIDTH as usize - 1 - (x + sx)) * stride + y0;
                pix[base..base + h].copy_from_slice(&run[..h]);
            }
        }
    }
    f.mark_rows(WIDTH - (x0 + w) as u32, WIDTH - x0 as u32);
    true
}
