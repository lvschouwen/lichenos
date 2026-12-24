//! The pictures of the characters that are not ASCII (#884): letters, symbols and emoji, packed by `tools/gen_font.py`
//! (its head has the format). Only the display service has these tables (`font_picture` is what it answers GLYPHS with);
//! an app asks it, and nothing of this is linked into an app or the kernel.
mod emoji;
mod letters;

use crate::glyphs::cells;
use lichen_abi::svc::glyphs::{Picture, Size, ROWS};

/// Pictures of one width, packed.
pub struct Set {
    width: u32,
    count: usize,
    /// Where every eighth picture starts.
    index: &'static [u16],
    common: &'static [u32; 32],
    bits: &'static [u8],
}

const EVERY: usize = 8;
/// The width of the drawings, whose packing knows mirrored ones.
const DRAWING_W: u32 = 20;

struct Bits<'a> {
    from: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn take(&mut self, n: u32) -> u32 {
        let mut v = 0;
        for i in 0..n {
            v |= u32::from(self.from.get(self.at / 8).copied().unwrap_or(0) >> (self.at % 8) & 1) << i;
            self.at += 1;
        }
        v
    }
}

impl Set {
    /// The rows of picture `i`, its columns from bit 0.
    fn rows(&self, i: usize) -> [u32; ROWS] {
        let mut rows = [0; ROWS];
        let Some(&at) = self.index.get(i / EVERY).filter(|_| i < self.count) else { return rows };
        let mut bits = Bits { from: self.bits, at: usize::from(at) * 8 };
        for _ in 0..=i % EVERY {
            rows = [0; ROWS];
            self.unpack(&mut bits, &mut rows);
            bits.at = bits.at.next_multiple_of(8);
        }
        rows
    }

    fn unpack(&self, bits: &mut Bits, rows: &mut [u32; ROWS]) {
        let (top, n) = (bits.take(5) as usize, bits.take(5) as usize);
        let half = self.width == DRAWING_W && bits.take(1) == 1;
        let mut row = 0;
        for y in top..top + n {
            if bits.take(1) == 0 {
                row = if bits.take(1) == 1 {
                    self.common[bits.take(5) as usize]
                } else if half {
                    let left = bits.take(self.width / 2);
                    left | left.reverse_bits() >> (32 - self.width)
                } else {
                    bits.take(self.width)
                };
            }
            if let Some(r) = rows.get_mut(y) {
                *r = row;
            }
        }
    }
}

/// The place of `c` among the letters.
fn letter(c: char) -> Option<usize> {
    let c = u32::from(c);
    let mut before = 0;
    for &(first, n) in &letters::RUNS {
        if let Some(i) = c.checked_sub(u32::from(first)).filter(|i| *i < u32::from(n)) {
            return Some(before + i as usize);
        }
        before += usize::from(n);
    }
    None
}

/// The drawing that stands for `c`.
fn drawing(c: char) -> Option<usize> {
    let key = match u32::from(c) {
        n @ 0x1F000..=0x1FFFF => n - 0x1F000,
        n @ 0x2000..=0xFFFF => n,
        _ => return None,
    };
    let mut at = 0;
    for &(step, drawing) in &emoji::KEYS {
        at += u32::from(step);
        if at >= key {
            return (at == key && drawing != 255).then_some(usize::from(drawing));
        }
    }
    None
}

/// The picture of `c` beside a font of `size`, without rows when there is none.
pub fn font_picture(c: char, size: Size) -> Picture {
    let mut p = Picture::none(cells(c) as u8);
    if let Some(i) = letter(c) {
        p.rows = if size == Size::Large10x20 { letters::LARGE.rows(i) } else { letters::SMALL.rows(i) };
    } else if let Some(i) = drawing(c) {
        p.rows = emoji::EMOJI.rows(i);
        if size == Size::Small8x13 {
            p.rows = shrink(&p.rows);
        }
    }
    p
}

/// A drawing of 20x20 as 13x13 in the middle of the two cells of 8x13. A dot is on when enough of what lies under it is.
fn shrink(from: &[u32; ROWS]) -> [u32; ROWS] {
    const TO: usize = 13;
    let mut out = [0; ROWS];
    // in 260ths of the side: a dot of the drawing is 13 of them, one of the small picture 20
    let overlap = |small: usize, large: usize| {
        let (a, b) = (small * 20, large * TO);
        (a + 20).min(b + TO).saturating_sub(a.max(b))
    };
    for (y, row) in out.iter_mut().enumerate().take(TO) {
        for x in 0..TO {
            let mut on = 0;
            for (v, large) in from.iter().enumerate().take(((y + 1) * 20).div_ceil(TO)).skip(y * 20 / TO) {
                for u in x * 20 / TO..((x + 1) * 20).div_ceil(TO) {
                    on += (large >> u & 1) as usize * overlap(x, u) * overlap(y, v);
                }
            }
            *row |= u32::from(on * 100 >= 20 * 20 * 44) << (x + 1);
        }
    }
    out
}

/// `glyphs::Source` from the tables: what the service itself draws with, and the tests on a computer.
pub fn font_source(rest: &str, size: Size) -> Option<Picture> {
    rest.chars().next().map(|c| font_picture(c, size))
}

#[cfg(test)]
mod tests;
