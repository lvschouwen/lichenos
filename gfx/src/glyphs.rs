//! Characters that are not ASCII (#884): how wide each is (`cells`, the one rule for everything that measures, cuts, wraps or
//! centres text), and where its picture comes from. The blitters draw ASCII from their own font and never come here. For
//! the others they ask the source the program gave (`set_glyphs`: an app the SDK's cache, the display service its tables).
//! Without one, or without a picture, a character is an empty box of its width.
use core::sync::atomic::{AtomicPtr, Ordering};
use embedded_graphics::mono_font::MonoFont;
use lichen_abi::svc::glyphs::{Picture, Size};
use lichen_abi::words::{glyph, Glyph};

/// The rows of a character as the blitters draw them: bit `x` of a row is column `x`.
pub(crate) type Rows = [u32; 32];

/// The picture of the first character of a text, for a font of this size. The rest of the text says what is drawn next, so a
/// source that has to fetch can fetch those too. It is only asked for characters that are not ASCII.
pub type Source = fn(&str, Size) -> Option<Picture>;

static SOURCE: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Where this program's pictures come from.
pub fn set_glyphs(source: Source) {
    SOURCE.store(source as *mut (), Ordering::Release);
}

fn source() -> Option<Source> {
    let p = SOURCE.load(Ordering::Acquire);
    // SAFETY: a pointer that is not null was made from a `Source` in `set_glyphs`, the only place that stores one, and a
    // function lives as long as the program.
    (!p.is_null()).then(|| unsafe { core::mem::transmute::<*mut (), Source>(p) })
}

/// Characters of the first plane two cells wide: the wide ones of East Asian scripts, the emoji that are wide by nature and
/// the older symbols that are drawn as emoji here (a sun, a phone, a heart).
const WIDE: [(u16, u16); 77] = [
    (0x1100, 0x115E),
    (0x231A, 0x231B),
    (0x2328, 0x232A),
    (0x23E9, 0x23F3),
    (0x23F8, 0x23FA),
    (0x25FD, 0x25FE),
    (0x2600, 0x2604),
    (0x260E, 0x260E),
    (0x2614, 0x2615),
    (0x2618, 0x2618),
    (0x261D, 0x261D),
    (0x2620, 0x2620),
    (0x2622, 0x2623),
    (0x262E, 0x262F),
    (0x2638, 0x263A),
    (0x263D, 0x263E),
    (0x2648, 0x2653),
    (0x2668, 0x2668),
    (0x267B, 0x267B),
    (0x267F, 0x267F),
    (0x2692, 0x2697),
    (0x2699, 0x2699),
    (0x269B, 0x269C),
    (0x26A0, 0x26A1),
    (0x26AA, 0x26AB),
    (0x26B0, 0x26B1),
    (0x26BD, 0x26BE),
    (0x26C4, 0x26C5),
    (0x26C8, 0x26C8),
    (0x26CE, 0x26CF),
    (0x26D1, 0x26D1),
    (0x26D3, 0x26D4),
    (0x26E9, 0x26EA),
    (0x26F0, 0x26F5),
    (0x26F7, 0x26FA),
    (0x26FD, 0x26FD),
    (0x2702, 0x2702),
    (0x2705, 0x2705),
    (0x2708, 0x270D),
    (0x270F, 0x270F),
    (0x2712, 0x2712),
    (0x2714, 0x2714),
    (0x2716, 0x2716),
    (0x271D, 0x271D),
    (0x2721, 0x2721),
    (0x2728, 0x2728),
    (0x2733, 0x2734),
    (0x2744, 0x2744),
    (0x2747, 0x2747),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2763, 0x2764),
    (0x2795, 0x2797),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x2E80, 0x2E99),
    (0x2E9B, 0x2EF3),
    (0x2F00, 0x2FD5),
    (0x2FF0, 0x2FFF),
    (0x3001, 0x303E),
    (0x3041, 0x3096),
    (0x3099, 0x30FF),
    (0x3105, 0x3163),
    (0x3165, 0x31E3),
    (0x31EF, 0xA4CF),
    (0xA960, 0xA97C),
    (0xAC00, 0xD7A3),
    (0xF900, 0xFAFF),
    (0xFE10, 0xFE19),
    (0xFE30, 0xFE6B),
    (0xFF01, 0xFF60),
    (0xFFE0, 0xFFE6),
];

/// An accent that is a character of its own, drawn over the character before it.
fn is_accent(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36F}' | '\u{483}'..='\u{489}' | '\u{1AB0}'..='\u{1AFF}' | '\u{1DC0}'..='\u{1DFF}'
        | '\u{20D0}'..='\u{20FF}' | '\u{FE20}'..='\u{FE2F}')
}

/// The letter of a flag's half (two of them name a country).
fn flag_letter(c: char) -> Option<char> {
    let i = u32::from(c).checked_sub(0x1F1E6).filter(|i| *i < 26)?;
    char::from_u32(u32::from('A') + i)
}

/// The cells `c` takes on a line: 0 for what shows nothing itself (joiners, variation selectors, skin tones) and for accents
/// that are characters of their own, 2 for emoji and what is wide by nature, else 1.
pub fn cells(c: char) -> usize {
    // everything below is ASCII, Latin, or a blank
    if c < '\u{300}' {
        return usize::from(c != '\u{AD}');
    }
    match c {
        _ if is_accent(c) || glyph(c) == Glyph::Invisible => 0,
        '\u{1F3FB}'..='\u{1F3FF}' => 0,
        '\u{1F1E6}'..='\u{1F1FF}' => 1,
        '\u{16FE0}'..='\u{18DFF}'
        | '\u{1B000}'..='\u{1B2FF}'
        | '\u{1F000}'..='\u{1FAFF}'
        | '\u{20000}'..='\u{3FFFD}' => 2,
        _ => {
            let n = u32::from(c);
            1 + usize::from(WIDE.iter().any(|&(a, b)| (u32::from(a)..=u32::from(b)).contains(&n)))
        }
    }
}

/// The cells of a text on one line.
pub fn text_cells(s: &str) -> usize {
    s.chars().map(cells).sum()
}

/// How many bytes of `s` fit in `cols` cells, whole characters with the accents that belong to them.
pub fn fit_cells(s: &str, cols: usize) -> usize {
    let mut at = 0;
    for (i, c) in s.char_indices() {
        at += cells(c);
        if at > cols {
            return i;
        }
    }
    s.len()
}

fn size_of(font: &MonoFont) -> Option<Size> {
    let cell = (font.character_size.width, font.character_size.height);
    [Size::Large10x20, Size::Small8x13].into_iter().find(|s| s.cell() == cell)
}

/// The rows of the character `rest` starts with, which is not ASCII and takes `cells`; `letter` decodes an ASCII character of
/// the font. False: it shows nothing.
pub(crate) fn rows_of(
    rest: &str,
    cells: usize,
    font: &MonoFont,
    rows: &mut Rows,
    letter: impl FnOnce(char, &mut Rows),
) -> bool {
    *rows = [0; 32];
    let Some(c) = rest.chars().next() else { return false };
    if (cells == 0 && !is_accent(c)) || glyph(c) == Glyph::Blank {
        return false;
    }
    let (cw, ch) = (font.character_size.width, font.character_size.height);
    let width = (cells.max(1) as u32 * cw).min(32);
    if let Some(l) = flag_letter(c) {
        letter(l, rows);
        flag(rows, width, ch);
        return true;
    }
    let found = size_of(font).and_then(|size| source()?(rest, size)).filter(|p| !p.is_none());
    match found {
        // whatever a source says, a picture stays in its cells
        Some(p) => rows.iter_mut().zip(p.rows).for_each(|(r, v)| *r = v & (u32::MAX >> (32 - width))),
        None if cells == 0 => return false,
        None => empty_box(rows, width, ch),
    }
    true
}

/// A letter of a flag: cut out of a bar, so the two of a flag stand as one plate.
fn flag(rows: &mut Rows, width: u32, height: u32) {
    let first = rows.iter().position(|r| *r != 0).unwrap_or(0);
    let last = rows.iter().rposition(|r| *r != 0).unwrap_or(0);
    let on = first.saturating_sub(2)..(last + 3).min(height as usize);
    if let Some(plate) = rows.get_mut(on) {
        plate.iter_mut().for_each(|r| *r = !*r & (u32::MAX >> (32 - width)));
    }
}

/// From the top of a capital to the line it stands on, a dot free at each side.
fn empty_box(rows: &mut Rows, width: u32, height: u32) {
    let (top, bottom) = (height as usize * 3 / 20, height as usize * 4 / 5);
    let line = (u32::MAX >> (32 - width)) & !1 & !(1 << (width - 1));
    let sides = 1 << 1 | 1 << width.saturating_sub(2);
    for (y, r) in rows.iter_mut().enumerate().take(bottom).skip(top) {
        *r = if y == top || y + 1 == bottom { line } else { sides & line };
    }
}

/// Put an accent over a character whose first row is `top`: the font has it as high as a capital needs it, so over a small
/// letter it goes down until one row is free between them. One that belongs below or through the letter stays. Returns the
/// first row of the two together.
pub(crate) fn lower_accent(rows: &mut Rows, top: usize, height: usize) -> usize {
    let Some(last) = rows.iter().rposition(|r| *r != 0) else { return top };
    if last < height / 2 {
        let by = top.saturating_sub(last + 2);
        rows.copy_within(0..32 - by, by);
        rows[..by].fill(0);
    }
    rows.iter().position(|r| *r != 0).unwrap_or(top).min(top)
}

#[cfg(test)]
mod tests;
