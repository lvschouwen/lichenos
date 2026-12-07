//! Icons: an RGB565 picture with an optional transparency mask, blitted onto a `Surface`.

/// Which pixels of a sprite show.
#[derive(Clone, Copy, Debug)]
pub enum Mask<'a> {
    /// Every pixel.
    None,
    /// One bit per pixel, rows padded to whole bytes, most significant bit first; 1 = shown.
    Bits(&'a [u8]),
    /// One alpha byte per pixel: 0 hidden, 255 opaque, between blends with what is there.
    Alpha(&'a [u8]),
}

/// A `w` x `h` picture; build it with `new`, which checks the lengths so a blit never reads out of range.
#[derive(Clone, Copy, Debug)]
pub struct Sprite<'a> {
    w: u32,
    h: u32,
    pix: &'a [u16],
    mask: Mask<'a>,
}

impl<'a> Sprite<'a> {
    /// None when `pix` or the mask is not exactly the size `w` x `h` needs, or a side is 0 or over 4096.
    pub fn new(w: u32, h: u32, pix: &'a [u16], mask: Mask<'a>) -> Option<Self> {
        if w == 0 || h == 0 || w > 4096 || h > 4096 {
            return None;
        }
        let n = (w * h) as usize;
        let mask_ok = match mask {
            Mask::None => true,
            Mask::Bits(b) => b.len() == w.div_ceil(8) as usize * h as usize,
            Mask::Alpha(a) => a.len() == n,
        };
        (pix.len() == n && mask_ok).then_some(Sprite { w, h, pix, mask })
    }

    pub const fn width(&self) -> i32 {
        self.w as i32
    }

    pub const fn height(&self) -> i32 {
        self.h as i32
    }

    /// Sprite row `y`, whole.
    pub(crate) fn row(&self, y: usize) -> &[u16] {
        &self.pix[y * self.w as usize..(y + 1) * self.w as usize]
    }

    /// How much of pixel `(x, y)` shows, 0 to 255.
    pub(crate) fn alpha(&self, x: usize, y: usize) -> u8 {
        match self.mask {
            Mask::None => 255,
            Mask::Bits(b) => {
                let byte = b[y * (self.w as usize).div_ceil(8) + x / 8];
                if byte >> (7 - x % 8) & 1 != 0 {
                    255
                } else {
                    0
                }
            }
            Mask::Alpha(a) => a[y * self.w as usize + x],
        }
    }

    pub(crate) const fn is_opaque(&self) -> bool {
        matches!(self.mask, Mask::None)
    }
}

/// `s` over `d` at `a` of 255, per RGB565 channel, rounded.
pub(crate) fn blend(s: u16, d: u16, a: u8) -> u16 {
    let (a, ia) = (a as u32, 255 - a as u32);
    let ch = |shift: u32, mask: u32| {
        let (sv, dv) = ((s as u32 >> shift) & mask, (d as u32 >> shift) & mask);
        ((sv * a + dv * ia + 127) / 255) << shift
    };
    (ch(11, 31) | ch(5, 63) | ch(0, 31)) as u16
}
