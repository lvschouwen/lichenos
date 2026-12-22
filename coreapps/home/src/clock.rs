//! The clock screensaver's face (#948): a poster of the time in block digits with a hard shadow in two family hues, the
//! date under it and the unread count on a coral tag. It is read at the dim backlight, so everything that matters is ink
//! on the sheet and large. Drawn straight onto the surface; only the parts that changed are drawn again.
use crate::home::Line;
use crate::platform::ClockFace;
use core::fmt::Write;
use lichen_ui::{palette, Palette, Rect, Rgb565, Surface, TextSize};

/// One cell of a digit; a digit is 3 by 5 cells.
const CELL: i32 = 44;
const SHADOW: i32 = 10;
/// Left edges of the four digits, and the colon's, from the left edge of the whole time.
const DIGIT_X: [i32; 4] = [0, 3 * CELL + 16, 6 * CELL + 16 + 88, 9 * CELL + 32 + 88];
const TIME_W: i32 = 12 * CELL + 32 + 88;
const TIME_Y: i32 = 180;
const DATE_Y: i32 = TIME_Y + 5 * CELL + 50;
const TAG_Y: i32 = DATE_Y + 90;

/// The digits, rows top down, three bits a row (the leftmost cell is the high bit).
const DIGITS: [u16; 10] = [
    0b111_101_101_101_111,
    0b010_110_010_010_111,
    0b111_001_111_100_111,
    0b111_001_111_001_111,
    0b101_101_111_001_001,
    0b111_100_111_001_111,
    0b111_100_111_101_111,
    0b111_001_001_001_001,
    0b111_101_111_101_111,
    0b111_101_111_001_111,
];
/// Two cells in one column, in the second and fourth row.
const COLON: u16 = 0b000_100_000_100_000;
const MONTHS: &str = "JANFEBMARAPRMAYJUNJULAUGSEPOCTNOVDEC";

/// What the face says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scene {
    /// None while the clock was never set.
    pub time: Option<ClockFace>,
    pub unread: u16,
}

/// Draws `now` when it is not what the surface holds (`was`; None: something else) and returns what changed: the whole
/// sheet, which happens once a minute.
pub fn draw(s: &mut Surface, was: Option<&Scene>, now: &Scene) -> Option<Rect> {
    if was == Some(now) {
        return None;
    }
    let p = palette();
    backdrop(s, p);
    match now.time {
        Some(t) => face(s, p, &t),
        None => unset(s, p),
    }
    tag(s, p, now.unread);
    Some(s.bounds())
}

/// The sheet, the three hues as a stripe across the top, and the way out (ui-standard R6).
fn backdrop(s: &mut Surface, p: &Palette) {
    let b = s.bounds();
    fill(s, b, p.bg);
    for (i, hue) in [p.coral, p.sun, p.sky].into_iter().enumerate() {
        fill(s, Rect::new(i as i32 * b.w / 3, 36, b.w / 3, 24), hue);
    }
    centred(s, "Lichen OS", 90, TextSize::Heading, p.ink);
    centred(s, "Press a key to go back.", b.h - 56, TextSize::Body, p.dim);
}

// `fill` and `centred` are called from many places and the speed-tuned build inlines them into each: once is enough
#[inline(never)]
fn fill(s: &mut Surface, r: Rect, c: Rgb565) {
    s.fill_rect(r, c);
}

#[inline(never)]
fn centred(s: &mut Surface, text: &str, y: i32, size: TextSize, c: Rgb565) {
    let x = (s.bounds().w - Surface::text_width(text, size)) / 2;
    s.text(x, y, text, size, c);
}

/// The cells of `bits` (laid out as a digit's) at `x`: every shadow before any ink, so a cell never wears its
/// neighbour's (the gap between two marks is wider than the shadow).
fn glyph(s: &mut Surface, x: i32, bits: u16, shadow: Rgb565, ink: Rgb565) {
    for (off, c) in [(SHADOW, shadow), (0, ink)] {
        for cell in (0..15).filter(|cell| bits & (1 << (14 - cell)) != 0) {
            fill(s, Rect::new(x + (cell % 3) * CELL + off, TIME_Y + (cell / 3) * CELL + off, CELL, CELL), c);
        }
    }
}

/// HH:MM and the date: hours over sun, minutes over sky, a coral colon.
fn face(s: &mut Surface, p: &Palette, t: &ClockFace) {
    let left = (s.bounds().w - TIME_W) / 2;
    for (i, d) in [t.hour / 10, t.hour % 10, t.minute / 10, t.minute % 10].into_iter().enumerate() {
        let shadow = if i < 2 { p.sun } else { p.sky };
        glyph(s, left + DIGIT_X[i], DIGITS[d as usize % 10], shadow, p.ink);
    }
    glyph(s, left + 6 * CELL + 16 + 22, COLON, p.ink, p.coral);
    centred(s, date(t).as_str(), DATE_Y, TextSize::Heading, p.ink);
}

/// "22 DEC 2026".
pub fn date(t: &ClockFace) -> Line {
    let month = t.month.saturating_sub(1) as usize * 3;
    let mut l = Line::new();
    let _ = write!(l, "{} {} {}", t.day, MONTHS.get(month..month + 3).unwrap_or("?"), t.year);
    l
}

/// An unset clock says so, and never shows anything that looks like a time (#764).
fn unset(s: &mut Surface, p: &Palette) {
    centred(s, "Clock not set", TIME_Y + 60, TextSize::Card, p.ink);
    centred(s, "Set it in Settings, or join Wi-Fi.", TIME_Y + 160, TextSize::Body, p.dim);
}

/// The unread count, when there is one.
fn tag(s: &mut Surface, p: &Palette, unread: u16) {
    if unread == 0 {
        return;
    }
    let mut l = Line::new();
    let _ = write!(l, "{unread} unread");
    let w = Surface::text_width(l.as_str(), TextSize::Heading) + 48;
    let r = Rect::new((s.bounds().w - w) / 2, TAG_Y, w, 60);
    fill(s, Rect::new(r.x + 6, r.y + 6, r.w, r.h), p.ink);
    fill(s, r, p.coral);
    s.text(r.x + 24, r.y + 10, l.as_str(), TextSize::Heading, p.on_hue);
}
