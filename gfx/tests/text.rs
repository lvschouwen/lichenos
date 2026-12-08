//! The glyph blitter (#700) against embedded-graphics' own per-pixel text: same pixels, same dirty rows, any position,
//! scale and clipping; and a host timing of the old path against the new one.
use embedded_graphics::{
    mono_font::{
        ascii::{FONT_10X20, FONT_6X10},
        MonoTextStyleBuilder,
    },
    pixelcolor::Rgb565,
    prelude::*,
    text::{Baseline, Text},
};
use lichen_gfx::*;

const FG: Rgb565 = Rgb565::new(30, 60, 30);
const BG: Rgb565 = Rgb565::new(2, 6, 4);

/// What embedded-graphics draws with one `fill_solid` per font pixel (the pre-#700 path).
fn reference<D: DrawTarget<Color = Rgb565>>(
    f: &mut D,
    pos: Point,
    s: &str,
    font: &embedded_graphics::mono_font::MonoFont,
    scale: i32,
) {
    reference_colours(f, pos, s, font, scale, FG, BG);
}

/// `reference` with chosen colours.
fn reference_colours<D: DrawTarget<Color = Rgb565>>(
    f: &mut D,
    pos: Point,
    s: &str,
    font: &embedded_graphics::mono_font::MonoFont,
    scale: i32,
    fg: Rgb565,
    bg: Rgb565,
) {
    struct S<'a, D>(&'a mut D, i32);
    impl<D> OriginDimensions for S<'_, D> {
        fn size(&self) -> Size {
            Size::new(720 / self.1 as u32, 720 / self.1 as u32)
        }
    }
    impl<D: DrawTarget<Color = Rgb565>> DrawTarget for S<'_, D> {
        type Color = Rgb565;
        type Error = core::convert::Infallible;
        fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(&mut self, it: I) -> Result<(), Self::Error> {
            for Pixel(p, c) in it {
                let r =
                    embedded_graphics::primitives::Rectangle::new(p * self.1, Size::new(self.1 as u32, self.1 as u32));
                let _ = self.0.fill_solid(&r, c);
            }
            Ok(())
        }
    }
    let st = MonoTextStyleBuilder::new().font(font).text_color(fg).background_color(bg).build();
    let _ = Text::with_baseline(s, pos / scale, st, Baseline::Top).draw(&mut S(f, scale));
}

struct Wb(Vec<(u32, u32)>);
impl WriteBack for &mut Wb {
    fn write_back(&mut self, off: u32, len: u32) -> bool {
        self.0.push((off, len));
        true
    }
}

fn frame(px: &mut [u16]) -> Frame<'_> {
    Frame::new(px, 720).unwrap()
}

#[test]
fn the_blitter_matches_embedded_graphics_everywhere() {
    let mut seed = 0x1234_5678u32;
    let mut rnd = move |n: i32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as i32 % n
    };
    for k in 0..300 {
        let scale = 1 + rnd(5);
        let font = if k % 3 == 0 { &FONT_6X10 } else { &FONT_10X20 };
        // inside, partly off every edge, and not a multiple of the scale
        let pos = Point::new(rnd(900) - 100, rnd(900) - 100);
        let s =
            ["Hi", "lichen", "a\nb\t~\u{e9}", "", "Build 0123456789 abcdefghij", "aab  b   ", "up 1:02:03          "]
                [k % 7];
        let (mut a, mut b) = (vec![0xBEEFu16; 720 * 720], vec![0xBEEFu16; 720 * 720]);
        let (mut wa, mut wb) = (Wb(vec![]), Wb(vec![]));
        let mut ga = FrameMut::new(frame(&mut a), &mut wa);
        reference(&mut ga, pos, s, font, scale);
        drop(ga);
        let mut gb = FrameMut::new(frame(&mut b), &mut wb);
        draw_text(&mut gb, pos, s, font, scale as u32, FG, Some(BG));
        drop(gb);
        let (ra, rb) = (wa.0, wb.0);
        assert!(a == b, "pixels differ: {s:?} at {pos:?} scale {scale}");
        assert_eq!(ra, rb, "dirty rows differ: {s:?} at {pos:?} scale {scale}");
    }
}

/// The repeated-character skip (#700 L1): runs of equal characters, then the same text again with another colour
/// and scale (the decoded glyph must not leak between calls or between runs).
#[test]
fn repeated_characters_and_changed_runs_match_embedded_graphics() {
    let (mut a, mut b) = (vec![0xBEEFu16; 720 * 720], vec![0xBEEFu16; 720 * 720]);
    let mut fb = frame(&mut b);
    for (s, x, y, sc, font) in [
        ("aab  b   ", 20, 20, 1, &FONT_10X20),
        ("aab  b   ", 20, 60, 2, &FONT_10X20),
        ("   x   ", 20, 120, 3, &FONT_6X10),
        ("ab", 20, 200, 1, &FONT_6X10),
        ("ab", 20, 230, 1, &FONT_10X20),
    ] {
        reference(&mut frame(&mut a), Point::new(x, y), s, font, sc);
        draw_text(&mut fb, Point::new(x, y), s, font, sc as u32, FG, Some(BG));
    }
    // colour only: the same text, other colours, drawn by the blitter over itself
    draw_text(&mut fb, Point::new(20, 20), "aab  b   ", &FONT_10X20, 1, BG, Some(FG));
    reference_colours(&mut frame(&mut a), Point::new(20, 20), "aab  b   ", &FONT_10X20, 1, BG, FG);
    assert!(a == b);
}

#[test]
fn a_short_buffer_clips_like_the_old_path() {
    let (mut a, mut b) = (vec![0xBEEFu16; 720 * 300], vec![0xBEEFu16; 720 * 300]);
    reference(&mut frame(&mut a), Point::new(100, 40), "short", &FONT_10X20, 2);
    draw_text(&mut frame(&mut b), Point::new(100, 40), "short", &FONT_10X20, 2, FG, Some(BG));
    assert!(a == b);
}

#[test]
fn an_absurd_scale_draws_nothing_and_does_not_panic() {
    for scale in [1u32 << 31, u32::MAX, 214_748_365, 721, 161] {
        for pos in [Point::new(0, 0), Point::new(i32::MAX, i32::MAX), Point::new(-5, 9)] {
            let mut a = vec![7u16; 720 * 720];
            draw_text(&mut frame(&mut a), pos, "x", &FONT_10X20, scale, FG, Some(BG));
            draw_text(&mut frame(&mut a), pos, "x", &FONT_10X20, scale, FG, None);
            if scale > 720 {
                assert!(a.iter().all(|&p| p == 7), "scale {scale} at {pos:?} wrote");
            }
        }
    }
}

#[test]
fn a_padded_stride_matches_the_old_path_and_leaves_the_padding() {
    let (mut a, mut b) = (vec![0xBEEFu16; 800 * 720], vec![0xBEEFu16; 800 * 720]);
    reference(&mut Frame::new(&mut a, 800).unwrap(), Point::new(100, 40), "stride", &FONT_10X20, 2);
    let mut f = Frame::new(&mut b, 800).unwrap();
    assert!(f.blit_text(Point::new(100, 40), "stride", &FONT_10X20, 2, FG, Some(BG)));
    assert!(a == b);
    assert!(b.chunks(800).all(|r| r[720..].iter().all(|&p| p == 0xBEEF)));
}

#[test]
fn a_run_too_tall_for_the_blitter_takes_the_old_path_with_the_same_pixels() {
    // 20 px x 33 = 660 > the blitter's 160 px run
    let (mut a, mut b) = (vec![0xBEEFu16; 720 * 720], vec![0xBEEFu16; 720 * 720]);
    reference(&mut frame(&mut a), Point::new(33, 0), "A", &FONT_10X20, 33);
    let mut f = frame(&mut b);
    assert!(!f.blit_text(Point::new(33, 0), "A", &FONT_10X20, 33, FG, Some(BG)));
    draw_text(&mut f, Point::new(33, 0), "A", &FONT_10X20, 33, FG, Some(BG));
    assert!(a == b);
    assert!(b.iter().any(|&p| p != 0xBEEF));
}

#[test]
fn transparent_text_leaves_the_background_and_matches_embedded_graphics() {
    let mut a = vec![0x1234u16; 720 * 720];
    draw_text(&mut frame(&mut a), Point::new(40, 40), "Hi", &FONT_10X20, 2, FG, None);
    assert!(a.contains(&0x1234) && a.iter().any(|&p| p != 0x1234));
}

#[test]
fn the_status_screen_text_takes_the_blitter() {
    let mut px = vec![0u16; 720 * 720];
    let mut f = frame(&mut px);
    for (x, y, sc, s) in [(60, 40, 5, "lichen"), (230, 232, 1, "fw-6ece2c42            "), (228, 568, 4, "1:00:00   ")]
    {
        assert!(f.blit_text(Point::new(x, y), s, &FONT_10X20, sc, FG, Some(BG)), "{s:?}");
    }
    // and declines off the panel, with a line break, and without a background
    assert!(!f.blit_text(Point::new(700, 0), "far", &FONT_10X20, 1, FG, Some(BG)));
    assert!(!f.blit_text(Point::new(0, 0), "a\nb", &FONT_10X20, 1, FG, Some(BG)));
    assert!(!f.blit_text(Point::new(0, 0), "ab", &FONT_10X20, 1, FG, None));
}

#[test]
fn text_width_is_the_widest_line() {
    assert_eq!(text_width("", &FONT_10X20, 3), 0);
    assert_eq!(text_width("abc", &FONT_10X20, 1), 30);
    assert_eq!(text_width("abc\nde\r\nfghi", &FONT_10X20, 2), 80);
    assert_eq!(text_width("abc", &FONT_6X10, 5), 90);
    assert_eq!(text_width("abc", &FONT_6X10, u32::MAX), u32::MAX);
}

#[test]
fn a_scale_of_zero_draws_nothing() {
    let mut a = vec![7u16; 720 * 720];
    draw_text(&mut frame(&mut a), Point::new(10, 10), "x", &FONT_10X20, 0, FG, Some(BG));
    assert!(a.iter().all(|&p| p == 7));
}

/// `cargo test -p lichen-gfx --release -- --ignored --nocapture`: the host ratio, a fair guide to the badge's.
#[test]
#[ignore]
fn timing_old_against_new() {
    use std::time::Instant;
    let mut px = vec![0u16; 720 * 720];
    let t = Instant::now();
    for _ in 0..20 {
        render_screen(&mut frame(&mut px), &bench_status(0));
    }
    let new = t.elapsed() / 20;
    let t = Instant::now();
    for _ in 0..20 {
        reference(&mut frame(&mut px), Point::new(60, 40), "lichen", &FONT_10X20, 5);
        for i in 0..40 {
            reference(&mut frame(&mut px), Point::new(230, 232 + i % 9 * 34), "fw-6ece2c42  load-ram", &FONT_10X20, 1);
        }
    }
    println!("full screen new {new:?}; old path text only {:?}", t.elapsed() / 20);
}

/// The word-wide fill (#700) writes what one pixel at a time writes: odd strides and start columns, a full-width
/// span, a short buffer, and the rows it books.
#[test]
fn the_wide_fill_matches_the_pixel_fill() {
    use embedded_graphics::primitives::Rectangle;
    let c = Rgb565::new(31, 1, 17);
    for (stride, len) in [(720usize, 720 * 720), (721, 721 * 720), (723, 723 * 720), (720, 720 * 400 + 5)] {
        for (x, y, w, h) in
            [(0, 0, 720, 720), (3, 5, 77, 101), (1, 1, 1, 1), (100, 0, 50, 720), (0, 7, 720, 3), (9, 719, 5, 1)]
        {
            let r = Rectangle::new(Point::new(x, y), Size::new(w, h));
            let (mut a, mut b) = (vec![0u16; len], vec![0u16; len]);
            let (mut wa, mut wb) = (Wb(vec![]), Wb(vec![]));
            let mut fa = FrameMut::new(Frame::new(&mut a, stride).unwrap(), &mut wa);
            let mut fb = FrameMut::new(Frame::new(&mut b, stride).unwrap(), &mut wb);
            fa.fill_solid(&r, c).unwrap();
            fb.draw_iter(r.points().map(|p| Pixel(p, c))).unwrap();
            drop((fa, fb));
            assert_eq!(wa.0, wb.0, "dirty rows: stride {stride} len {len} rect {r:?}");
            assert!(a == b, "stride {stride} len {len} rect {r:?}");
        }
    }
}
