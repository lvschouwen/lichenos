//! The upright blitter (#652) against embedded-graphics' generic text path: same pixels, clipped the same, and a
//! write count that shows it is run based (not a fill per font pixel).
use embedded_graphics::{
    mono_font::ascii::{FONT_10X20, FONT_6X10},
    pixelcolor::{raw::RawU16, Rgb565},
    prelude::*,
    primitives::Rectangle,
    Pixel,
};
use lichen_gfx::*;

const W: usize = 200;
const H: usize = 100;
const FG: Rgb565 = Rgb565::new(30, 60, 30);
const BG: Rgb565 = Rgb565::new(2, 6, 4);
const BASE: u16 = 0x1234;

/// A plain upright buffer whose `Target` is the generic path, the reference.
struct Plain {
    pix: Vec<u16>,
    clip: (i32, i32, i32, i32),
}

impl OriginDimensions for Plain {
    fn size(&self) -> Size {
        Size::new(W as u32, H as u32)
    }
}

impl DrawTarget for Plain {
    type Color = Rgb565;
    type Error = core::convert::Infallible;
    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(&mut self, it: I) -> Result<(), Self::Error> {
        for Pixel(p, c) in it {
            let (a, b, x, y) = (self.clip.0, self.clip.1, p.x, p.y);
            if x >= a && y >= b && x < self.clip.2 && y < self.clip.3 {
                self.pix[y as usize * W + x as usize] = RawU16::from(c).into_inner();
            }
        }
        Ok(())
    }
    fn fill_solid(&mut self, a: &Rectangle, c: Rgb565) -> Result<(), Self::Error> {
        self.draw_iter(a.points().map(|p| Pixel(p, c)))
    }
}

impl Target for Plain {}

fn pair(
    clip: (i32, i32, i32, i32),
    at: Point,
    s: &str,
    font: &embedded_graphics::mono_font::MonoFont,
    scale: u32,
    bg: Option<Rgb565>,
) {
    let mut r = Plain { pix: vec![BASE; W * H], clip };
    draw_text(&mut r, at, s, font, scale, FG, bg);
    let mut mine = vec![BASE; W * H];
    let c = Clip { x0: clip.0, y0: clip.1, x1: clip.2, y1: clip.3 };
    let n = blit_text_upright(&mut mine, W, c, at, s, font, scale, FG, bg);
    assert!(n.is_some());
    assert!(mine == r.pix, "pixels differ: {s:?} at {at:?} scale {scale} bg {bg:?} clip {clip:?}");
}

#[test]
fn matches_the_generic_path() {
    let full = (0, 0, W as i32, H as i32);
    // Positions are multiples of the scale: that is where the generic path is pixel exact.
    for (font, scale) in [(&FONT_10X20, 1), (&FONT_10X20, 2), (&FONT_6X10, 3)] {
        for bg in [None, Some(BG)] {
            pair(full, Point::new(6, 12), "Hello, Lichen 0123", font, scale, bg);
            pair(full, Point::new(12, 0), "  padded  ", font, scale, bg);
        }
    }
}

#[test]
fn clipped_like_the_generic_path() {
    let win = (20, 10, 90, 40);
    for bg in [None, Some(BG)] {
        pair(win, Point::new(12, 12), "clipped text here", &FONT_10X20, 2, bg);
        pair(win, Point::new(-30, 6), "starts off the left", &FONT_10X20, 1, bg);
        pair(win, Point::new(60, 30), "ends off the bottom right", &FONT_6X10, 2, bg);
    }
}

#[test]
fn declines_what_it_does_not_take() {
    let mut p = vec![BASE; W * H];
    let c = Clip { x0: 0, y0: 0, x1: W as i32, y1: H as i32 };
    let f = |p: &mut [u16], c, s, sc| blit_text_upright(p, W, c, Point::zero(), s, &FONT_10X20, sc, FG, None);
    assert_eq!(f(&mut p, c, "a\nb", 1), None);
    assert_eq!(f(&mut p, c, "a", 65), None);
    // A window outside the slice, or a stride below it.
    assert_eq!(f(&mut p, Clip { y1: H as i32 + 1, ..c }, "a", 1), None);
    assert_eq!(f(&mut p, Clip { x1: W as i32 + 1, ..c }, "a", 1), None);
    assert_eq!(f(&mut p, Clip { x0: -1, ..c }, "a", 1), None);
    assert_eq!(f(&mut p, c, "a", 0), Some(0));
    assert_eq!(f(&mut p, c, "", 1), Some(0));
    assert!(p.iter().all(|v| *v == BASE));
}

#[test]
fn write_count_is_run_based() {
    let c = Clip { x0: 0, y0: 0, x1: W as i32, y1: H as i32 };
    let mut p = vec![0u16; W * H];
    let s = "Lichen OS status";
    // With a background: one fill per text row, plus the glyph runs.
    let with_bg = blit_text_upright(&mut p, W, c, Point::new(0, 0), s, &FONT_10X20, 1, FG, Some(BG)).unwrap();
    let fg_px = {
        let mut r = Plain { pix: vec![BASE; W * H], clip: (0, 0, W as i32, H as i32) };
        draw_text(&mut r, Point::zero(), s, &FONT_10X20, 1, FG, None);
        r.pix.iter().filter(|v| **v != BASE).count()
    };
    assert!(fg_px > 300);
    // Far fewer fills than one per font pixel, and never more than one per pixel plus the background rows.
    assert!(with_bg < fg_px / 2, "{with_bg} fills for {fg_px} pixels");
    // Scale multiplies rows, not runs per row: scale 3 costs 3x the foreground fills plus 3x the background rows.
    let short = "Lichen";
    let one = blit_text_upright(&mut p, W, c, Point::new(0, 0), short, &FONT_10X20, 1, FG, None).unwrap();
    let three = blit_text_upright(&mut p, W, c, Point::new(0, 0), short, &FONT_10X20, 3, FG, None);
    // At scale 3 the text is 180 px wide: it fits, so no clipping changes the count.
    assert_eq!(three, Some(3 * one));
    // A repeated character is decoded once; the fill count is what each glyph's runs add up to, so spaces cost 0.
    assert_eq!(blit_text_upright(&mut p, W, c, Point::new(0, 0), "          ", &FONT_10X20, 1, FG, None), Some(0));
    // Text wholly outside the window makes no fill at all.
    assert_eq!(blit_text_upright(&mut p, W, c, Point::new(-500, 0), s, &FONT_10X20, 1, FG, Some(BG)), Some(0));
}

/// #805: the panel-order blitter writes exactly the upright blitter's pixels, rotated, at the exact (unsnapped) position.
#[test]
fn the_panel_blitter_is_the_upright_one_rotated() {
    let full = Clip { x0: 0, y0: 0, x1: W as i32, y1: H as i32 };
    let part = Clip { x0: 13, y0: 7, x1: 90, y1: 60 };
    for (font, scale) in [(&FONT_10X20, 1), (&FONT_10X20, 3), (&FONT_6X10, 2)] {
        for clip in [full, part] {
            for (s, at) in [
                ("Hello, Lichen", Point::new(5, 9)),
                ("odd", Point::new(-7, 33)),
                ("clipped at the edge", Point::new(150, 80)),
            ] {
                for bg in [None, Some(BG)] {
                    let mut up = vec![BASE; W * H];
                    let n_up = blit_text_upright(&mut up, W, clip, at, s, font, scale, FG, bg);
                    let mut pan = vec![BASE; W * H];
                    let n_pan = blit_text_panel(&mut pan, (W, H), clip, at, s, font, scale, FG, bg);
                    assert_eq!(n_up, n_pan, "{s:?} {at:?}");
                    for y in 0..H {
                        for x in 0..W {
                            assert_eq!(
                                pan[(W - 1 - x) * H + y],
                                up[y * W + x],
                                "({x}, {y}) {s:?} {at:?} scale {scale}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn the_panel_blitter_declines_a_short_slice_or_a_clip_past_the_height() {
    let c = Clip { x0: 0, y0: 0, x1: W as i32, y1: H as i32 };
    let mut short = vec![BASE; W * H - 1];
    assert_eq!(blit_text_panel(&mut short, (W, H), c, Point::zero(), "x", &FONT_6X10, 1, FG, None), None);
    assert!(short.iter().all(|&p| p == BASE));
    let mut ok = vec![BASE; W * H];
    let tall = Clip { y1: H as i32 + 1, ..c };
    assert_eq!(blit_text_panel(&mut ok, (W, H), tall, Point::zero(), "x", &FONT_6X10, 1, FG, None), None);
    assert!(ok.iter().all(|&p| p == BASE));
}
