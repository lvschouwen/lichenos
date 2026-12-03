//! The First Light status screen. Only values the caller measured are drawn; nothing is invented here.
use crate::frame::{Frame, HEIGHT, WIDTH};
use core::fmt::Write;
use embedded_graphics::{
    geometry::{Dimensions, OriginDimensions},
    mono_font::{ascii::FONT_10X20, MonoTextStyle, MonoTextStyleBuilder},
    pixelcolor::Rgb565,
    prelude::*,
    primitives::{PrimitiveStyle, Rectangle},
    text::{Baseline, Text},
    Pixel,
};

// The brand palette (firmware theme.h: THEME_BG, THEME_TEXT, THEME_DIM, THEME_AMBER, THEME_TEAL) in RGB565.
const BG: Rgb565 = Rgb565::new(2, 6, 3);
const TEXT: Rgb565 = Rgb565::new(30, 60, 30);
const DIM: Rgb565 = Rgb565::new(16, 36, 20);
const AMBER: Rgb565 = Rgb565::new(30, 45, 0);
const TEAL: Rgb565 = Rgb565::new(7, 48, 22);
const RULE: Rgb565 = Rgb565::new(3, 9, 6);

const LABEL_X: i32 = 60;
const VALUE_X: i32 = 300;
const ROW0: i32 = 300;
const ROW_H: i32 = 40;
const CH_W: i32 = 10;
const CH_H: i32 = 20;
/// Characters that fit between the value column and the right margin.
const VALUE_CHARS: usize = ((WIDTH as i32 - VALUE_X - 30) / CH_W) as usize;

const ROW_UPTIME: i32 = 6;
const ROW_FRAMES: i32 = 7;

/// Caller-provided values. Strings are shown as-is (ASCII), cut to the column width.
pub struct StatusInfo<'a> {
    pub build_id: &'a str,
    pub kernel_state: &'a str,
    pub cpu_mhz: u32,
    pub psram_mhz: u32,
    pub psram_bytes: u32,
    pub uptime_ms: u64,
    pub processes: u32,
    pub frames: u32,
}

/// A fixed stack buffer for formatting; overflow is cut, never an error.
struct Buf {
    b: [u8; VALUE_CHARS],
    n: usize,
}

impl Write for Buf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for ch in s.chars() {
            if self.n < self.b.len() {
                self.b[self.n] = if ch.is_ascii() && !ch.is_ascii_control() { ch as u8 } else { b'?' };
                self.n += 1;
            }
        }
        Ok(())
    }
}

impl Buf {
    fn new() -> Self {
        Buf { b: [0; VALUE_CHARS], n: 0 }
    }
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.b[..self.n]).unwrap_or("")
    }
}

/// Draws through a DrawTarget at an integer pixel scale (the built-in fonts have one size).
struct Scaled<'a, 'b> {
    fb: &'a mut Frame<'b>,
    scale: u32,
}

impl OriginDimensions for Scaled<'_, '_> {
    fn size(&self) -> Size {
        Size::new(WIDTH / self.scale, HEIGHT / self.scale)
    }
}

impl DrawTarget for Scaled<'_, '_> {
    type Color = Rgb565;
    type Error = core::convert::Infallible;
    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(&mut self, pixels: I) -> Result<(), Self::Error> {
        let s = self.scale as i32;
        for Pixel(p, c) in pixels {
            let _ =
                self.fb.fill_solid(&Rectangle::new(Point::new(p.x * s, p.y * s), Size::new(self.scale, self.scale)), c);
        }
        Ok(())
    }
}

fn fill(fb: &mut Frame, r: Rectangle, c: Rgb565) {
    let _ = r.into_styled(PrimitiveStyle::with_fill(c)).draw(fb);
}

/// Text at pixel `(x, y)` (top-left), `scale` times the 10x20 font, on `bg`.
pub(crate) fn text(fb: &mut Frame, s: &str, x: i32, y: i32, scale: u32, fg: Rgb565, bg: Rgb565) {
    let st = MonoTextStyleBuilder::new().font(&FONT_10X20).text_color(fg).background_color(bg).build();
    let mut t = Scaled { fb, scale };
    let at = Point::new(x / scale as i32, y / scale as i32);
    let _ = Text::with_baseline(s, at, st, Baseline::Top).draw(&mut t);
}

fn row_y(row: i32) -> i32 {
    ROW0 + row * ROW_H
}

fn label(fb: &mut Frame, row: i32, name: &str) {
    let st = MonoTextStyle::new(&FONT_10X20, DIM);
    let _ = Text::with_baseline(name, Point::new(LABEL_X, row_y(row)), st, Baseline::Top).draw(fb);
}

/// Clear a value cell and draw `s` in it. Returns the cell, which is all that changed.
fn value(fb: &mut Frame, row: i32, s: &str, fg: Rgb565) -> Rectangle {
    let cell =
        Rectangle::new(Point::new(VALUE_X, row_y(row)), Size::new((VALUE_CHARS as i32 * CH_W) as u32, CH_H as u32));
    fill(fb, cell, BG);
    text(fb, s, VALUE_X, row_y(row), 1, fg, BG);
    cell
}

fn fmt_uptime(b: &mut Buf, ms: u64) {
    let s = ms / 1000;
    let _ = write!(b, "{}d {:02}:{:02}:{:02}.{}", s / 86400, s / 3600 % 24, s / 60 % 60, s % 60, ms % 1000 / 100);
}

/// Full redraw: background, title, labels and every value.
pub fn render_status(fb: &mut Frame, info: &StatusInfo) {
    fill(fb, fb.bounding_box(), BG);
    // 12 characters at scale 5 are 600 px wide, centred.
    text(fb, "Lichen OS v3", (WIDTH as i32 - 12 * CH_W * 5) / 2, 70, 5, TEAL, BG);
    text(fb, "First Light", (WIDTH as i32 - 11 * CH_W * 3) / 2, 190, 3, AMBER, BG);
    fill(fb, Rectangle::new(Point::new(LABEL_X, 270), Size::new(WIDTH - 2 * LABEL_X as u32, 2)), RULE);
    for (row, name) in
        ["Build", "Kernel", "CPU", "PSRAM clock", "PSRAM size", "Processes", "Uptime", "Frames"].iter().enumerate()
    {
        label(fb, row as i32, name);
    }
    let mut b = Buf::new();
    let _ = write!(b, "{}", info.build_id);
    value(fb, 0, b.as_str(), TEXT);
    let mut b = Buf::new();
    let _ = write!(b, "{}", info.kernel_state);
    value(fb, 1, b.as_str(), TEAL);
    let mut b = Buf::new();
    let _ = write!(b, "{} MHz", info.cpu_mhz);
    value(fb, 2, b.as_str(), TEXT);
    let mut b = Buf::new();
    let _ = write!(b, "{} MHz", info.psram_mhz);
    value(fb, 3, b.as_str(), TEXT);
    let mut b = Buf::new();
    let _ = write!(b, "{} MiB", info.psram_bytes >> 20);
    value(fb, 4, b.as_str(), TEXT);
    let mut b = Buf::new();
    let _ = write!(b, "{}", info.processes);
    value(fb, 5, b.as_str(), TEXT);
    render_uptime(fb, info.uptime_ms);
    render_frames(fb, info.frames);
}

/// Redraw only the uptime field; returns the rectangle written (for a once-per-second update).
pub fn render_uptime(fb: &mut Frame, uptime_ms: u64) -> Rectangle {
    let mut b = Buf::new();
    fmt_uptime(&mut b, uptime_ms);
    value(fb, ROW_UPTIME, b.as_str(), AMBER)
}

/// Redraw only the frame counter field; returns the rectangle written.
pub fn render_frames(fb: &mut Frame, frames: u32) -> Rectangle {
    let mut b = Buf::new();
    let _ = write!(b, "{}", frames);
    value(fb, ROW_FRAMES, b.as_str(), TEXT)
}
