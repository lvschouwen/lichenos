use embedded_graphics::{
    geometry::Point,
    pixelcolor::{raw::RawU16, Rgb565},
    prelude::*,
    primitives::{PrimitiveStyle, Rectangle, Triangle},
};
use lichen_gfx::*;

const CANARY: u16 = 0xBEEF;

fn px(c: Rgb565) -> u16 {
    RawU16::from(c).into_inner()
}

/// A buffer with canary padding: every pixel a render may not write (padding columns, rows past 720) is CANARY.
fn canary_buf(stride: usize, extra_rows: usize) -> Vec<u16> {
    vec![CANARY; stride * (HEIGHT as usize + extra_rows)]
}

/// The physical (stored) pixel at column `x`, row `y`.
fn phys(b: &[u16], stride: usize, x: usize, y: usize) -> u16 {
    b[y * stride + x]
}

/// The logical (upright, as on the glass) pixel at `(x, y)`.
fn at(b: &[u16], stride: usize, x: usize, y: usize) -> u16 {
    let (c, r) = to_phys(x as u32, y as u32);
    phys(b, stride, c as usize, r as usize)
}

fn assert_canaries(b: &[u16], stride: usize) {
    for y in 0..HEIGHT as usize + (b.len() / stride - HEIGHT as usize) {
        for x in 0..stride {
            let inside = y < HEIGHT as usize && x < WIDTH as usize;
            if !inside {
                assert_eq!(phys(b, stride, x, y), CANARY, "write outside the panel at {x},{y}");
            }
        }
    }
}

fn status(uptime_ms: u64) -> Status<'static> {
    Status {
        build: "fw-abc1234",
        boot: Boot::Stage { slot: 1, safe: false, trial: true },
        cpu_mhz: Some(360),
        psram_bytes: Some(32 << 20),
        app_mem: Some((18, 576 << 10)),
        apps: Some((8, 9)),
        fps_x100: Some(6245),
        frames: None,
        crash: None,
        uptime_ms,
    }
}

/// `<name>.ppm`: the physical framebuffer as stored (turned counter-clockwise); `<name>-glass.ppm`: as the panel shows it.
fn dump(name: &str, b: &[u16], stride: usize) {
    let Ok(dir) = std::env::var("LICHEN_GFX_DUMP") else { return };
    for (suffix, f) in [("", phys as fn(&[u16], usize, usize, usize) -> u16), ("-glass", at)] {
        let mut out = b"P6\n720 720\n255\n".to_vec();
        for y in 0..720 {
            for x in 0..720 {
                let v = f(b, stride, x, y);
                out.extend([((v >> 11) as u8 & 31) << 3, ((v >> 5) as u8 & 63) << 2, (v as u8 & 31) << 3]);
            }
        }
        std::fs::write(format!("{dir}/{name}{suffix}.ppm"), out).unwrap();
    }
}

#[test]
fn bars_have_each_colour() {
    let mut b = canary_buf(720, 0);
    render_bars(&mut Frame::new(&mut b, 720).unwrap());
    let want = [
        Rgb565::WHITE,
        Rgb565::new(31, 63, 0),
        Rgb565::new(0, 63, 31),
        Rgb565::new(0, 63, 0),
        Rgb565::new(31, 0, 31),
        Rgb565::RED,
        Rgb565::BLUE,
        Rgb565::BLACK,
    ];
    for (i, c) in want.iter().enumerate() {
        for (dx, y) in [(0, 0), (45, 300), (89, 659)] {
            assert_eq!(at(&b, 720, i * 90 + dx, y), px(*c), "bar {i} at +{dx},{y}");
        }
    }
    // The ramp rises left to right and never wraps.
    assert_eq!(at(&b, 720, 0, 700), 0);
    assert!(at(&b, 720, 719, 700) > at(&b, 720, 360, 700));
    assert!(at(&b, 720, 360, 700) > at(&b, 720, 100, 700));
    dump("bars", &b, 720);
}

#[test]
fn orientation_markers_are_distinct_and_in_place() {
    let mut b = canary_buf(720, 0);
    render_orientation(&mut Frame::new(&mut b, 720).unwrap());
    assert_eq!(at(&b, 720, 50, 50), px(Rgb565::RED));
    assert_eq!(at(&b, 720, 700, 12), px(Rgb565::new(0, 63, 0)), "green triangle at the top-right corner");
    assert_eq!(at(&b, 720, 12, 700), px(Rgb565::new(0, 0, 31)));
    assert_eq!(at(&b, 720, 640, 640), px(Rgb565::WHITE), "L vertical bar");
    assert_eq!(at(&b, 720, 700, 700), px(Rgb565::WHITE), "L horizontal bar");
    assert_eq!(at(&b, 720, 640, 700), px(Rgb565::WHITE));
    assert_eq!(at(&b, 720, 700, 640), 0, "the L is open at the top right");
    // Not symmetric: the top-left and top-right corners differ, as do top and bottom.
    assert_ne!(at(&b, 720, 50, 50), at(&b, 720, 700, 12));
    assert_ne!(at(&b, 720, 50, 50), at(&b, 720, 50, 700));
    // Border on all four edges, arrow inside, interior black.
    for (x, y) in [(300, 0), (300, 719), (0, 300), (719, 300)] {
        assert_eq!(at(&b, 720, x, y), px(Rgb565::WHITE), "border at {x},{y}");
    }
    assert_eq!(at(&b, 720, 360, 380), px(Rgb565::new(31, 63, 0)), "arrow shaft");
    assert_eq!(at(&b, 720, 200, 380), 0);
    // "TOP" has lit pixels in its box under the top edge and nothing between the box and the arrow.
    let lit = |x0: usize, x1: usize, y0: usize, y1: usize| {
        (y0..y1).any(|y| (x0..x1).any(|x| at(&b, 720, x, y) == px(Rgb565::WHITE)))
    };
    assert!(lit(330, 390, 20, 90));
    assert!(!lit(330, 390, 100, 190));
    dump("orientation", &b, 720);
}

/// The triangles and the border are drawn by hand, since the library's are 5 KB in every kernel: the same dots as the library's.
#[test]
fn the_orientation_shapes_are_the_library_ones() {
    let mut ours = canary_buf(720, 0);
    render_orientation(&mut Frame::new(&mut ours, 720).unwrap());
    let mut lib = canary_buf(720, 0);
    let mut f = Frame::new(&mut lib, 720).unwrap();
    let green = PrimitiveStyle::with_fill(Rgb565::new(0, 63, 0));
    let yellow = PrimitiveStyle::with_fill(Rgb565::new(31, 63, 0));
    f.clear(Rgb565::BLACK).unwrap();
    let all = Rectangle::new(Point::zero(), Size::new(720, 720));
    all.into_styled(PrimitiveStyle::with_stroke(Rgb565::WHITE, 1)).draw(&mut f).unwrap();
    let corner = [Point::new(711, 8), Point::new(611, 8), Point::new(711, 108)];
    Triangle::from_slice(&corner).into_styled(green).draw(&mut f).unwrap();
    let arrow = [Point::new(360, 200), Point::new(290, 300), Point::new(430, 300)];
    Triangle::from_slice(&arrow).into_styled(yellow).draw(&mut f).unwrap();
    let mut differ = Vec::new();
    for y in 0..720 {
        for x in 0..720 {
            // what else the pattern holds: the two squares, the L, the arrow's shaft and the text
            let other = (8..108).contains(&x) && !(108..611).contains(&y)
                || (611..711).contains(&x) && y >= 611
                || (340..380).contains(&x) && (300..440).contains(&y)
                || (300..420).contains(&x) && (20..100).contains(&y);
            if !other && at(&ours, 720, x, y) != at(&lib, 720, x, y) {
                differ.push((x, y));
            }
        }
    }
    assert!(differ.is_empty(), "{} dots differ: {:?}", differ.len(), &differ[..differ.len().min(24)]);
}

#[test]
fn no_write_outside_the_panel_with_odd_strides() {
    for stride in [720usize, 721, 733, 1000] {
        let mut b = canary_buf(stride, 3);
        let mut f = Frame::new(&mut b, stride).unwrap();
        render_bars(&mut f);
        render_orientation(&mut f);
        render_screen(&mut f, &status(1));
        assert_canaries(&b, stride);
    }
}

#[test]
fn short_buffers_clip_without_panic() {
    for len in [0usize, 1, 719, 720 * 100 + 7, 720 * 719] {
        let mut b = vec![CANARY; len];
        let mut f = Frame::new(&mut b, 720).unwrap();
        render_bars(&mut f);
        render_orientation(&mut f);
        render_screen(&mut f, &status(u64::MAX));
    }
}

/// review-684-gfx L1: a stride below the width would overlap rows, so `new` refuses it.
#[test]
fn a_stride_below_the_width_is_refused() {
    let mut b = vec![0u16; 721 * 720];
    for stride in [0usize, 1, 500, 719] {
        assert!(Frame::new(&mut b, stride).is_none(), "stride {stride}");
    }
    assert!(Frame::new(&mut b, 720).is_some());
    assert!(Frame::new(&mut b, 721).is_some());
}

#[test]
fn rect_is_clipped_not_wrapped_at_the_right_edge() {
    let mut b = canary_buf(733, 0);
    let mut f = Frame::new(&mut b, 733).unwrap();
    let _ = f.fill_solid(
        &embedded_graphics::primitives::Rectangle::new(
            Point::new(700, 10),
            embedded_graphics::geometry::Size::new(100, 2),
        ),
        Rgb565::RED,
    );
    assert_eq!(at(&b, 733, 719, 10), px(Rgb565::RED));
    assert_eq!(at(&b, 733, 719, 12), CANARY);
    assert_eq!(at(&b, 733, 0, 11), CANARY);
    assert_canaries(&b, 733);
}

#[test]
fn first_light_holds_its_probes_and_both_patterns() {
    let mut b = vec![0u16; (WIDTH * HEIGHT) as usize];
    render_first_light(&mut b).unwrap();
    for (x, y, word) in FIRST_LIGHT_PROBES {
        assert_eq!(x % 2, 0);
        // the little-endian u32 at the probe: pixel x low, pixel x + 1 high
        assert_eq!((phys(&b, 720, x, y), phys(&b, 720, x + 1, y)), (word as u16, (word >> 16) as u16), "probe {x},{y}");
    }
    // at least one probe tells the two halves apart (review-684 L12): a halfword swap or a one-pixel shift fails it
    assert!(FIRST_LIGHT_PROBES.iter().any(|p| p.2 as u16 != (p.2 >> 16) as u16));
    let edge = FIRST_LIGHT_PROBES[5];
    // shifted one pixel left
    assert_ne!(phys(&b, 720, edge.0 - 1, edge.1) as u32 | (phys(&b, 720, edge.0, edge.1) as u32) << 16, edge.2);
    // shifted one pixel right
    assert_ne!(phys(&b, 720, edge.0 + 1, edge.1) as u32 | (phys(&b, 720, edge.0 + 2, edge.1) as u32) << 16, edge.2);
    // swapped halves
    assert_ne!(edge.2.rotate_left(16), edge.2);
    // the orientation markers outside the band survive: red top-left, blue bottom-left
    assert_eq!(at(&b, 720, 20, 20), px(Rgb565::RED));
    assert_eq!(at(&b, 720, 20, 700), px(Rgb565::BLUE));
    // each bar colour shows in the band, left to right
    let y = (BAND.0 + BAND.1) / 2;
    let want = [0xFFFF, 0xFFE0, 0x07FF, 0x07E0, 0xF81F, 0xF800, 0x001F, 0x0000];
    for (i, c) in want.iter().enumerate() {
        assert_eq!(at(&b, 720, i * 90 + 45, y), *c, "bar {i}");
    }
    // the band ends where it says: the row after it is the orientation pattern's black
    assert_eq!(at(&b, 720, 360, BAND.1), 0);
    dump("first_light", &b, 720);
}

/// A logical pixel lands turned counter-clockwise (v2's mapping): logical (x, y) at physical column y, row 719 - x.
#[test]
fn logical_corners_land_turned_counter_clockwise() {
    for ((x, y), off) in
        [((0, 0), 719 * 720), ((719, 0), 0), ((0, 719), 719 * 720 + 719), ((719, 719), 719), ((10, 3), 709 * 720 + 3)]
    {
        let mut b = vec![0u16; 720 * 720];
        let _ = Frame::new(&mut b, 720).unwrap().fill_solid(
            &embedded_graphics::primitives::Rectangle::new(
                Point::new(x, y),
                embedded_graphics::geometry::Size::new(1, 1),
            ),
            Rgb565::RED,
        );
        let lit: Vec<usize> = (0..b.len()).filter(|&i| b[i] != 0).collect();
        assert_eq!(lit, [off], "logical ({x}, {y})");
    }
}

/// The up arrow (and "TOP") is upright on the glass: in the stored frame it points left, its head at lower columns
/// than its shaft, and "TOP" sits in the leftmost columns.
#[test]
fn the_arrow_is_stored_pointing_left_so_the_glass_shows_it_up() {
    let mut b = vec![0u16; 720 * 720];
    render_orientation(&mut Frame::new(&mut b, 720).unwrap());
    let yellow = px(Rgb565::new(31, 63, 0));
    // Logical: head rows 200..300, shaft 300..440 at x 340..380. Stored: row 359, head columns 200..299, shaft 300..439.
    assert_eq!(phys(&b, 720, 280, 359), yellow, "head, stored left");
    assert_eq!(phys(&b, 720, 350, 359), yellow, "shaft, stored right of the head");
    assert_eq!(phys(&b, 720, 180, 359), 0, "nothing past the tip");
    assert_eq!(at(&b, 720, 360, 220), yellow, "on the glass the head is up");
    let white = px(Rgb565::WHITE);
    assert!((300..420).any(|r| (20..90).any(|c| phys(&b, 720, c, r) == white)), "TOP in the left columns");
    dump("orientation_arrow", &b, 720);
}

#[test]
fn first_light_refuses_a_frame_too_short_for_the_band() {
    let mut b = vec![0u16; 720 * 500];
    assert_eq!(render_first_light(&mut b), None);
}
