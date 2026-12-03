//! The two bring-up patterns: colour bars, and an asymmetric orientation pattern.
use crate::frame::{Frame, HEIGHT, WIDTH};
use embedded_graphics::{
    pixelcolor::Rgb565,
    prelude::*,
    primitives::{PrimitiveStyle, Rectangle, Triangle},
};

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
    let _ = Rectangle::new(Point::new(x, y), Size::new(w, h)).into_styled(PrimitiveStyle::with_fill(c)).draw(fb);
}

/// Eight vertical bars (90 px each) over a left-to-right grey ramp in the bottom `RAMP_H` rows.
pub fn render_bars(fb: &mut Frame) {
    let bw = WIDTH / 8;
    for (i, c) in BARS.iter().enumerate() {
        fill(fb, (i as u32 * bw) as i32, 0, bw, HEIGHT - RAMP_H, *c);
    }
    // 64 grey levels over the full width (x * 64 / 720, about 11.25 px each), clamped at 63 so the end never wraps.
    for x in 0..WIDTH {
        let g = (x * 64 / WIDTH).min(63) as u8;
        fill(fb, x as i32, (HEIGHT - RAMP_H) as i32, 1, RAMP_H, Rgb565::new(g >> 1, g, g >> 1));
    }
}

/// Corner markers (red filled square top-left, green triangle top-right, blue square bottom-left, white L
/// bottom-right), an up arrow, the text "TOP" below the top edge and a 1 px border, on black. No mirror or
/// rotation of the panel maps this pattern onto itself.
pub fn render_orientation(fb: &mut Frame) {
    fill(fb, 0, 0, WIDTH, HEIGHT, BLACK);
    let (w, h) = (WIDTH as i32, HEIGHT as i32);
    let _ = Rectangle::new(Point::zero(), Size::new(WIDTH, HEIGHT))
        .into_styled(PrimitiveStyle::with_stroke(WHITE, 1))
        .draw(fb);
    fill(fb, 8, 8, 100, 100, RED);
    let _ = Triangle::new(Point::new(w - 9, 8), Point::new(w - 109, 8), Point::new(w - 9, 108))
        .into_styled(PrimitiveStyle::with_fill(GREEN))
        .draw(fb);
    fill(fb, 8, h - 109, 100, 100, BLUE);
    // The L: a vertical and a horizontal bar sharing the bottom-right corner.
    fill(fb, w - 109, h - 109, 30, 100, WHITE);
    fill(fb, w - 109, h - 39, 100, 30, WHITE);
    // Up arrow (head + shaft) at the centre; "TOP" above it.
    let cx = w / 2;
    let _ = Triangle::new(Point::new(cx, 200), Point::new(cx - 70, 300), Point::new(cx + 70, 300))
        .into_styled(PrimitiveStyle::with_fill(YELLOW))
        .draw(fb);
    fill(fb, cx - 20, 300, 40, 140, YELLOW);
    crate::status::text(fb, "TOP", cx - 45, 24, 3, WHITE, BLACK);
}

/// Rows of the colour-bar band over the orientation pattern in `render_first_light`: clear of the arrow (rows
/// 200..440) and the bottom corner markers (from row 611).
pub const BAND: (usize, usize) = (450, 600);

/// Words `render_first_light` guarantees, for a read-back check after the frame reaches memory: (x, y, u32). x is
/// even, so the little-endian word at the pixel holds pixel x in its low half and pixel x + 1 in its high half.
/// Five sit in solid areas (the colour in both halves: a colour or byte-order slip shows); the last straddles the
/// left edge of the white L's vertical bar (x 611), black then white, so a halfword swap or a one-pixel shift
/// shows too (review-684 L12).
pub const FIRST_LIGHT_PROBES: [(usize, usize, u32); 6] = [
    (50, 50, 0xF800_F800),   // top-left marker: red
    (360, 250, 0xFFE0_FFE0), // arrow head: yellow
    (44, 520, 0xFFFF_FFFF),  // bar 0: white
    (494, 520, 0xF800_F800), // bar 5: red
    (360, 650, 0x0000_0000), // background between the bottom markers: black
    (610, 650, 0xFFFF_0000), // x 610 black, x 611 the L's first white column
];

/// The stage-5 bring-up screen in one frame (#684): the orientation pattern with the colour bars in a band across
/// it. `pix` is the 720-wide frame (stride `WIDTH`). None if `pix` cannot hold the band (a frame view was refused).
pub fn render_first_light(pix: &mut [u16]) -> Option<()> {
    let w = WIDTH as usize;
    render_orientation(&mut Frame::new(pix, w)?);
    let band = pix.get_mut(BAND.0 * w..BAND.1 * w)?;
    render_bars(&mut Frame::new(band, w)?);
    Some(())
}
