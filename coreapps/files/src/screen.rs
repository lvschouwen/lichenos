//! The Files screen (docs/ui-standard.md R1 heading names the folder, R2 the name is never cut before its value, R3 a
//! delete asks first and a refusal says why, R5 a notice ends with the next key and a long wait says how far it is, R6 one
//! pinned hint, R10 every key shows something, R11 an empty folder and a missing card say what to do).
use crate::check::{words, Step};
use crate::listing::{fit, ROWS};
use crate::model::{is_text, press_of, view_lines, FilePort, Files, FilesError, Mode, Press, Room, LINES, ROOT};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{visible_rows, Hue, Key, Rect, Scroll, State, Surface, TextSize, Ui, NOTE_H, SHADOW};

const MARGIN: i32 = 36;
const ROW_H: i32 = 48;
const LINE_H: i32 = 26;
/// The body font's character.
const CHAR_W: i32 = 10;
/// Where a page begins below its heading.
const TOP: i32 = 130;
pub const BROWSE_HINT: &str = "Up and Down: choose. Enter: open. Delete: delete. Back: up.";
/// A folder with more rows than the screen.
pub const LONG_HINT: &str = "Left, Right: a page. Enter: open. Delete: delete. Back: up.";
pub const READING_HINT: &str = "Back: stop.";
/// The top folder's: the check is of the whole card.
pub const TOP_HINT: &str = "Enter: open. Delete: delete. C: check card. Back: leave.";
pub const CHECK_HINT: &str = "Enter: check. Back: close.";
pub const RUNNING_HINT: &str = "Enter or Back: stop.";
pub const OVER_HINT: &str = "Enter or Back: close.";
/// What the top folder says of a card that is marked "not closed".
pub const UNCLOSED: (&str, &str) =
    ("Not closed properly", "The badge lost power while it wrote to this card. Press C to check the card for damage.");
pub const VIEW_HINT: &str = "Up and Down: scroll. Left, Right: a page. Back: close.";

/// How often the folder is looked at while the app is open (a card can come or go, another app can write)...
const LOOK_US: u64 = 3_000_000;
/// ...but a folder that takes long gets this many times as long a rest as its reading took.
const REST: u64 = 20;
/// How often a running card check is asked how far it is.
const CHECK_US: u64 = 500_000;
/// A folder that is not read after this time says so, and how far it is, this often.
const SLOW_US: u64 = 300_000;
/// After a key the folder is left alone for this long: looking at it is for a person who only watches.
const QUIET_US: u64 = 1_000_000;
/// Key presses that wait (the input queue is 16).
const HELD: usize = 32;

/// A size in words: bytes under 1 KiB, KiB under 1 MiB, then MiB; with a tenth under 10.
pub fn size_text(size: u64) -> Line {
    let mut l = Line::new();
    let (parts, unit) = if size < 1 << 20 { (size, "KiB") } else { (size >> 10, "MiB") };
    let (whole, tenth) = (parts >> 10, ((parts as u32 & 1023) * 10) >> 10);
    let _ = match whole {
        0 => write!(l, "{size} B"),
        1..=9 if tenth > 0 => write!(l, "{whole}.{tenth} {unit}"),
        _ => write!(l, "{whole} {unit}"),
    };
    l
}

/// The folder as the heading's subject: the path below the card, `Card` at the top.
pub fn subject(path: &str) -> &str {
    match path.strip_prefix(ROOT) {
        Some("") | None => "Card",
        Some(rest) => rest,
    }
}

/// What an empty or unreadable folder says (R11).
fn note(err: Option<FilesError>, at: usize, all: usize, rows: usize) -> Line {
    let mut l = Line::new();
    let _ = match err {
        Some(FilesError::Unavailable) => l.write_str("No SD card, or it is not readable: insert one."),
        Some(FilesError::Busy) => l.write_str("The card is in use. This page tries again by itself."),
        Some(_) => l.write_str("This folder cannot be read."),
        None if all == 0 => l.write_str("This folder is empty."),
        None if all > rows => write!(l, "{} of {all}", at + 1),
        None => Ok(()),
    };
    l
}

/// What `turn` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Turn {
    /// There is something new to draw.
    pub draw: bool,
    /// The person left the app.
    pub exit: bool,
    pub next: Next,
}

/// When the app calls `turn` again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// At once: there is more to do.
    Now,
    /// At this time of the monotonic clock, or when something happens.
    At(u64),
    /// When something happens.
    Event,
}

pub struct FilesScreen<'a, P: FilePort> {
    files: Files<'a, P>,
    ui: State,
    scroll: Scroll,
    /// Rows the last frame had room for.
    rows: usize,
    /// Left or Right: the row of the screen on which the focus stays while the page turns.
    turned: Option<usize>,
    keys: [u16; HELD],
    n: usize,
    /// The app got the screen: draw, whatever happened. And whether another app has it now.
    fresh: bool,
    away: bool,
    /// When the folder is looked at next, when the one that is being read was begun, and when the screen next says so.
    look: u64,
    began: Option<u64>,
    say: u64,
}

impl<'a, P: FilePort> FilesScreen<'a, P> {
    pub fn new(port: P, room: &'a mut Room) -> Self {
        FilesScreen {
            files: Files::new(port, room),
            ui: State::new(),
            scroll: Scroll::default(),
            rows: 1,
            turned: None,
            keys: [0; HELD],
            n: 0,
            fresh: false,
            away: false,
            look: 0,
            began: None,
            say: 0,
        }
    }
    pub fn files(&self) -> &Files<'a, P> {
        &self.files
    }
    /// The card under the app, for a test that changes it.
    #[doc(hidden)]
    pub fn port_mut<T>(&mut self, f: impl FnOnce(&mut P) -> T) -> T {
        self.files.port_mut(f)
    }

    /// A key went down.
    pub fn key(&mut self, code: u16) {
        if let Some(slot) = self.keys.get_mut(self.n) {
            *slot = code;
            self.n += 1;
        }
    }

    /// The app got the screen (back): it is drawn again, and the folder looked at.
    pub fn refocus(&mut self) {
        self.ui.invalidate();
        self.fresh = true;
        self.away = false;
        self.look = 0;
    }
    /// Another app got the screen: the folder is not looked at until this one has it again.
    pub fn leave(&mut self) {
        self.away = true;
    }

    /// One piece of work at `now` (microseconds of the monotonic clock): the keys that wait, or a part of the folder.
    pub fn turn(&mut self, now: u64) -> Turn {
        let mut exit = false;
        let mut draw = false;
        if self.files.building() {
            // Back leaves a folder that takes long; every other key is for the list that is not there yet
            if self.keys[..self.n].iter().any(|k| press_of(*k) == Some(Press::Key(Key::Back))) {
                self.n = 0;
                exit = self.press(Press::Key(Key::Back));
                self.began = None;
            } else {
                if self.n > 0 {
                    self.files.hurry();
                }
                draw = self.read_on(now);
            }
        } else if self.n > 0 {
            let mut done = 0;
            while done < self.n && !exit && !self.files.building() {
                if let Some(p) = press_of(self.keys[done]) {
                    exit = self.press(p);
                }
                done += 1;
            }
            self.keys.copy_within(done..self.n, 0);
            self.n -= done;
            self.began = None;
            // a list that is read now is drawn when it is there
            draw = !self.files.building();
            self.look = match self.files.check().running() {
                true => self.look.min(now + CHECK_US),
                false => self.look.max(now + QUIET_US),
            };
        } else if self.files.busy() {
            draw = self.read_on(now);
        } else if now >= self.look && !self.away {
            draw = self.files.tick();
            self.look = now + self.pause();
        }
        draw |= core::mem::take(&mut self.fresh) && !self.files.building();
        let next = match self.n > 0 || self.files.busy() {
            true => Next::Now,
            false if self.away => Next::Event,
            false => Next::At(self.look),
        };
        Turn { draw, exit, next }
    }

    fn pause(&self) -> u64 {
        if self.files.check().running() {
            CHECK_US
        } else {
            LOOK_US
        }
    }

    fn read_on(&mut self, now: u64) -> bool {
        let began = *self.began.get_or_insert_with(|| {
            self.say = now + SLOW_US;
            now
        });
        let news = self.files.work();
        if !self.files.busy() {
            self.began = None;
            self.look = now + LOOK_US.max(REST * (now - began));
        } else if self.files.waited_for().is_some() && now >= self.say {
            self.say = now + SLOW_US;
            return true;
        }
        news
    }

    fn press(&mut self, p: Press) -> bool {
        let page = self.rows as isize;
        let by = match (self.files.mode(), p) {
            (Mode::Browse, Press::Key(Key::Left)) => -page,
            (Mode::Browse, Press::Key(Key::Right)) => page,
            _ => {
                self.turned = None;
                return self.files.press(p);
            }
        };
        // more than one before the next frame: the focus stays on the row where that frame had it
        self.turned = self.turned.or(Some(self.files.focus().saturating_sub(self.scroll.top)));
        self.files.walk(by);
        false
    }

    /// Draws what is so now; the damage.
    pub fn frame(&mut self, s: &mut Surface) -> Option<Rect> {
        if self.files.take_reset() {
            self.scroll = Scroll::default();
            self.ui.invalidate();
        }
        if self.files.waited_for().is_some() || !matches!(self.files.mode(), Mode::Browse | Mode::Check) {
            self.ui.invalidate();
        }
        // the model moves the focus, the frame only shows it; a list that is not there yet still waits for its page
        if self.files.waited_for().is_none()
            && let Some(row) = self.turned.take()
        {
            self.scroll.top = self.files.focus().saturating_sub(row);
        }
        self.ui.set_focus(if self.files.mode() == Mode::Check { 0 } else { self.files.focus() as u16 });
        let b = s.bounds();
        let f = &self.files;
        if f.mode() == Mode::Check {
            let step = f.check().step;
            return Ui::frame(s, &mut self.ui, None, |ui| check_page(ui, step, b)).damage;
        }
        if let Some(seen) = f.waited_for() {
            // the list that comes next is another page
            let sub = subject(f.path());
            let damage = Ui::frame(s, &mut self.ui, None, |ui| reading_page(ui, sub, seen, b)).damage;
            self.ui.invalidate();
            return damage;
        }
        let (item, data, top) = f.viewing();
        let viewing = f.mode() == Mode::View;
        let list = f.list();
        let offer = f.offers_check();
        let y = if offer { TOP + NOTE_H + 2 * SHADOW } else { TOP };
        let h = (b.h - y - 104).clamp(ROW_H, ROWS as i32 * (ROW_H + SHADOW));
        let area = Rect::new(MARGIN, y, b.w - 2 * MARGIN, h);
        let rows = visible_rows(area.h, ROW_H);
        let text = if viewing { Line::new() } else { note(f.error(), f.focus(), list.len(), rows) };
        let notice = if f.notice().is_empty() { text } else { notice_line(f.notice()) };
        let sub = if viewing { item.name() } else { subject(f.path()) };
        let hint = match (viewing, f.at_top()) {
            (true, _) => VIEW_HINT,
            (_, true) => TOP_HINT,
            _ if list.len() > rows => LONG_HINT,
            _ => BROWSE_HINT,
        };
        let (st, sc) = (&mut self.ui, &mut self.scroll);
        let out = Ui::frame(s, st, None, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), "Files", sub);
            if viewing {
                view(ui, data, top, b.w);
            } else {
                if offer {
                    let r = Rect::new(MARGIN, TOP, b.w - 2 * MARGIN - SHADOW, NOTE_H);
                    ui.note(lichen_ui::NONE, r, Some(Hue::Sun), ("SD card", ""), UNCLOSED.0, UNCLOSED.1);
                }
                ui.list(area, sc, 0, list.len(), ROW_H, |ui, i, r| {
                    let Some(it) = list.get(i) else { return };
                    let value = if it.dir { notice_line("Folder") } else { size_text(it.size) };
                    // what `row` leaves for the name: three gaps of 12, and the value
                    let most = ((r.w - 36) / CHAR_W).max(0) as usize;
                    let most = most.saturating_sub(value.as_str().len());
                    ui.row(i as u16, r, fit(it.name(), most).as_str(), value.as_str());
                });
            }
            ui.label(Rect::new(MARGIN, b.h - 90, b.w - 2 * MARGIN, 20), notice.as_str(), TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, b.w - 2 * MARGIN, 20), hint, TextSize::Body, true);
        });
        self.rows = rows;
        out.damage
    }

    /// The rows the last frame showed, by their number in the folder.
    pub fn shown(&self) -> core::ops::Range<usize> {
        self.scroll.top..self.files.list().len().min(self.scroll.top + self.rows)
    }
}

/// The page of a folder that takes long to read.
fn reading_page(ui: &mut Ui, sub: &str, seen: usize, b: Rect) {
    let w = b.w - 2 * MARGIN;
    ui.heading(Rect::new(MARGIN, MARGIN, w, 60), "Files", sub);
    let mut l = Line::new();
    let _ = write!(l, "Reading the folder: {seen} entries so far.");
    ui.label(Rect::new(MARGIN, TOP, w, 20), l.as_str(), TextSize::Body, false);
    ui.label(Rect::new(MARGIN, b.h - 60, w, 20), READING_HINT, TextSize::Body, true);
}

fn notice_line(text: &str) -> Line {
    let mut l = Line::new();
    let _ = l.write_str(text);
    l
}

/// The check's page: what is so in words, how far it is while it runs, and the one button that applies.
fn check_page(ui: &mut Ui, step: Step, b: Rect) {
    let w = b.w - 2 * MARGIN;
    let say = words(step);
    ui.heading(Rect::new(MARGIN, MARGIN, w, 60), "SD card", "Check card");
    let card = Rect::new(MARGIN, TOP, w - SHADOW, NOTE_H);
    ui.note(lichen_ui::NONE, card, Some(say.hue), ("Card check", ""), say.title, say.text.as_str());
    let mut y = card.bottom() + 24;
    if let Step::Running { permille, .. } = step {
        let mut part = Line::new();
        let _ = write!(part, "{}%", permille.min(1000) / 10);
        ui.meter(Rect::new(MARGIN, y, w, 28), (100, 460), "Checked", permille, say.hue, part.as_str());
        y += 28 + 24;
    }
    let (button, hint) = match step {
        Step::Offer => ("Check card", CHECK_HINT),
        Step::Running { .. } => ("Stop", RUNNING_HINT),
        Step::Over(_) => ("Close", OVER_HINT),
    };
    ui.button(0, Rect::new(MARGIN, y, 240, 56), button, Hue::Sky);
    ui.label(Rect::new(MARGIN, b.h - 60, w, 20), hint, TextSize::Body, true);
}

/// The open file: its text lines from `top`, or why it shows none.
fn view(ui: &mut Ui, data: &[u8], top: usize, width: i32) {
    let w = width - 2 * MARGIN;
    if !is_text(data) {
        ui.label(
            Rect::new(MARGIN, 140, w, 20),
            "This file is not text: it cannot be shown here.",
            TextSize::Body,
            false,
        );
        return;
    }
    if data.is_empty() {
        ui.label(Rect::new(MARGIN, 140, w, 20), "This file is empty.", TextSize::Body, false);
        return;
    }
    for (row, line) in view_lines(data).skip(top).take(LINES).enumerate() {
        let mut l = Line::new();
        for &b in line {
            let _ = l.write_char(if (b' '..=b'~').contains(&b) { b as char } else { '.' });
        }
        ui.label(Rect::new(MARGIN, 130 + row as i32 * LINE_H, w, 20), l.as_str(), TextSize::Body, false);
    }
}
