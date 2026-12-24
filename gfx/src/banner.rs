//! The banner (#953): a notice as a card at the top of the screen, drawn by the compositor over the surfaces in the back
//! buffer. It is no surface: it takes no slot, no memory of a client's and no focus, and what it covered is composed again
//! from the surfaces when it goes. The poster-wall look: a coloured tab with the app's initial, the app small above the
//! title, the text in up to two lines, and a rim of the sheet's colour so the card stands off whatever is under it.
use crate::compose::Rect;
use crate::frame::{HEIGHT, WIDTH};
use crate::glyphs::text_cells;
use crate::notices::Card;
use crate::palette::{Palette, DARK, LIGHT};
use crate::upright::{blit_text_panel, Clip};
use crate::words::two_lines;
use embedded_graphics::{mono_font::ascii::FONT_10X20, pixelcolor::raw::RawU16, pixelcolor::Rgb565, prelude::*};

/// From the screen's edge to the rim.
const EDGE: i32 = 12;
const RIM: i32 = 4;
const BORDER: i32 = 2;
const TAB: i32 = 72;
const PAD: i32 = 14;
const LINE: i32 = 20;
/// One character of the font, unscaled.
const CHAR: i32 = 10;
const TEXT_X: i32 = EDGE + RIM + BORDER + TAB + BORDER + PAD;
const TEXT_W: i32 = WIDTH as i32 - EDGE - RIM - BORDER - PAD - TEXT_X;
/// Cells of body text on a line.
pub const COLS: usize = (TEXT_W / CHAR) as usize;

/// The lines of a card: `(small line, title, first line of the text, second line)`.
fn lines(c: &Card) -> (&str, &str, &str, &str) {
    if c.title.as_str().is_empty() {
        return ("New notice", c.app.as_str(), "", "");
    }
    let (one, two) = two_lines(c.text.as_str(), COLS);
    (c.app.as_str(), c.title.as_str(), one, two)
}

/// The title large where it fits on one line, else at body size: a name is never cut (ui-standard R2).
fn title_scale(title: &str) -> i32 {
    if text_cells(title) * 2 <= COLS {
        2
    } else {
        1
    }
}

/// What the banner of `c` covers, rim included.
pub fn rect(c: &Card) -> Rect {
    let (_, title, one, two) = lines(c);
    let text = [one, two].iter().filter(|l| !l.is_empty()).count() as i32;
    let inner = PAD + LINE + 4 + LINE * title_scale(title) + if text > 0 { 6 + text * (LINE + 2) } else { 0 } + PAD - 2;
    Rect::new(EDGE, EDGE, WIDTH - 2 * EDGE as u32, (inner + 2 * (BORDER + RIM)) as u32)
}

/// The part of `px` a drawing may touch, a whole frame in panel order (`720 * 720` pixels).
struct Pen<'a> {
    px: &'a mut [u16],
    clip: Rect,
}

impl Pen<'_> {
    fn fill(&mut self, r: Rect, c: Rgb565) {
        let r = r.intersect(&self.clip);
        let raw = RawU16::from(c).into_inner();
        for x in r.x as usize..r.x as usize + r.w as usize {
            let at = (WIDTH as usize - 1 - x) * HEIGHT as usize + r.y as usize;
            if let Some(run) = self.px.get_mut(at..at + r.h as usize) {
                run.fill(raw);
            }
        }
    }
    /// The edge of `r`, `by` wide: the parts of a banner are painted beside each other, so a frame of an app under it pays
    /// for each pixel once.
    fn ring(&mut self, r: Rect, by: i32, c: Rgb565) {
        let (w, h, b) = (r.w as i32, r.h as i32, by as u32);
        self.fill(Rect::new(r.x, r.y, r.w, b), c);
        self.fill(Rect::new(r.x, r.y + h - by, r.w, b), c);
        self.fill(Rect::new(r.x, r.y + by, b, r.h.saturating_sub(2 * b)), c);
        self.fill(Rect::new(r.x + w - by, r.y + by, b, r.h.saturating_sub(2 * b)), c);
    }
    fn text(&mut self, x: i32, y: i32, s: &str, scale: i32, c: Rgb565) {
        let k = self.clip;
        let clip = Clip { x0: k.x, y0: k.y, x1: k.x + k.w as i32, y1: k.y + k.h as i32 };
        let size = (WIDTH as usize, HEIGHT as usize);
        // cleaned text has no line break, the one thing this declines
        let _ = blit_text_panel(self.px, size, clip, Point::new(x, y), s, &FONT_10X20, scale as u32, c, None);
    }
}

/// `r` made `by` smaller on every side.
fn inset(r: Rect, by: i32) -> Rect {
    Rect::new(r.x + by, r.y + by, r.w.saturating_sub(2 * by as u32), r.h.saturating_sub(2 * by as u32))
}

/// Draw the banner of `c` into a frame in panel order, only inside `clip` (which lies on the screen).
pub fn draw(px: &mut [u16], c: &Card, clip: Rect) {
    let p: &Palette = if c.light { &LIGHT } else { &DARK };
    let whole = rect(c);
    let clip = clip.intersect(&whole).intersect(&Rect::SCREEN);
    if clip.is_empty() {
        return;
    }
    let mut pen = Pen { px, clip };
    let card = inset(whole, RIM);
    let paper = inset(card, BORDER);
    pen.ring(whole, RIM, p.bg);
    pen.ring(card, BORDER, p.ink);
    pen.fill(Rect::new(paper.x, paper.y, TAB as u32, paper.h), p.sun);
    pen.fill(Rect::new(paper.x + TAB, paper.y, BORDER as u32, paper.h), p.ink);
    let side = TAB + BORDER;
    pen.fill(Rect::new(paper.x + side, paper.y, paper.w.saturating_sub(side as u32), paper.h), p.paper);
    let mut initial = [0u8; 4];
    let first = c.app.as_str().chars().find(char::is_ascii_alphanumeric).unwrap_or('!').to_ascii_uppercase();
    let (w, h) = (3 * CHAR, 3 * LINE);
    let tab = (paper.x + (TAB - w) / 2, paper.y + (paper.h as i32 - h) / 2);
    pen.text(tab.0, tab.1, first.encode_utf8(&mut initial), 3, p.on_hue);
    let (small, title, one, two) = lines(c);
    let scale = title_scale(title);
    let mut y = paper.y + PAD - 2;
    pen.text(TEXT_X, y, small, 1, p.dim);
    y += LINE + 4;
    pen.text(TEXT_X, y, title, scale, p.ink);
    y += LINE * scale + 6;
    pen.text(TEXT_X, y, one, 1, p.ink);
    pen.text(TEXT_X, y + LINE + 2, two, 1, p.ink);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::words::Words;
    use std::vec;
    use std::vec::Vec;

    const N: usize = 720;

    fn card(app: &str, title: &str, text: &str, light: bool) -> Card {
        Card { id: 1, light, app: Words::clean(app), title: Words::clean(title), text: Words::clean(text) }
    }

    fn px(buf: &[u16], x: usize, y: usize) -> u16 {
        buf[(N - 1 - x) * N + y]
    }

    /// `name.ppm` in the directory `LICHEN_GFX_DUMP` names, if it is set: the banner over a striped app, for a look.
    fn save(name: &str, buf: &[u16]) {
        let Ok(dir) = std::env::var("LICHEN_GFX_DUMP") else { return };
        let dir = std::path::Path::new(&dir);
        let mut out = b"P6\n720 720\n255\n".to_vec();
        for y in 0..N {
            for x in 0..N {
                let p = px(buf, x, y);
                let (r, g, b) = (p >> 11 & 31, p >> 5 & 63, p & 31);
                out.extend([(r << 3 | r >> 2) as u8, (g << 2 | g >> 4) as u8, (b << 3 | b >> 2) as u8]);
            }
        }
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), out).unwrap();
    }

    fn under() -> Vec<u16> {
        (0..N * N).map(|i| if (i / N / 24 + i % N / 24) % 2 == 0 { 0x3186 } else { 0x5ACB }).collect()
    }

    #[test]
    fn the_banner_stays_inside_its_box_and_its_box_on_the_screen() {
        let long = "wwwwwwwwwwwwwwwwwwwwwwwwwwwwwwww";
        let cases = [
            card("meshcore", "Town square", "Ada: tea at the tent", false),
            card("meshcore", "Town square", "Ada: tea at the tent", true),
            card("meshcore", "", "", false),
            card(long, long, &long.repeat(3), false),
            card("a", "\u{1F600}", "", true),
        ];
        for (i, c) in cases.iter().enumerate() {
            let r = rect(c);
            assert!(Rect::SCREEN.contains(&r) && r.h < 180, "{i}: {r:?}");
            let mut buf = under();
            draw(&mut buf, c, Rect::SCREEN);
            let was = under();
            let inside = |x: usize, y: usize| !r.intersect(&Rect::new(x as i32, y as i32, 1, 1)).is_empty();
            for x in 0..N {
                for y in 0..N {
                    assert!(inside(x, y) || px(&buf, x, y) == px(&was, x, y), "{i}: ({x}, {y})");
                }
            }
            save(&format!("banner-{i}.ppm"), &buf);
        }
    }

    #[test]
    fn a_clipped_draw_is_the_same_picture_in_pieces() {
        let c = card("meshcore", "Town square", "Ada: tea at the tent, and then a second line of it for sure", false);
        let mut whole = vec![0u16; N * N];
        draw(&mut whole, &c, Rect::SCREEN);
        let mut parts = vec![0u16; N * N];
        for (x, y, w, h) in [(0, 0, 200, 720), (200, 0, 520, 40), (200, 40, 137, 680), (337, 40, 383, 680)] {
            draw(&mut parts, &c, Rect::new(x, y, w, h));
        }
        assert!(whole == parts);
    }

    #[test]
    fn the_longest_text_fits_in_two_lines_and_a_long_name_goes_small() {
        let c = card("app", &"n".repeat(32), &"y".repeat(80), false);
        let (_, title, one, two) = lines(&c);
        assert_eq!((title_scale(title), one.len() + two.len()), (1, 80));
        assert_eq!(title_scale("Town square"), 2);
    }

    #[test]
    fn a_hidden_text_shows_only_the_apps_name() {
        assert_eq!(lines(&card("meshcore", "", "", false)), ("New notice", "meshcore", "", ""));
    }

    #[test]
    fn any_text_draws_inside_the_box_whatever_the_clip() {
        let mut r = crate::words::tests::Noise(0xD1B5_4A32_D192_ED03);
        let mut buf = vec![0x1234u16; N * N];
        for _ in 0..1500 {
            let c = card(&r.text(48), &r.text(64), &r.text(200), r.next(2) == 0);
            let b = rect(&c);
            assert!(Rect::SCREEN.contains(&b), "{c:?}");
            let clip =
                Rect::new(r.next(900) as i32 - 90, r.next(400) as i32 - 90, r.next(800) as u32, r.next(400) as u32);
            draw(&mut buf, &c, clip);
            // the rows and columns just outside every banner there can be
            assert!(
                (0..N).all(|i| px(&buf, EDGE as usize - 1, i) == 0x1234 && px(&buf, i, EDGE as usize - 1) == 0x1234)
            );
            assert!((0..N).all(|x| px(&buf, x, 180) == 0x1234 && px(&buf, N - EDGE as usize, x) == 0x1234));
        }
        // a buffer that is no frame is left alone
        draw(&mut [0; 100], &card("a", "b", "c", false), Rect::SCREEN);
    }
}
