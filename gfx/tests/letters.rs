//! Text that is not ASCII (#884) through the blitters: accents, emoji, the empty box, and any UTF-8 inside its box.
use embedded_graphics::{
    mono_font::ascii::{FONT_10X20, FONT_6X10, FONT_8X13},
    mono_font::MonoFont,
    pixelcolor::Rgb565,
    prelude::*,
};
use lichen_abi::svc::glyphs::{Picture, Size};
use lichen_gfx::*;

const W: usize = 200;
const H: usize = 60;
const INK: Rgb565 = Rgb565::WHITE;

/// The picture `s` makes at the top-left, one line of text per row.
fn show(s: &str, font: &MonoFont) -> Vec<String> {
    let mut px = vec![0u16; W * H];
    let clip = Clip { x0: 0, y0: 0, x1: W as i32, y1: H as i32 };
    blit_text_upright(&mut px, W, clip, Point::zero(), s, font, 1, INK, None).unwrap();
    let (w, h) = (text_width(s, font, 1) as usize, font.character_size.height as usize);
    assert!((0..W * H).all(|i| px[i] == 0 || (i % W < w && i / W < h)), "{s:?} leaves its box");
    (0..h).map(|y| (0..w).map(|x| if px[y * W + x] != 0 { '#' } else { '.' }).collect()).collect()
}

/// The tests of one file run side by side, so they all use the same source: the tables, but for one character the way an app
/// has it whose service does not answer.
fn source(rest: &str, size: Size) -> Option<Picture> {
    if rest.starts_with('\u{107}') {
        return None;
    }
    font_source(rest, size)
}

#[test]
fn an_accent_of_its_own_looks_like_the_letter_that_has_it() {
    set_glyphs(source);
    for font in [&FONT_10X20, &FONT_8X13] {
        for (two, one) in [("e\u{301}", "\u{e9}"), ("o\u{308}", "\u{f6}"), ("u\u{300}", "\u{f9}")] {
            // the font puts some of its own a dot to the side, so the columns may differ by that; the rows may not
            let (a, b) = (show(two, font), show(one, font));
            let shape = |r: &String| r.trim_matches('.').len();
            assert!(a.iter().zip(&b).all(|(a, b)| shape(a) == shape(b)), "{one}: {a:#?} {b:#?}");
        }
        // over a capital it lies above the letter, whose own rows stay
        let (plain, with) = (show("E", font), show("E\u{301}", font));
        assert!(with != plain && with.iter().zip(&plain).skip(5).all(|(a, b)| a == b));
        // nothing to stand on, and what shows nothing
        assert_eq!(show("\u{301}x", font), show("x", font));
        assert_eq!(show("x\u{200D}\u{FE0F}", font), show("x", font));
    }
}

#[test]
fn a_character_without_a_picture_is_a_box_and_never_a_question_mark() {
    set_glyphs(source);
    for font in [&FONT_10X20, &FONT_8X13, &FONT_6X10] {
        let (box1, box2) = (show("\u{107}", font), show("\u{4E2D}", font));
        for (b, cells) in [(&box1, 1), (&box2, 2)] {
            let w = font.character_size.width as usize * cells;
            assert_eq!(b[0].len(), w);
            let full = format!(".{}.", "#".repeat(w - 2));
            assert_eq!(b.iter().filter(|r| **r == full).count(), 2, "a line above and below");
            assert!(b.iter().all(|r| !r.starts_with('#') && !r.ends_with('#')), "it stands free of its neighbours");
        }
        assert_eq!(show("\u{a0}\u{2003}", font), show("  ", font), "a blank is a blank");
    }
    // a size nobody has pictures for: a letter is the box too
    assert!(show("\u{e9}", &FONT_6X10).iter().any(|r| r == ".####."));
}

#[test]
fn a_flag_is_its_two_letters_on_a_plate() {
    set_glyphs(source);
    let (flag, letters) = (show("\u{1F1F3}\u{1F1F1}", &FONT_10X20), show("NL", &FONT_10X20));
    for (f, l) in flag.iter().zip(&letters).filter(|(f, _)| f.contains('#')) {
        assert!(f.chars().zip(l.chars()).all(|(a, b)| a != b), "{f}\n{l}");
    }
    assert!(flag[3..16].iter().all(|r| r.contains('#')));
}

/// The slow path (any target, line breaks) draws the same, and the panel's order too.
#[test]
fn every_path_draws_the_same_picture() {
    set_glyphs(source);
    let clip = Clip { x0: 0, y0: 0, x1: 720, y1: 720 };
    for (font, scale) in [(&FONT_10X20, 1u32), (&FONT_10X20, 3), (&FONT_8X13, 2)] {
        for s in [
            "Z\u{fc}rich \u{1F680}",
            "e\u{301}x\u{1F1F3}\u{1F1F1}\u{4E2D}",
            "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}",
        ] {
            for bg in [None, Some(Rgb565::RED)] {
                let mut turned = vec![7u16; 720 * 720];
                let at = Point::new(30, 60);
                blit_text_panel(&mut turned, (720, 720), clip, at, s, font, scale, INK, bg).unwrap();
                let mut frame = vec![7u16; 720 * 720];
                draw_text(&mut Frame::new(&mut frame, 720).unwrap(), at, s, font, scale, INK, bg);
                assert!(turned == frame, "{s:?} at {scale}, {bg:?}");
            }
        }
    }
    let (mut two, mut lines) = (vec![0u16; 720 * 720], vec![0u16; 720 * 720]);
    draw_text(
        &mut Frame::new(&mut two, 720).unwrap(),
        Point::zero(),
        "\u{e9}a\r\nb\u{1F600}",
        &FONT_10X20,
        2,
        INK,
        None,
    );
    let mut f = Frame::new(&mut lines, 720).unwrap();
    draw_text(&mut f, Point::zero(), "\u{e9}a", &FONT_10X20, 2, INK, None);
    draw_text(&mut f, Point::new(0, 40), "b\u{1F600}", &FONT_10X20, 2, INK, None);
    assert!(two == lines);
}

/// Any UTF-8, at any place, scale and window: no write outside the window, none outside the text's own box, no panic.
#[test]
fn any_text_stays_in_its_box_and_its_window() {
    set_glyphs(source);
    let mut seed = 0xD1B5_4A32_D192_ED03u64;
    let mut next = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 20) as usize % n
    };
    let odd =
        ['\u{301}', '\u{1F600}', '\u{200D}', '\u{1F1E6}', '\u{4E2D}', '\u{e9}', '\u{10FFFF}', '\u{1F3FD}', 'x', ' '];
    for k in 0..6000 {
        let mut s = String::new();
        for _ in 0..next(14) {
            s.push(match next(3) {
                0 => char::from_u32(next(0x11_0000) as u32).unwrap_or('x'),
                _ => odd[next(odd.len())],
            });
        }
        let s = s.replace(['\n', '\r'], "");
        let font = [&FONT_10X20, &FONT_8X13, &FONT_6X10][next(3)];
        let scale = next(4) as u32;
        let (x, y) = (next(300) as i32 - 80, next(120) as i32 - 40);
        let (x0, y0) = (next(W) as i32, next(H) as i32);
        let clip =
            Clip { x0, y0, x1: x0 + next(W + 1 - x0 as usize) as i32, y1: y0 + next(H + 1 - y0 as usize) as i32 };
        let bg = [None, Some(Rgb565::BLUE)][next(2)];
        let (w, h) = (text_width(&s, font, scale) as i32, (font.character_size.height * scale) as i32);
        let mut px = vec![0x1234u16; W * H];
        let panel = k % 2 == 0;
        let n = if panel {
            blit_text_panel(&mut px, (W, H), clip, Point::new(x, y), &s, font, scale, INK, bg)
        } else {
            blit_text_upright(&mut px, W, clip, Point::new(x, y), &s, font, scale, INK, bg)
        };
        assert!(n.is_some());
        for py in 0..H as i32 {
            for px_x in 0..W as i32 {
                let i = if panel { (W - 1 - px_x as usize) * H + py as usize } else { py as usize * W + px_x as usize };
                let may = (clip.x0.max(x)..clip.x1.min(x + w)).contains(&px_x)
                    && (clip.y0.max(y)..clip.y1.min(y + h)).contains(&py);
                assert!(may || px[i] == 0x1234, "{s:?} at ({x}, {y}) x{scale} {clip:?}: ({px_x}, {py})");
            }
        }
    }
}
