//! The text path of the UI (#700): a glyph blitter for `Frame`, and the generic embedded-graphics path it falls back
//! to. Text is the only drawing that bypasses embedded-graphics' per-pixel `DrawTarget` calls: with a background
//! colour it costs one `Pixel` per font pixel, each turned into a rotated `fill_solid` (80 ms for a status screen).
//!
//! The panel is turned (`to_phys`): a logical column is a run of consecutive framebuffer pixels in one physical
//! row. So a glyph is written column by column: one run of `char_h * scale` pixels is built from the glyph bits
//! once and copied to the `scale` physical rows the column covers. Rotation and bounds checks happen once per
//! text, not per pixel.
use crate::frame::{Frame, HEIGHT, WIDTH};
use crate::glyphs::text_cells;
use crate::upright::draw_glyphs;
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
    fn draw_text(&mut self, pos: Point, s: &str, font: &MonoFont, scale: u32, fg: Rgb565, bg: Option<Rgb565>)
    where
        Self: Sized,
    {
        draw_text_generic(self, pos, s, font, scale, fg, bg);
    }
}

/// Text at pixel `pos` (top-left), `scale` times `font`, `fg` on `bg`; with `bg` the whole text box is written once,
/// with `None` only the glyph pixels (slower: no blitter). A `pos` that is not a multiple of `scale` is truncated
/// toward zero to one. Text partly off the panel is clipped. A `scale` of 0 (or past the panel width) draws nothing.
/// `MonoFont` is embedded-graphics' type: to be wrapped before the SDK freeze (#627).
pub fn draw_text(
    fb: &mut impl Target,
    pos: Point,
    s: &str,
    font: &MonoFont,
    scale: u32,
    fg: Rgb565,
    bg: Option<Rgb565>,
) {
    fb.draw_text(pos, s, font, scale, fg, bg);
}

impl Target for Frame<'_> {
    fn draw_text(&mut self, pos: Point, s: &str, font: &MonoFont, scale: u32, fg: Rgb565, bg: Option<Rgb565>) {
        if !self.blit_text(pos, s, font, scale, fg, bg) {
            draw_text_generic(self, pos, s, font, scale, fg, bg);
        }
    }
}

impl Frame<'_> {
    /// The blitter alone: true when it drew the text (or there was nothing to draw), false when it declined and wrote
    /// nothing (text not wholly on the panel and in the buffer, `bg` None, line breaks, not ASCII, a font or scale it does not
    /// take). `draw_text` falls back to the generic path then; this is public so a test can pin which path ran.
    pub fn blit_text(
        &mut self,
        pos: Point,
        s: &str,
        font: &MonoFont,
        scale: u32,
        fg: Rgb565,
        bg: Option<Rgb565>,
    ) -> bool {
        match bg {
            Some(bg) => blit(self, pos, s, font, scale, fg, bg),
            None => scale == 0 || s.is_empty(),
        }
    }
}

/// The width in pixels of `s` (its widest line, `cells` of its characters) at `scale`: what a caller needs to right-align or clear text.
pub fn text_width(s: &str, font: &MonoFont, scale: u32) -> u32 {
    let step = font.character_size.width.saturating_add(font.character_spacing);
    let chars = s.split('\n').map(|l| text_cells(l.trim_end_matches('\r'))).max().unwrap_or(0) as u32;
    // The last character carries no spacing after it.
    let w = (chars.saturating_mul(step)).saturating_sub(if chars > 0 { font.character_spacing } else { 0 });
    w.saturating_mul(scale)
}

/// embedded-graphics' text through `Scaled`: any target, any clipping.
pub(crate) fn draw_text_generic<D: DrawTarget<Color = Rgb565>>(
    fb: &mut D,
    pos: Point,
    s: &str,
    font: &MonoFont,
    scale: u32,
    fg: Rgb565,
    bg: Option<Rgb565>,
) {
    // A scale past the panel shows nothing (a glyph pixel would be wider than the panel); stops the maths below too.
    // Text starting past the right or bottom edge shows nothing, and a position near i32::MAX would overflow below.
    if scale == 0 || scale > WIDTH || pos.x >= WIDTH as i32 || pos.y >= HEIGHT as i32 {
        return;
    }
    if !s.is_ascii() && font.character_size.width <= 16 && font.character_size.height <= 32 {
        draw_letters(fb, pos, s, font, scale, fg, bg);
        return;
    }
    let mut st = MonoTextStyleBuilder::new().font(font).text_color(fg);
    if let Some(bg) = bg {
        st = st.background_color(bg);
    }
    let st = st.build();
    let mut t = Scaled { fb, scale };
    let at = Point::new(pos.x / scale as i32, pos.y / scale as i32);
    let _ = Text::with_baseline(s, at, st, Baseline::Top).draw(&mut t);
}

/// The generic path of a text that is not all ASCII (#884): the same places, its glyphs from `draw_glyphs`.
fn draw_letters<D: DrawTarget<Color = Rgb565>>(
    fb: &mut D,
    pos: Point,
    s: &str,
    font: &MonoFont,
    scale: u32,
    fg: Rgb565,
    bg: Option<Rgb565>,
) {
    let sc = i64::from(scale);
    let snap = |v: i32| i64::from(v / scale as i32) * sc;
    let x = snap(pos.x);
    let mut fill = |x: i64, y: i64, w: i64, h: i64, c| {
        // what lies past an i32 is far off any target
        if let (Ok(x), Ok(y)) = (i32::try_from(x), i32::try_from(y)) {
            let size = Size::new(w.min(i64::from(i32::MAX)) as u32, h as u32);
            let _ = fb.fill_solid(&Rectangle::new(Point::new(x, y), size), c);
        }
    };
    let h = i64::from(font.character_size.height) * sc;
    for (i, line) in s.split('\n').map(|l| l.trim_end_matches('\r')).enumerate() {
        let y = snap(pos.y) + i as i64 * h;
        if y >= i64::from(HEIGHT) {
            break;
        }
        if let Some(bg) = bg {
            fill(x, y, text_cells(line) as i64 * i64::from(font.character_size.width) * sc, h, bg);
        }
        draw_glyphs(line, font, (x, y, sc), |_, _| true, |x, y, w, h| fill(x, y, w, h, fg));
    }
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
            let _ = self.fb.fill_solid(
                &Rectangle::new(
                    Point::new(p.x.saturating_mul(s), p.y.saturating_mul(s)),
                    Size::new(self.scale, self.scale),
                ),
                c,
            );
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
        // Counters, not `k % cw` and `k / cw`: a divide per font pixel was most of a glyph's cost (#700).
        let (mut gx, mut gy) = (0, 0);
        for c in colors {
            if c == BinaryColor::On {
                self.cols[gx] |= 1 << gy;
            }
            gx += 1;
            if gx == self.cw {
                gx = 0;
                gy += 1;
            }
        }
        Ok(())
    }
}

/// Blit `s` into `f`; false when the text is not wholly inside the panel and the buffer (or the font has spacing,
/// or the run is too tall): nothing is written then and the generic path draws it, clipped.
fn blit(f: &mut Frame, pos: Point, s: &str, font: &MonoFont, scale: u32, fg: Rgb565, bg: Rgb565) -> bool {
    let (cw, ch) = (font.character_size.width as usize, font.character_size.height as usize);
    let n = s.len();
    if scale == 0 || n == 0 {
        return true;
    }
    // Before any multiplication: past RUN_MAX nothing below can overflow, and the run would not fit anyway.
    if scale as usize > RUN_MAX {
        return false;
    }
    let sc = scale as usize;
    if font.character_spacing != 0
        || cw == 0
        || cw > COLS_MAX
        || ch > 32
        || ch * sc > RUN_MAX
        || pos.x < 0
        || pos.y < 0
        || s.contains(['\n', '\r'])
        || !s.is_ascii()
    {
        // Also a string with a line break: embedded-graphics' `Text` starts a new line at '\n' and drops '\r'. What is not
        // ASCII (#884) goes the generic way too: this is the kernel's blitter, and its texts are ASCII.
        return false;
    }
    let (x0, y0) = ((pos.x / scale as i32) as usize * sc, (pos.y / scale as i32) as usize * sc);
    let h = ch * sc;
    // n is unbounded: a checked width, so a huge string declines instead of wrapping.
    let Some(w) = n.checked_mul(cw * sc) else { return false };
    let (stride, len) = f.raw_geometry();
    let on_panel = x0.checked_add(w).is_some_and(|e| e <= WIDTH as usize) && y0 + h <= HEIGHT as usize;
    // The last physical row written is WIDTH - 1 - x0; its run ends at column y0 + h.
    if !on_panel
        || (WIDTH as usize - 1 - x0).checked_mul(stride).and_then(|b| b.checked_add(y0 + h)).is_none_or(|e| e > len)
    {
        return false;
    }
    let (fg, bg) = (RawU16::from(fg).into_inner(), RawU16::from(bg).into_inner());
    let per_row = font.image.size().width as usize / cw;
    let pix = f.raw_pixels();
    let mut run = [0u16; RUN_MAX];
    let mut glyph = Columns { cols: [0; COLS_MAX], cw };
    let mut last = None;
    for (i, c) in s.chars().enumerate() {
        // Padded text repeats characters (runs of spaces): decode a glyph only when it changes.
        if last != Some(c) {
            let g = font.glyph_mapping.index(c);
            let (gx0, gy0) = (g % per_row * cw, g / per_row * ch);
            let cell = Rectangle::new(Point::new(gx0 as i32, gy0 as i32), font.character_size);
            let _ = font.image.sub_image(&cell).draw(&mut glyph);
            last = Some(c);
        }
        for (gx, &col) in glyph.cols.iter().enumerate().take(cw) {
            for gy in 0..ch {
                let v = if col >> gy & 1 != 0 { fg } else { bg };
                if sc == 1 {
                    run[gy] = v;
                } else {
                    run[gy * sc..(gy + 1) * sc].fill(v);
                }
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
