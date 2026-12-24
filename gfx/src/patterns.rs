//! The two bring-up patterns: colour bars, and an asymmetric orientation pattern.
use crate::frame::{Frame, HEIGHT, WIDTH};
use embedded_graphics::{pixelcolor::Rgb565, prelude::*, primitives::Rectangle};

pub const WHITE: Rgb565 = Rgb565::new(31, 63, 31);
pub const YELLOW: Rgb565 = Rgb565::new(31, 63, 0);
pub const CYAN: Rgb565 = Rgb565::new(0, 63, 31);
pub const GREEN: Rgb565 = Rgb565::new(0, 63, 0);
pub const MAGENTA: Rgb565 = Rgb565::new(31, 0, 31);
pub const RED: Rgb565 = Rgb565::new(31, 0, 0);
pub const BLUE: Rgb565 = Rgb565::new(0, 0, 31);
pub const BLACK: Rgb565 = Rgb565::new(0, 0, 0);

/// The bar order, left to right (SMPTE-like, white to black).
pub const BARS: [Rgb565; 8] = [WHITE, YELLOW, CYAN, GREEN, MAGENTA, RED, BLUE, BLACK];
/// Rows at the bottom taken by the grey ramp.
pub const RAMP_H: u32 = 60;

fn fill(fb: &mut Frame, x: i32, y: i32, w: u32, h: u32, c: Rgb565) {
    let _ = fb.fill_solid(&Rectangle::new(Point::new(x, y), Size::new(w, h)), c);
}

/// The 101 rows of a triangle from row `y` down; `row(i)` is row i's first column and width. The library's own triangle is 5 KB of
/// code, in every kernel image (#873).
fn rows(fb: &mut Frame, y: i32, c: Rgb565, row: impl Fn(i32) -> (i32, u32)) {
    for i in 0..=100 {
        let (x, w) = row(i);
        fill(fb, x, y + i, w, 1, c);
    }
}

/// Eight vertical bars (90 px each) over a left-to-right grey ramp in the bottom `RAMP_H` rows.
pub fn render_bars(fb: &mut Frame) {
    bars_in(fb, 0, HEIGHT);
}

/// `render_bars` in logical rows `[y0, y0 + h)`.
fn bars_in(fb: &mut Frame, y0: u32, h: u32) {
    let bw = WIDTH / 8;
    for (i, c) in BARS.iter().enumerate() {
        fill(fb, (i as u32 * bw) as i32, y0 as i32, bw, h - RAMP_H, *c);
    }
    // 64 grey levels over the full width (x * 64 / 720, about 11.25 px each), clamped at 63 so the end never wraps.
    for x in 0..WIDTH {
        let g = (x * 64 / WIDTH).min(63) as u8;
        fill(fb, x as i32, (y0 + h - RAMP_H) as i32, 1, RAMP_H, Rgb565::new(g >> 1, g, g >> 1));
    }
}

/// Corner markers (red filled square top-left, green triangle top-right, blue square bottom-left, white L
/// bottom-right), an up arrow, the text "TOP" below the top edge and a 1 px border, on black. No mirror or
/// rotation of the panel maps this pattern onto itself.
pub fn render_orientation(fb: &mut Frame) {
    fill(fb, 0, 0, WIDTH, HEIGHT, BLACK);
    let (w, h) = (WIDTH as i32, HEIGHT as i32);
    for (x, y, w, h) in [(0, 0, WIDTH, 1), (0, h - 1, WIDTH, 1), (0, 0, 1, HEIGHT), (w - 1, 0, 1, HEIGHT)] {
        fill(fb, x, y, w, h, WHITE);
    }
    fill(fb, 8, 8, 100, 100, RED);
    rows(fb, 8, GREEN, |i| (w - 109 + i, 101 - i as u32));
    fill(fb, 8, h - 109, 100, 100, BLUE);
    // The L: a vertical and a horizontal bar sharing the bottom-right corner.
    fill(fb, w - 109, h - 109, 30, 100, WHITE);
    fill(fb, w - 109, h - 39, 100, 30, WHITE);
    // Up arrow (head + shaft) at the centre; "TOP" above it.
    let cx = w / 2;
    rows(fb, 200, YELLOW, |i| {
        let half = (i * 7 + 4) / 10;
        (cx - half, 2 * half as u32 + 1)
    });
    fill(fb, cx - 20, 300, 40, 140, YELLOW);
    crate::status::text(fb, "TOP", cx - 45, 24, 3, WHITE, BLACK);
}

/// Rows of the colour-bar band over the orientation pattern in `render_first_light`: clear of the arrow (rows
/// 200..440) and the bottom corner markers (from row 611).
pub const BAND: (usize, usize) = (450, 600);

/// Words `render_first_light` guarantees, for a read-back check after the frame reaches memory: PHYSICAL (column,
/// row, u32) in the framebuffer, which holds the picture turned counter-clockwise (`to_phys`). The column is even, so
/// the little-endian word holds physical pixel x in its low half and x + 1 in its high half: logical (719 - row, x)
/// and the logical pixel below it. Five sit in solid areas (the colour in both halves: a colour or byte-order slip
/// shows); the last straddles the bottom edge of the white L's horizontal bar (logical row 710 white, 711 black at
/// logical x 660), so a halfword swap or a one-pixel shift shows too (review-684 L12).
pub const FIRST_LIGHT_PROBES: [(usize, usize, u32); 6] = [
    (50, 669, 0xF800_F800),  // logical (50, 50): top-left marker, red
    (250, 359, 0xFFE0_FFE0), // logical (360, 250): arrow head, yellow
    (500, 675, 0xFFFF_FFFF), // logical (44, 500): bar 0, white
    (500, 225, 0xF800_F800), // logical (494, 500): bar 5, red
    (650, 359, 0x0000_0000), // logical (360, 650): background between the bottom markers, black
    (710, 59, 0x0000_FFFF),  // logical (660, 710) white, (660, 711) below it black
];

/// The stage-5 bring-up screen in one frame (#684): the orientation pattern with the colour bars in a band across
/// it, upright on the glass (drawn turned, `to_phys`). `pix` is the 720-wide frame (stride `WIDTH`). None if `pix`
/// cannot hold a whole frame.
pub fn render_first_light(pix: &mut [u16]) -> Option<()> {
    if pix.len() < (WIDTH * HEIGHT) as usize {
        return None;
    }
    let mut f = Frame::new(pix, WIDTH as usize)?;
    render_orientation(&mut f);
    bars_in(&mut f, BAND.0 as u32, (BAND.1 - BAND.0) as u32);
    Some(())
}
