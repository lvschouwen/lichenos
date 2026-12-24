//! Pictures of characters (#884): op GLYPHS of the gfx service, which has the letters beyond ASCII, the symbols and the
//! emoji once for every app. An app asks for the characters it is about to draw and keeps the pictures (SDK `glyphs`).
//! No capability: it is a font.
//!
//! - The request names a size and up to `ASK_MAX` characters. ASCII is refused (EINVAL): an app has those itself.
//! - The answer has the pictures in the order asked, as many as fit one message and at least one; the app asks again for
//!   the rest. A picture without rows says that there is none for this character: the app draws an empty box of its width.
use super::{gfx, id, payload};
use crate::msg::{Kind, PAYLOAD_MAX};
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

/// The gfx service's op (`svc::gfx::op`; 9 to 14 are the notices').
pub const OP: u16 = 15;
/// Characters in one request.
pub const ASK_MAX: usize = 16;
/// Rows of the largest picture.
pub const ROWS: usize = 20;
/// The bytes pictures have in one answer.
pub const BODY_MAX: usize = PAYLOAD_MAX - 1;

wire_enum! {
    /// The font a picture stands beside: the size of one cell.
    pub enum Size {
        Large10x20 = 1,
        Small8x13 = 2,
    }
}

impl Size {
    /// Width and height of one cell in dots.
    pub const fn cell(self) -> (u32, u32) {
        match self {
            Size::Large10x20 => (10, 20),
            Size::Small8x13 => (8, 13),
        }
    }
}

/// One character: how many cells it takes (0: an accent, drawn over the character before it) and its rows from the top, bit
/// `x` the dot at column `x`. Without a dot in any row there is no picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Picture {
    pub cells: u8,
    pub rows: [u32; ROWS],
}

impl Picture {
    /// "There is no picture", for a character of `cells`.
    pub const fn none(cells: u8) -> Self {
        Picture { cells, rows: [0; ROWS] }
    }
    pub fn is_none(&self) -> bool {
        self.rows.iter().all(|r| *r == 0)
    }
}

/// Bytes of a row on the wire.
const fn row_bytes(cells: u8) -> usize {
    if cells > 1 {
        3
    } else {
        2
    }
}

/// Wire: size u8, n u8 (1..=`ASK_MAX`), n characters as u32. What follows the last one in `chars` is NUL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    size: Size,
    n: u8,
    chars: [char; ASK_MAX],
}

impl Ask {
    pub const fn new(size: Size) -> Self {
        Ask { size, n: 0, chars: ['\0'; ASK_MAX] }
    }
    /// Asks for `c` too; false when it is ASCII, asked for already or one too many.
    pub fn add(&mut self, c: char) -> bool {
        if c.is_ascii() || self.chars().contains(&c) {
            return false;
        }
        let Some(at) = self.chars.get_mut(usize::from(self.n)) else { return false };
        *at = c;
        self.n += 1;
        true
    }
    pub fn size(&self) -> Size {
        self.size
    }
    pub fn chars(&self) -> &[char] {
        self.chars.get(..usize::from(self.n)).unwrap_or(&[])
    }
    #[inline(always)]
    fn op_of(&self) -> u16 {
        OP
    }
    #[inline(always)]
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        if self.n == 0 {
            return Err(WireError::BadValue);
        }
        self.size.put(w)?;
        w.u8(self.n)?;
        self.chars().iter().try_for_each(|c| w.u32(u32::from(*c)))
    }
    fn get_body(op: u16, r: &mut Reader) -> WireResult<Self> {
        if op != OP {
            return Err(WireError::UnknownOp);
        }
        let mut ask = Ask::new(Size::get(r)?);
        let n = r.u8()?;
        if !(1..=ASK_MAX).contains(&usize::from(n)) {
            return Err(WireError::BadValue);
        }
        for _ in 0..n {
            // a character twice, an ASCII one or a number that is none: not something an app needs
            if !char::from_u32(r.u32()?).is_some_and(|c| ask.add(c)) {
                return Err(WireError::BadValue);
            }
        }
        Ok(ask)
    }
}
payload!(Ask, id::GFX, gfx::VERSION_MIN, gfx::VERSION, Kind::Request);

/// Wire: n u8 (1..=`ASK_MAX`), then n pictures: cells u8 (0..=2), first row u8, rows u8, and each row in 2 bytes (3 for a
/// picture of two cells), the lowest first. The first row and the rows lie within `ROWS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pictures<'a> {
    n: u8,
    body: &'a [u8],
}

fn get_picture(r: &mut Reader) -> WireResult<Picture> {
    let (cells, top, n) = (r.u8()?, usize::from(r.u8()?), usize::from(r.u8()?));
    let mut p = Picture::none(cells);
    let rows = p.rows.get_mut(top..top + n).filter(|_| cells <= 2).ok_or(WireError::BadValue)?;
    for row in rows {
        for (i, b) in r.raw(row_bytes(cells))?.iter().enumerate() {
            *row |= u32::from(*b) << (8 * i);
        }
    }
    Ok(p)
}

impl<'a> Pictures<'a> {
    pub fn iter(&self) -> impl Iterator<Item = Picture> + 'a {
        let mut r = Reader::new(self.body);
        // the body was read once before (`get_body`) or written by `Pack`
        (0..self.n).map_while(move |_| get_picture(&mut r).ok())
    }
    fn op_of(&self) -> u16 {
        OP
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        if self.n == 0 {
            return Err(WireError::BadValue);
        }
        w.u8(self.n)?;
        w.raw(self.body)
    }
    #[inline(always)]
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        if op != OP {
            return Err(WireError::UnknownOp);
        }
        let n = r.u8()?;
        if !(1..=ASK_MAX).contains(&usize::from(n)) {
            return Err(WireError::BadValue);
        }
        let body = r.raw(r.remaining())?;
        let mut all = Reader::new(body);
        for _ in 0..n {
            get_picture(&mut all)?;
        }
        all.finish()?;
        Ok(Pictures { n, body })
    }
}
payload!(Pictures<'a>, id::GFX, gfx::VERSION_MIN, gfx::VERSION, Kind::Reply);

/// What the service puts an answer together in.
pub struct Pack {
    n: u8,
    len: usize,
    buf: [u8; BODY_MAX],
}

impl Default for Pack {
    fn default() -> Self {
        Self::new()
    }
}

impl Pack {
    pub const fn new() -> Self {
        Pack { n: 0, len: 0, buf: [0; BODY_MAX] }
    }
    /// Adds a picture; false, and nothing added, when it does not fit any more.
    pub fn push(&mut self, p: &Picture) -> bool {
        let top = p.rows.iter().position(|r| *r != 0).unwrap_or(0);
        let end = p.rows.iter().rposition(|r| *r != 0).map_or(0, |i| i + 1);
        let mut w = Writer::new(self.buf.get_mut(self.len..).unwrap_or(&mut []));
        let mut put = || {
            [p.cells, top as u8, (end - top) as u8].iter().try_for_each(|b| w.u8(*b))?;
            p.rows[top..end].iter().try_for_each(|r| w.raw(&r.to_le_bytes()[..row_bytes(p.cells)]))
        };
        if usize::from(self.n) == ASK_MAX || put().is_err() {
            return false;
        }
        self.len += w.len();
        self.n += 1;
        true
    }
    pub fn pictures(&self) -> Pictures<'_> {
        Pictures { n: self.n, body: self.buf.get(..self.len).unwrap_or(&[]) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{encode, MSG_MAX};
    use crate::testkit::check_payload;
    use std::vec::Vec;

    fn ask(size: Size, s: &str) -> Ask {
        let mut a = Ask::new(size);
        s.chars().for_each(|c| {
            a.add(c);
        });
        a
    }

    fn picture(cells: u8, top: usize, n: usize) -> Picture {
        let mut p = Picture::none(cells);
        for (i, r) in p.rows[top..top + n].iter_mut().enumerate() {
            *r = 1 + i as u32 * if cells > 1 { 0x3501 } else { 0x35 };
        }
        p
    }

    #[test]
    fn fuzz_requests() {
        let full = ask(Size::Large10x20, "\u{e9}\u{fc}\u{142}\u{439}\u{1F600}\u{20ac}\u{e0}\u{e1}\u{e2}\u{e3}\u{e4}\u{e5}\u{e6}\u{e7}\u{e8}\u{ea}\u{eb}");
        assert_eq!(full.chars().len(), ASK_MAX, "the one too many is left out");
        let ops = check_payload!(Ask, &[ask(Size::Small8x13, "\u{e9}"), full]);
        assert!(ops[OP as usize]);
    }

    #[test]
    fn fuzz_replies() {
        let packs: Vec<Pack> =
            [&[picture(1, 4, 12)][..], &[picture(0, 0, 3), Picture::none(2), picture(2, 0, 20), picture(1, 19, 1)]]
                .iter()
                .map(|ps| {
                    let mut k = Pack::new();
                    assert!(ps.iter().all(|p| k.push(p)));
                    assert!(k.pictures().iter().eq(ps.iter().copied()));
                    k
                })
                .collect();
        let ops = check_payload!(Pictures, &[packs[0].pictures(), packs[1].pictures()]);
        assert!(ops[OP as usize]);
    }

    #[test]
    fn a_request_of_nothing_of_ascii_or_twice_the_same_is_refused() {
        let mut buf = [0u8; MSG_MAX];
        assert_eq!(encode(&Ask::new(Size::Large10x20), 1, &mut buf), Err(WireError::BadValue));
        let body = |size: u8, n: u8, cs: &[u32]| {
            let mut b = std::vec![size, n];
            cs.iter().for_each(|c| b.extend(c.to_le_bytes()));
            Ask::get_body(OP, &mut Reader::new(&b)).err()
        };
        assert_eq!(body(1, 1, &[0xe9]), None);
        for (size, n, cs) in [
            (1, 0, &[][..]),
            (0, 1, &[0xe9]),
            (3, 1, &[0xe9]),
            (1, 17, &[0xe9; 17]),
            (1, 1, &[0x41]),
            (1, 1, &[0xD800]),
            (1, 1, &[0x11_0000]),
            (1, 2, &[0xe9, 0xe9]),
        ] {
            assert_eq!(body(size, n, cs), Some(WireError::BadValue), "{size} {n} {cs:x?}");
        }
        assert_eq!(body(1, 2, &[0xe9]), Some(WireError::Short));
        assert_eq!(Ask::get_body(OP + 1, &mut Reader::new(&[])), Err(WireError::UnknownOp));
    }

    #[test]
    fn a_picture_that_leaves_its_box_is_refused() {
        let get = |b: &[u8]| Pictures::get_body(OP, &mut Reader::new(b)).map(|_| ());
        assert_eq!(get(&[1, 1, 19, 1, 5, 0]), Ok(()));
        assert_eq!(get(&[1, 1, 19, 2, 5, 0, 5, 0]), Err(WireError::BadValue), "a row too many");
        assert_eq!(get(&[1, 1, 255, 255]), Err(WireError::BadValue));
        assert_eq!(get(&[1, 3, 0, 0]), Err(WireError::BadValue), "three cells");
        assert_eq!(get(&[1, 2, 0, 1, 5, 0]), Err(WireError::Short));
        assert_eq!(get(&[0]), Err(WireError::BadValue));
        assert_eq!(get(&[1, 1, 0, 0, 0]), Err(WireError::Trailing));
    }

    #[test]
    fn an_answer_takes_what_fits_and_always_one() {
        let mut k = Pack::new();
        let n = (0..ASK_MAX).take_while(|_| k.push(&picture(2, 0, ROWS))).count();
        assert_eq!(n, BODY_MAX / 63);
        let mut buf = [0u8; MSG_MAX];
        assert!(encode(&k.pictures(), 1, &mut buf).is_ok());
        assert_eq!(k.pictures().iter().count(), n);
    }
}
