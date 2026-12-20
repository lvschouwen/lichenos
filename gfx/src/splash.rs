//! The boot splash (#846): the poster-wall look (#652, direction A) with the lowercase `lichen` wordmark big on a sun
//! card, a chunky segmented progress bar (one segment per boot step) and one line naming the step in progress.
//! Pure, like the rest of this crate: the kernel observes the boot and feeds `Splash::observe`; `Splash::take` says
//! which part of the screen to draw next (the whole frame once, then one bar segment or the label), so a step costs a
//! few small partial redraws and never a full frame.
//!
//! Steps are what the kernel observed, never a timer: step 0 is "display up", then one per system-table entry in
//! table order (more than `STEPS_MAX - 2` share the last one), then "home's first frame". A step that failed for good,
//! or a boot that outlasts `LIMIT_MS`, is a `Verdict::Failed` naming the step: the kernel then draws the diagnostics
//! frame (`render_failed` over the status screen) instead of hanging on the splash.
use crate::frame::{HEIGHT, WIDTH};
use crate::palette::{Mode, Palette};
use crate::status::{fill, text};
use crate::text::Target;
use embedded_graphics::{prelude::*, primitives::Rectangle};

/// The most steps the bar shows (display, the table's entries, home).
pub const STEPS_MAX: usize = 16;
/// Characters of the step line (scale 2 across the card's width).
pub const LABEL_MAX: usize = 32;
/// The longest step name kept for the failure line.
pub const NAME_MAX: usize = 22;
/// The splash gives up after this long without home's first frame: a service that does not come up within its bound.
pub const LIMIT_MS: u64 = 20_000;

// The colours come from the system palette (`palette.rs`, #926): dark by default, the poster-wall cream sheet in light.
fn pal() -> &'static crate::palette::Palette {
    crate::palette::palette()
}

const MARGIN: i32 = 36;
const CARD_H: u32 = 432;
const SHADOW: i32 = 12;
const BORDER: u32 = 6;
const WORD: &str = "lichen";
const WORD_SCALE: u32 = 9;
const BAR_Y: i32 = 516;
const BAR_H: u32 = 48;
const GAP: u32 = 8;
const SEG_BORDER: u32 = 4;
const LABEL_Y: i32 = 594;
const LABEL_SCALE: u32 = 2;
const BUILD_Y: i32 = 676;
const BAR_W: u32 = WIDTH - 2 * MARGIN as u32;
/// The diagnostics frame's step line sits where the status screen says "First Light".
const FAIL_X: i32 = 60;
const FAIL_Y: i32 = 150;

/// What the supervisor says about one table entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prog {
    /// Not up yet.
    Wait,
    Up,
    /// Down for good this boot.
    Failed,
}

/// One bar segment's look. `Todo` is zero so a static of segments stays in `.bss`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Seg {
    #[default]
    Todo = 0,
    Active,
    Done,
}

/// What `observe` concluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Going,
    /// Step `i` failed for good, or the boot timed out while it was the one in progress (`Splash::failed_name`).
    Failed(usize),
}

/// The next part of the screen to draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Draw {
    /// Everything (once): sheet, card, wordmark, the empty bar, the build id, the line.
    Frame,
    Segment(usize, Seg),
    Label,
}

/// How one step of the splash's cold entry ended, for the console (`console_line`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Drawn; the splash goes on.
    Keep,
    /// gfx took the screen.
    Over,
    /// A step failed: the diagnostics frame has the name.
    Failed,
    /// The screen cannot be drawn on: the old screens take over.
    GiveUp,
    /// The cold entry is not in the install (#851): the splash never started.
    Missing,
}

/// The splash's running state after `o`, and the console line to print, if any (#851): said once at the start and once
/// at the end, never per frame, so a prod boot can be checked from serial without looking at the glass.
pub const fn console_line(was_on: bool, o: Outcome) -> (bool, Option<&'static str>) {
    match (was_on, o) {
        (false, Outcome::Keep) => (true, Some("kernel: boot splash on")),
        (true, Outcome::Keep) => (true, None),
        (true, Outcome::Over) => (false, Some("kernel: boot splash over: gfx has the screen")),
        (_, Outcome::Failed) => (false, Some("kernel: boot splash: a step failed, diagnostics frame")),
        (_, Outcome::GiveUp) => (false, Some("kernel: boot splash gave up: the screen cannot be drawn on")),
        (false, Outcome::Missing) => (false, Some("kernel: boot splash: its cold entry is not installed")),
        (_, _) => (false, None),
    }
}

/// The splash's model: what the steps are now and what the glass shows. All zero at rest (`.bss`).
pub struct Splash {
    n: u8,
    drawn: bool,
    label_dirty: bool,
    label_n: u8,
    fail_n: u8,
    want: [Seg; STEPS_MAX],
    shown: [Seg; STEPS_MAX],
    label: [u8; LABEL_MAX],
    fail: [u8; NAME_MAX],
    since_ms: u64,
    /// The palette mode at `begin`, kept for the whole splash.
    mode: Mode,
}

impl Splash {
    pub const fn new() -> Self {
        Splash {
            n: 0,
            drawn: false,
            label_dirty: false,
            label_n: 0,
            fail_n: 0,
            want: [Seg::Todo; STEPS_MAX],
            shown: [Seg::Todo; STEPS_MAX],
            label: [0; LABEL_MAX],
            fail: [0; NAME_MAX],
            since_ms: 0,
            mode: Mode::Dark,
        }
    }

    /// The display is up: `entries` table entries make the steps in between. Step 0 is done at once.
    #[inline(always)]
    pub fn begin(&mut self, entries: usize, now_ms: u64) {
        *self = Splash::new();
        self.n = (entries.min(STEPS_MAX - 2) + 2) as u8;
        self.since_ms = now_ms;
        self.mode = crate::palette::mode();
        self.want[0] = Seg::Done;
        self.set_label(&["display up"]);
    }

    #[inline(always)]
    pub fn steps(&self) -> usize {
        self.n as usize
    }

    /// The step that table entry `j` belongs to.
    #[inline(always)]
    fn step_of(&self, j: usize) -> usize {
        (1 + j).min(self.steps().saturating_sub(2))
    }

    /// Take what the kernel sees now: every entry's name and state in table order, and whether gfx owns the screen
    /// (home's first frame). Updates the bar and the line, and says whether the boot is still going.
    #[inline(always)]
    pub fn observe<'a>(
        &mut self,
        entries: impl Iterator<Item = (&'a str, Prog)>,
        handed_over: bool,
        now_ms: u64,
    ) -> Verdict {
        let n = self.steps();
        if n == 0 {
            return Verdict::Going;
        }
        let late = now_ms.saturating_sub(self.since_ms) > LIMIT_MS;
        let mut waiting: Option<(usize, &str)> = None;
        let mut next = [Seg::Todo; STEPS_MAX];
        next[0] = Seg::Done;
        for s in next.iter_mut().take(n - 1).skip(1) {
            *s = Seg::Done;
        }
        for (j, (name, p)) in entries.enumerate() {
            let i = self.step_of(j);
            match p {
                Prog::Failed => return self.fail_at(i, name),
                Prog::Up => {}
                Prog::Wait => {
                    next[i] = Seg::Todo;
                    waiting.get_or_insert((i, name));
                }
            }
        }
        // the first step still waiting is the one in progress; with none, it is home's frame
        let (cur, name) = waiting.unwrap_or((n - 1, "home"));
        if late && !handed_over {
            return self.fail_at(cur, name);
        }
        if handed_over {
            next[n - 1] = Seg::Done;
        } else {
            next[cur] = Seg::Active;
        }
        self.want[..n].copy_from_slice(&next[..n]);
        if handed_over {
            self.set_label(&["ready"]);
        } else if waiting.is_some() {
            self.set_label(&["starting ", name]);
        } else {
            self.set_label(&["opening home"]);
        }
        Verdict::Going
    }

    #[inline(always)]
    fn fail_at(&mut self, step: usize, name: &str) -> Verdict {
        self.fail_n = join(&mut self.fail, &[name]) as u8;
        Verdict::Failed(step)
    }

    /// The name of the step `observe` found failed.
    #[inline(always)]
    pub fn failed_name(&self) -> &str {
        core::str::from_utf8(&self.fail[..self.fail_n as usize]).unwrap_or("")
    }

    /// The line under the bar.
    #[inline(always)]
    pub fn label(&self) -> &str {
        core::str::from_utf8(&self.label[..self.label_n as usize]).unwrap_or("")
    }

    #[inline(always)]
    fn set_label(&mut self, parts: &[&str]) {
        let mut old = [0u8; LABEL_MAX];
        old.copy_from_slice(&self.label);
        let n = join(&mut self.label, parts);
        self.label[n..].fill(0);
        if self.label != old {
            self.label_dirty = true;
        }
        self.label_n = n as u8;
    }

    /// The next part to draw, taken off the queue: the frame first, then segments in order, then the line.
    #[inline(always)]
    pub fn take(&mut self) -> Option<Draw> {
        let n = self.steps();
        if n == 0 {
            return None;
        }
        if !self.drawn {
            self.drawn = true;
            // the frame carries the empty bar and the line as they are; later changes follow as partial redraws
            self.label_dirty = false;
            self.shown = [Seg::Todo; STEPS_MAX];
            return Some(Draw::Frame);
        }
        if let Some(i) = (0..n).find(|&i| self.want[i] != self.shown[i]) {
            self.shown[i] = self.want[i];
            return Some(Draw::Segment(i, self.want[i]));
        }
        if self.label_dirty {
            self.label_dirty = false;
            return Some(Draw::Label);
        }
        None
    }
}

impl Default for Splash {
    fn default() -> Self {
        Self::new()
    }
}

/// `parts` joined into `buf` (cut at its end; non-ASCII shows as '?'); the length. No `fmt`: this runs from cold code,
/// and the formatting machinery would stay resident.
#[inline(always)]
fn join(buf: &mut [u8], parts: &[&str]) -> usize {
    let mut n = 0;
    for ch in parts.iter().flat_map(|p| p.chars()) {
        if n < buf.len() {
            buf[n] = if ch.is_ascii_graphic() || ch == ' ' { ch as u8 } else { b'?' };
            n += 1;
        }
    }
    n
}

fn rect(x: i32, y: i32, w: u32, h: u32) -> Rectangle {
    Rectangle::new(Point::new(x, y), Size::new(w, h))
}

/// Segment `i` of `n`: equal widths, `GAP` apart, the row centred in the bar's span.
#[inline(always)]
pub fn segment_rect(n: usize, i: usize) -> Rectangle {
    let n = n.clamp(1, STEPS_MAX) as u32;
    let w = (BAR_W - GAP * (n - 1)) / n;
    let used = w * n + GAP * (n - 1);
    let x0 = MARGIN + ((BAR_W - used) / 2) as i32;
    rect(x0 + i as i32 * (w + GAP) as i32, BAR_Y, w, BAR_H)
}

/// The step line's rectangle.
#[inline(always)]
pub fn label_rect() -> Rectangle {
    rect(MARGIN, LABEL_Y, LABEL_MAX as u32 * 10 * LABEL_SCALE, 20 * LABEL_SCALE)
}

/// The whole splash with every segment empty and the line "display up"; `build` small in the bottom corner.
#[inline(always)]
pub fn render_frame(fb: &mut impl Target, build: &str) {
    render_frame_in(fb, pal(), build);
}

#[inline(always)]
fn render_frame_in(fb: &mut impl Target, p: &Palette, build: &str) {
    fill(fb, rect(0, 0, WIDTH, HEIGHT), p.bg);
    let card_w = WIDTH - 2 * MARGIN as u32;
    // hard shadow, ink border, sun card (ui-standard: no blur)
    fill(fb, rect(MARGIN + SHADOW, MARGIN + SHADOW, card_w, CARD_H), p.ink);
    fill(fb, rect(MARGIN, MARGIN, card_w, CARD_H), p.ink);
    fill(fb, rect(MARGIN + BORDER as i32, MARGIN + BORDER as i32, card_w - 2 * BORDER, CARD_H - 2 * BORDER), p.sun);
    let w = WORD.len() as i32 * 10 * WORD_SCALE as i32;
    let x = (WIDTH as i32 - w) / 2 / WORD_SCALE as i32 * WORD_SCALE as i32;
    let y = (MARGIN + (CARD_H as i32 - 20 * WORD_SCALE as i32) / 2) / WORD_SCALE as i32 * WORD_SCALE as i32;
    text(fb, WORD, x, y, WORD_SCALE, p.on_hue, p.sun);
    // the font is 10 px per character, no spacing
    let bw = build.len() as i32 * 10;
    text(fb, build, WIDTH as i32 - MARGIN - bw, BUILD_Y, 1, p.dim, p.bg);
}

/// The bar of `n` segments, empty (called after `render_frame` with the step count).
#[inline(always)]
pub fn render_bar(fb: &mut impl Target, n: usize) {
    render_bar_in(fb, pal(), n);
}

#[inline(always)]
fn render_bar_in(fb: &mut impl Target, p: &Palette, n: usize) {
    for i in 0..n {
        render_segment_in(fb, p, n, i, Seg::Todo);
    }
}

/// Segment `i` of `n` in state `s`: ink border, a fill that says the state.
#[inline(always)]
pub fn render_segment(fb: &mut impl Target, n: usize, i: usize, s: Seg) -> Rectangle {
    render_segment_in(fb, pal(), n, i, s)
}

#[inline(always)]
fn render_segment_in(fb: &mut impl Target, p: &Palette, n: usize, i: usize, s: Seg) -> Rectangle {
    let r = segment_rect(n, i);
    let inner = match s {
        Seg::Todo => p.paper,
        Seg::Active => p.sky,
        Seg::Done => p.coral,
    };
    let b = SEG_BORDER;
    fill(fb, r, p.ink);
    let sz = r.size;
    fill(fb, rect(r.top_left.x + b as i32, r.top_left.y + b as i32, sz.width - 2 * b, sz.height - 2 * b), inner);
    r
}

/// The step line, padded with spaces over its whole cell (every pixel written once, never blanked first).
#[inline(always)]
pub fn render_label(fb: &mut impl Target, s: &str) -> Rectangle {
    render_label_in(fb, pal(), s)
}

#[inline(always)]
fn render_label_in(fb: &mut impl Target, p: &Palette, s: &str) -> Rectangle {
    let mut buf = [b' '; LABEL_MAX];
    let n = s.len().min(LABEL_MAX);
    buf[..n].copy_from_slice(&s.as_bytes()[..n]);
    text(fb, core::str::from_utf8(&buf).unwrap_or(""), MARGIN, LABEL_Y, LABEL_SCALE, p.ink, p.bg);
    label_rect()
}

/// Draw `d` for `s` (`render_frame` and the bar as one for `Draw::Frame`); returns the rectangle written.
#[inline(always)]
pub fn render(fb: &mut impl Target, s: &Splash, d: Draw, build: &str) -> Rectangle {
    // the palette latched at `begin`: one splash never mixes the two sets, whenever the stored theme loads (#926)
    let p = s.mode.palette();
    match d {
        Draw::Frame => {
            render_frame_in(fb, p, build);
            render_bar_in(fb, p, s.steps());
            render_label_in(fb, p, s.label());
            rect(0, 0, WIDTH, HEIGHT)
        }
        Draw::Segment(i, g) => render_segment_in(fb, p, s.steps(), i, g),
        Draw::Label => render_label_in(fb, p, s.label()),
    }
}

/// The diagnostics frame's mark of a failed boot step: "failed: <name>" in amber-on-dark where the status screen says
/// "First Light" (drawn over `render_screen`).
pub fn render_failed(fb: &mut impl Target, name: &str) {
    const HEAD: &[u8] = b"failed: ";
    let mut buf = [b' '; 30];
    buf[..HEAD.len()].copy_from_slice(HEAD);
    for (d, ch) in buf[HEAD.len()..].iter_mut().zip(name.bytes()) {
        *d = if ch.is_ascii_graphic() { ch } else { b'?' };
    }
    let line = core::str::from_utf8(&buf).unwrap_or("");
    text(fb, line, FAIL_X, FAIL_Y, 2, pal().sun_text, pal().bg);
}
