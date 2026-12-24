//! The text blitter for an upright surface (#652): any `&mut [u16]` with a stride, no rotation. The sibling of the
//! rotated `Frame` blitter in `text.rs` (#700), which it leaves alone.
//!
//! A glyph is decoded once into one bit mask per row (repeated characters reuse it), then drawn as runs: each run of
//! set bits in a glyph row becomes `scale` slice fills, so a glyph costs a handful of `fill` calls instead of a
//! rectangle intersection per font pixel. With a background colour the text box is filled first, one fill per row.
//! Positions are pixel exact (the generic path truncates them to a multiple of the scale) and any text is clipped.
use crate::glyphs::{cells, lower_accent, rows_of, text_cells, Rows};
use embedded_graphics::{
    geometry::OriginDimensions,
    image::{ImageDrawable, ImageDrawableExt},
    mono_font::MonoFont,
    pixelcolor::{raw::RawU16, BinaryColor, Rgb565},
    prelude::*,
    primitives::Rectangle,
    Pixel,
};

/// The widest glyph (columns) and tallest (rows) taken: and a glyph at most 32 rows.
const COLS_MAX: usize = 16;
const ROWS_MAX: usize = 32;
/// Scales past this decline (the generic path draws them).
const SCALE_MAX: u32 = 64;

/// The window drawing is confined to, in pixels: `[x0, x1) x [y0, y1)`.
#[derive(Clone, Copy, Debug)]
pub struct Clip {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

/// One glyph as a bit mask per row (bit `gx` = column `gx` is foreground).
struct GlyphRows {
    rows: Rows,
    cw: usize,
}

/// The rows of an ASCII character of `font`, whose cell is at most 16 x 32.
pub(crate) fn decode(font: &MonoFont, c: char) -> Rows {
    let (cw, ch) = (font.character_size.width as usize, font.character_size.height as usize);
    let mut glyph = GlyphRows { rows: [0; ROWS_MAX], cw };
    let (g, per_row) = (font.glyph_mapping.index(c), (font.image.size().width as usize / cw.max(1)).max(1));
    let cell = Rectangle::new(Point::new((g % per_row * cw) as i32, (g / per_row * ch) as i32), font.character_size);
    let _ = font.image.sub_image(&cell).draw(&mut glyph);
    glyph.rows
}

impl OriginDimensions for GlyphRows {
    fn size(&self) -> Size {
        Size::new(self.cw as u32, ROWS_MAX as u32)
    }
}

impl DrawTarget for GlyphRows {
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
        self.rows = [0; ROWS_MAX];
        let (mut gx, mut gy) = (0, 0);
        for c in colors {
            if c == BinaryColor::On {
                self.rows[gy] |= 1 << gx;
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

/// The pixels and window a blit writes to, and how many slice fills it made (what the tests count).
struct Sink<'a> {
    pix: &'a mut [u16],
    stride: usize,
    /// 0 for an upright surface; the surface height when `pix` is in panel order (`stride` is then the width and
    /// column `x` is the run of `panel_h` pixels at `(stride - 1 - x) * panel_h`, #805).
    panel_h: usize,
    clip: Clip,
    fills: usize,
}

impl Sink<'_> {
    /// Fill `[x, x + len)` of row `y` with `v`, clipped; counts only fills that touched pixels.
    fn fill(&mut self, y: i64, x: i64, len: i64, v: u16) {
        let c = self.clip;
        let (a, b) = (x.max(c.x0 as i64), (x + len).min(c.x1 as i64));
        if y < c.y0 as i64 || y >= c.y1 as i64 || a >= b {
            return;
        }
        if self.panel_h != 0 {
            // a row run is one pixel in each of its columns in panel order
            for cx in a as usize..b as usize {
                self.pix[(self.stride - 1 - cx) * self.panel_h + y as usize] = v;
            }
        } else {
            let o = y as usize * self.stride;
            self.pix[o + a as usize..o + b as usize].fill(v);
        }
        self.fills += 1;
    }

    /// A `w` x `h` block at `(x, y)`.
    fn block(&mut self, x: i64, y: i64, w: i64, h: i64, v: u16) {
        for r in y.max(self.clip.y0 as i64)..(y + h).min(self.clip.y1 as i64) {
            self.fill(r, x, w, v);
        }
    }
}

/// Draw `s` with its top-left at `pos`, `scale` times `font`, `fg` over `bg` (or over what is there when `None`), into
/// `pix` (`stride` pixels per row) inside `clip`. Returns the number of slice fills made, or `None` when it declines
/// and writes nothing: `clip` not inside the slice, a font it does not take (spacing, over 16 columns or 32 rows), a
/// scale over 64, or a line break in `s`; draw those with `draw_text`. A scale of 0 or an empty string draws nothing.
#[allow(clippy::too_many_arguments)]
pub fn blit_text_upright(
    pix: &mut [u16],
    stride: usize,
    clip: Clip,
    pos: Point,
    s: &str,
    font: &MonoFont,
    scale: u32,
    fg: Rgb565,
    bg: Option<Rgb565>,
) -> Option<usize> {
    blit(pix, (stride, 0), clip, pos, s, font, scale, fg, bg)
}

/// `blit_text_upright` for a `w x h` surface stored in panel order (#805): the text is still drawn with a top-left
/// origin at the exact pixel, each run lands where the panel scan wants it, and nothing is staged. Declines (writes
/// nothing, `None`) like the upright blitter, and also for a slice shorter than `w * h` or a clip outside `w x h`.
#[allow(clippy::too_many_arguments)]
pub fn blit_text_panel(
    pix: &mut [u16],
    (w, h): (usize, usize),
    clip: Clip,
    pos: Point,
    s: &str,
    font: &MonoFont,
    scale: u32,
    fg: Rgb565,
    bg: Option<Rgb565>,
) -> Option<usize> {
    if h == 0 || w == 0 || pix.len() < w * h || clip.y1 as i64 > h as i64 {
        return None;
    }
    blit(pix, (w, h), clip, pos, s, font, scale, fg, bg)
}

/// The shared blitter: `(stride, panel_h)`, `panel_h` 0 for an upright surface.
#[allow(clippy::too_many_arguments)]
fn blit(
    pix: &mut [u16],
    (stride, panel_h): (usize, usize),
    clip: Clip,
    pos: Point,
    s: &str,
    font: &MonoFont,
    scale: u32,
    fg: Rgb565,
    bg: Option<Rgb565>,
) -> Option<usize> {
    let (cw, ch) = (font.character_size.width as usize, font.character_size.height as usize);
    let inside = clip.x0 >= 0
        && clip.y0 >= 0
        && clip.x0 <= clip.x1
        && clip.y0 <= clip.y1
        && clip.x1 as usize <= stride
        && (panel_h != 0 || clip.y1 <= clip.y0 || (clip.y1 as usize - 1) * stride + clip.x1 as usize <= pix.len());
    if !inside
        || font.character_spacing != 0
        || cw == 0
        || cw > COLS_MAX
        || ch > ROWS_MAX
        || scale > SCALE_MAX
        || s.contains(['\n', '\r'])
    {
        return None;
    }
    let n = text_cells(s);
    if scale == 0 || n == 0 {
        return Some(0);
    }
    let mut sink = Sink { pix, stride, panel_h, clip, fills: 0 };
    let sc = scale as i64;
    let (x0, y0) = (pos.x as i64, pos.y as i64);
    if let Some(bg) = bg {
        sink.block(x0, y0, (n * cw) as i64 * sc, ch as i64 * sc, RawU16::from(bg).into_inner());
    }
    let fg = RawU16::from(fg).into_inner();
    let (left, right) = (clip.x0 as i64, clip.x1 as i64);
    // A glyph wholly outside the window costs nothing.
    let seen = |x: i64, w: i64| x + w * sc > left && x < right;
    draw_glyphs(s, font, (x0, y0, sc), seen, |x, y, w, h| sink.block(x, y, w, h, fg));
    Some(sink.fills)
}

/// The foreground runs of every glyph of a text on one line, as blocks `(x, y, w, h)`. `seen` says whether anything of a glyph
/// at `x`, `w` font pixels wide, can show.
pub(crate) fn draw_glyphs(
    s: &str,
    font: &MonoFont,
    (x0, y0, sc): (i64, i64, i64),
    seen: impl Fn(i64, i64) -> bool,
    mut block: impl FnMut(i64, i64, i64, i64),
) {
    let (cw, ch) = (font.character_size.width as i64, font.character_size.height as usize);
    let mut rows: Rows = [0; ROWS_MAX];
    let mut last = None;
    let mut x = x0;
    // the character an accent goes over: where it is, how wide, and its first row once that is known
    let mut under: Option<(i64, i64, Option<usize>)> = None;
    for (i, c) in s.char_indices() {
        let n = if c.is_ascii() { 1 } else { cells(c) };
        let w = n as i64 * cw;
        if n == 0 {
            let mut accent = [0; ROWS_MAX];
            let Some((ux, uw, top)) = under.filter(|u| seen(u.0, u.1)) else { continue };
            if rows_of(&s[i..], 0, font, &mut accent, |_, _| {}) {
                let top = top.unwrap_or_else(|| rows.iter().position(|r| *r != 0).unwrap_or(ch));
                under = Some((ux, uw, Some(lower_accent(&mut accent, top, ch))));
                runs(&accent[..ch], (ux + (uw - cw) / 2 * sc, y0, sc), &mut block);
            }
            continue;
        }
        let at = x;
        x += w * sc;
        under = Some((at, w, None));
        if !seen(at, w) {
            last = None;
            continue;
        }
        // Padded text repeats characters (runs of spaces): decode a glyph only when it changes.
        if last != Some(c) {
            if c.is_ascii() {
                rows = decode(font, c);
            } else {
                rows_of(&s[i..], n, font, &mut rows, |l, rows| *rows = decode(font, l));
            }
            last = Some(c);
        }
        runs(&rows[..ch], (at, y0, sc), &mut block);
    }
}

/// The runs of set bits in `rows` as blocks, the first row at `(x0, y0)`.
fn runs(rows: &[u32], (x0, y0, sc): (i64, i64, i64), block: &mut impl FnMut(i64, i64, i64, i64)) {
    for (gy, &row) in rows.iter().enumerate() {
        let mut bits = row;
        let mut at = 0u32;
        while bits != 0 {
            let skip = bits.trailing_zeros();
            bits >>= skip;
            at += skip;
            let run = bits.trailing_ones();
            block(x0 + at as i64 * sc, y0 + gy as i64 * sc, run as i64 * sc, sc);
            bits = bits.checked_shr(run).unwrap_or(0);
            at += run;
        }
    }
}
