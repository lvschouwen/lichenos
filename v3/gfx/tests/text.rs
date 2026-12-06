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
    let st = MonoTextStyleBuilder::new().font(font).text_color(FG).background_color(BG).build();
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
        let s = ["Hi", "lichen", "a\nb\t~\u{e9}", "", "Build 0123456789 abcdefghij"][k % 5];
        let (mut a, mut b) = (vec![0xBEEFu16; 720 * 720], vec![0xBEEFu16; 720 * 720]);
        let (mut wa, mut wb) = (Wb(vec![]), Wb(vec![]));
        let mut ga = FrameMut::new(frame(&mut a), &mut wa);
        reference(&mut ga, pos, s, font, scale);
        drop(ga);
        let mut gb = FrameMut::new(frame(&mut b), &mut wb);
        draw_text(&mut gb, pos, s, font, scale as u32, FG, BG);
        drop(gb);
        let (ra, rb) = (wa.0, wb.0);
        assert!(a == b, "pixels differ: {s:?} at {pos:?} scale {scale}");
        assert_eq!(ra, rb, "dirty rows differ: {s:?} at {pos:?} scale {scale}");
    }
}

#[test]
fn a_short_buffer_clips_like_the_old_path() {
    let (mut a, mut b) = (vec![0xBEEFu16; 720 * 300], vec![0xBEEFu16; 720 * 300]);
    reference(&mut frame(&mut a), Point::new(100, 40), "short", &FONT_10X20, 2);
    draw_text(&mut frame(&mut b), Point::new(100, 40), "short", &FONT_10X20, 2, FG, BG);
    assert!(a == b);
}

#[test]
fn a_scale_of_zero_draws_nothing() {
    let mut a = vec![7u16; 720 * 720];
    draw_text(&mut frame(&mut a), Point::new(10, 10), "x", &FONT_10X20, 0, FG, BG);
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
