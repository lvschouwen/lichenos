//! The Lichen OS v3 status screen (#684 stage 6). Pure: the kernel measures, this lays out and formats. A value the
//! kernel does not have is `None` and shows as "n/a"; nothing is invented here.
//!
//! The screen is static chrome (wordmark, labels, rule) plus `FIELDS` value cells. `fields` turns a `Status` into
//! the cells' text; the kernel keeps the last text it drew and redraws only the cells whose text changed
//! (`render_field`), each pixel of a cell written once (the text is padded to the cell, never cleared first), so a
//! cell scanned out mid-update shows old and new text for one frame, never a blank.
use crate::frame::{HEIGHT, WIDTH};
use core::fmt::Write;
use embedded_graphics::{
    geometry::OriginDimensions,
    mono_font::{ascii::FONT_10X20, MonoTextStyleBuilder},
    pixelcolor::Rgb565,
    prelude::*,
    primitives::{PrimitiveStyle, Rectangle},
    text::{Baseline, Text},
    Pixel,
};

// The brand palette (firmware theme.h: THEME_BG #101820, THEME_TEXT, THEME_DIM, THEME_AMBER, THEME_TEAL) in RGB565.
pub const BG: Rgb565 = Rgb565::new(2, 6, 4);
pub const TEXT: Rgb565 = Rgb565::new(30, 60, 30);
pub const DIM: Rgb565 = Rgb565::new(16, 36, 20);
pub const AMBER: Rgb565 = Rgb565::new(30, 45, 0);
pub const TEAL: Rgb565 = Rgb565::new(7, 48, 22);
const RULE: Rgb565 = Rgb565::new(5, 14, 9);

const CH_W: i32 = 10;
const CH_H: i32 = 20;
const LABEL_X: i32 = 60;
const VALUE_X: i32 = 230;
const ROW0: i32 = 232;
const ROW_H: i32 = 34;
/// Characters of a value cell: from `VALUE_X` to a 30 px right margin.
const ROW_CHARS: usize = ((WIDTH as i32 - VALUE_X - 30) / CH_W) as usize;
/// The uptime: large, amber, under the rows (x and y multiples of its scale).
const UPTIME_X: i32 = 228;
const UPTIME_Y: i32 = 568;
const UPTIME_SCALE: i32 = 4;
const UPTIME_CHARS: usize = 10;

/// The row labels, top to bottom; the uptime cell follows them.
const LABELS: [&str; ROWS] = ["Build", "Boot", "CPU", "PSRAM", "App memory", "Apps", "Display", "Frames", "Last crash"];
pub const ROWS: usize = 9;
/// Value cells: the rows, then the uptime.
pub const FIELDS: usize = ROWS + 1;
/// The longest text a cell holds.
pub const FIELD_MAX: usize = ROW_CHARS;

/// How the stage handed over (BootInfo, #615).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boot {
    /// No BootInfo: the load-ram dev path.
    LoadRam,
    /// A BootInfo that did not validate.
    Invalid,
    /// The stage booted `slot`, with its SAFE and TRIAL flags.
    Stage { slot: u8, safe: bool, trial: bool },
}

/// The stored crash record (kcore `crash::Record`), as far as the screen shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crash<'a> {
    pub kind: &'a str,
    pub core: u8,
    pub code: u8,
    pub epc: u32,
    /// Crash resets in a row.
    pub count: u8,
}

/// What the kernel knows. `None`: not measured on this build, shown as "n/a".
#[derive(Clone, Copy, Debug)]
pub struct Status<'a> {
    pub build: &'a str,
    pub boot: Boot,
    pub cpu_mhz: Option<u32>,
    pub psram_bytes: Option<u32>,
    /// PSRAM held by apps: (blocks, bytes).
    pub app_mem: Option<(u32, u32)>,
    /// Apps on core 1: (running, started at boot).
    pub apps: Option<(u32, u32)>,
    /// The scan-out rate measured at bring-up, frames per second x 100.
    pub fps_x100: Option<u32>,
    /// Frames scanned out since the display came up.
    pub frames: Option<u32>,
    /// The last crash; None: no record.
    pub crash: Option<Crash<'a>>,
    pub uptime_ms: u64,
}

/// One cell's text: fixed, on the stack. Past `FIELD_MAX` it is cut; a non-ASCII or control character shows as '?'.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Field {
    b: [u8; FIELD_MAX],
    n: usize,
    tone: Tone,
}

/// How a cell is coloured: set where its text is made, so drawing needs no string search.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tone {
    Text,
    /// "n/a": dimmed.
    Missing,
    /// Worth a look (a SAFE boot, a crash record): amber.
    Notice,
}

impl Write for Field {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for ch in s.chars() {
            if self.n < FIELD_MAX {
                self.b[self.n] = if ch.is_ascii() && !ch.is_ascii_control() { ch as u8 } else { b'?' };
                self.n += 1;
            }
        }
        Ok(())
    }
}

impl Field {
    /// Nothing (all zero, so a static of fields stays in .bss).
    pub const EMPTY: Field = Field { b: [0; FIELD_MAX], n: 0, tone: Tone::Text };
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.b[..self.n]).unwrap_or("")
    }
}

impl core::fmt::Debug for Field {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

/// `f` written into a fresh field.
fn field(f: impl FnOnce(&mut Field) -> core::fmt::Result) -> Field {
    let mut x = Field::EMPTY;
    let _ = f(&mut x);
    x
}

fn notice(mut f: Field, on: bool) -> Field {
    if on {
        f.tone = Tone::Notice;
    }
    f
}

const NA: &str = "n/a";

/// The cells' text for `s`, in `LABELS` order, then the uptime.
pub fn fields(s: &Status) -> [Field; FIELDS] {
    [
        field(|f| f.write_str(s.build)),
        notice(
            field(|f| match s.boot {
                Boot::LoadRam => f.write_str("load-ram (no BootInfo)"),
                Boot::Invalid => f.write_str("BootInfo invalid"),
                Boot::Stage { slot, safe, trial } => {
                    write!(f, "slot {slot}{}{}", if trial { ", trial" } else { "" }, if safe { ", SAFE" } else { "" })
                }
            }),
            matches!(s.boot, Boot::Stage { safe: true, .. }),
        ),
        field(|f| opt(f, s.cpu_mhz, |f, m| write!(f, "{m} MHz"))),
        field(|f| opt(f, s.psram_bytes, |f, b| write!(f, "{} MiB", b >> 20))),
        field(|f| opt(f, s.app_mem, |f, (n, b)| write!(f, "{n} blocks, {} KiB", b >> 10))),
        field(|f| opt(f, s.apps, |f, (r, n)| write!(f, "{r} running on core 1 ({n} started)"))),
        field(|f| opt(f, s.fps_x100, |f, x| write!(f, "{}.{:02} fps at bring-up", x / 100, x % 100))),
        field(|f| opt(f, s.frames, |f, n| write!(f, "{n}"))),
        notice(
            field(|f| match s.crash {
                None => f.write_str("none"),
                // the stage's RWDT record has no core or pc of its own (kcore `Record::kind_name`, review-696-d2 L1)
                Some(c) if c.kind == "rwdt" => write!(f, "rwdt x{}", c.count),
                Some(c) => write!(f, "{} core {} code {} pc {:#010x} x{}", c.kind, c.core, c.code, c.epc, c.count),
            }),
            s.crash.is_some(),
        ),
        field(|f| uptime(f, s.uptime_ms)),
    ]
}

fn opt<T>(f: &mut Field, v: Option<T>, w: impl FnOnce(&mut Field, T) -> core::fmt::Result) -> core::fmt::Result {
    match v {
        Some(v) => w(f, v),
        None => {
            f.tone = Tone::Missing;
            f.write_str(NA)
        }
    }
}

/// h:mm:ss, the hours unbounded.
fn uptime(f: &mut Field, ms: u64) -> core::fmt::Result {
    let s = ms / 1000;
    write!(f, "{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// The rectangle of cell `i` (`FIELDS` and up: an empty rectangle).
pub fn field_rect(i: usize) -> Rectangle {
    let (x, y, scale, chars) = cell(i);
    Rectangle::new(Point::new(x, y), Size::new((chars as i32 * CH_W * scale) as u32, (CH_H * scale) as u32))
}

/// Cell `i`'s (x, y, scale, characters).
fn cell(i: usize) -> (i32, i32, i32, usize) {
    match i {
        _ if i < ROWS => (VALUE_X, ROW0 + i as i32 * ROW_H, 1, ROW_CHARS),
        ROWS => (UPTIME_X, UPTIME_Y, UPTIME_SCALE, UPTIME_CHARS),
        _ => (0, 0, 0, 0),
    }
}

fn colour(i: usize, f: &Field) -> Rgb565 {
    match (i, f.tone) {
        (ROWS, _) | (_, Tone::Notice) => AMBER,
        (_, Tone::Missing) => DIM,
        _ => TEXT,
    }
}

/// Draw cell `i` with `f`, padded with spaces to the cell: every pixel of the cell is written once, nothing outside
/// it. Returns the cell's rectangle (empty for an `i` past `FIELDS`).
pub fn render_field(fb: &mut impl Target, i: usize, f: &Field) -> Rectangle {
    let (x, y, scale, chars) = cell(i);
    if scale == 0 {
        return field_rect(i);
    }
    let mut padded = *f;
    padded.n = chars.min(FIELD_MAX);
    padded.b[f.n.min(padded.n)..padded.n].fill(b' ');
    text(fb, padded.as_str(), x, y, scale as u32, colour(i, f), BG);
    field_rect(i)
}

/// Full redraw: background, the wordmark and its mark, the labels, every cell.
pub fn render_screen(fb: &mut impl Target, s: &Status) {
    fill(fb, Rectangle::new(Point::zero(), Size::new(WIDTH, HEIGHT)), BG);
    wordmark(fb);
    fill(fb, Rectangle::new(Point::new(LABEL_X, 212), Size::new(WIDTH - 2 * LABEL_X as u32, 2)), RULE);
    for (i, l) in LABELS.iter().enumerate() {
        text(fb, l, LABEL_X, ROW0 + i as i32 * ROW_H, 1, DIM, BG);
    }
    text(fb, "Uptime", LABEL_X, UPTIME_Y + (CH_H * UPTIME_SCALE - CH_H) / 2, 1, DIM, BG);
    for (i, f) in fields(s).iter().enumerate() {
        render_field(fb, i, f);
    }
}

/// "lichen" (the logo wordmark is lowercase) in teal, "OS v3" in amber, "First Light" under it, and the
/// symbiosis mark: amber nodes (the P4) and teal nodes (the C6) woven into one mesh.
fn wordmark(fb: &mut impl Target) {
    text(fb, "lichen", LABEL_X, 40, 5, TEAL, BG);
    text(fb, "OS v3", LABEL_X + 6 * CH_W * 5 + 20, 100, 2, AMBER, BG);
    text(fb, "First Light", LABEL_X, 150, 2, DIM, BG);
    // Threads first, nodes over them.
    for &(x, y, w, h, c) in &[
        (548, 64, 104, 4, TEAL),
        (548, 64, 4, 104, AMBER),
        (648, 64, 4, 104, TEAL),
        (548, 164, 104, 4, AMBER),
        (598, 64, 4, 104, AMBER),
        (548, 114, 104, 4, TEAL),
    ] {
        fill(fb, Rectangle::new(Point::new(x, y), Size::new(w, h)), c);
    }
    for &(x, y, c) in &[(540, 56, AMBER), (640, 56, TEAL), (590, 106, AMBER), (540, 156, TEAL), (640, 156, AMBER)] {
        fill(fb, Rectangle::new(Point::new(x, y), Size::new(20, 20)), c);
    }
}

/// The refresh period: the uptime's second.
pub const PERIOD_MS: u64 = 1_000;

/// When the kernel formats the fields and which cell it draws (#684 stage 6), so its loop holds no decisions: due
/// on whole seconds of uptime (a late poll never makes the clock skip a second), changed cells queued, one drawn
/// per poll. No scan-position wait: the DW-GDMA's block progress does not move in reload mode (bench, 2026-12-03),
/// so a cell update may tear for one frame (single buffer, accepted for stage 6). All zero at rest (`.bss`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Refresh {
    next_ms: u64,
    pending: u32,
}

impl Refresh {
    pub const fn new() -> Self {
        Refresh { next_ms: 0, pending: 0 }
    }
    /// Time to format the fields again? Then the next one is the next whole second after `now_ms`.
    pub fn due(&mut self, now_ms: u64) -> bool {
        if now_ms < self.next_ms {
            return false;
        }
        self.next_ms = (now_ms / PERIOD_MS + 1) * PERIOD_MS;
        true
    }
    /// Queue every cell whose text differs.
    pub fn changed(&mut self, old: &[Field; FIELDS], new: &[Field; FIELDS]) {
        for (i, (a, b)) in old.iter().zip(new.iter()).enumerate() {
            if a != b {
                self.pending |= 1 << i;
            }
        }
    }
    /// The lowest queued cell, taken off the queue; None when nothing is queued.
    pub fn next_cell(&mut self) -> Option<usize> {
        if self.pending == 0 {
            return None;
        }
        let i = self.pending.trailing_zeros() as usize;
        self.pending &= !(1 << i);
        Some(i)
    }
}

/// Draws through a DrawTarget at an integer pixel scale (the built-in fonts have one size).
struct Scaled<'a, D> {
    fb: &'a mut D,
    scale: u32,
}

impl<D> OriginDimensions for Scaled<'_, D> {
    fn size(&self) -> Size {
        Size::new(WIDTH / self.scale, HEIGHT / self.scale)
    }
}

impl<D: DrawTarget<Color = Rgb565>> DrawTarget for Scaled<'_, D> {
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

/// Every drawing function takes any RGB565 target: a bare `Frame` at boot, the kernel's `FrameMut` at runtime.
pub trait Target: DrawTarget<Color = Rgb565> {}
impl<D: DrawTarget<Color = Rgb565>> Target for D {}

fn fill(fb: &mut impl Target, r: Rectangle, c: Rgb565) {
    let _ = r.into_styled(PrimitiveStyle::with_fill(c)).draw(fb);
}

/// Text at pixel `(x, y)` (top-left), `scale` times the 10x20 font, on `bg`. `x` and `y` are multiples of `scale`
/// for an exact position (they are divided by it).
pub(crate) fn text(fb: &mut impl Target, s: &str, x: i32, y: i32, scale: u32, fg: Rgb565, bg: Rgb565) {
    let st = MonoTextStyleBuilder::new().font(&FONT_10X20).text_color(fg).background_color(bg).build();
    let mut t = Scaled { fb, scale };
    let at = Point::new(x / scale as i32, y / scale as i32);
    let _ = Text::with_baseline(s, at, st, Baseline::Top).draw(&mut t);
}
