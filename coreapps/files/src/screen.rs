//! The Files screen (docs/ui-standard.md R1 heading names the folder, R2 the name is never cut before its value, R3 a
//! delete asks first and a refusal says why, R5 a notice ends with the next key, R6 one pinned hint, R10 every key shows
//! something, R11 an empty folder and a missing card say what to do).
use crate::check::{words, Step};
use crate::model::{is_text, view_lines, FilePort, Files, FilesError, Mode, Press, Room, LINES, ROOT};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{Hue, Key, Rect, Scroll, State, Surface, TextSize, Ui, NOTE_H, SHADOW};

const MARGIN: i32 = 36;
const ROW_H: i32 = 48;
const LINE_H: i32 = 26;
/// Where a page begins below its heading.
const TOP: i32 = 130;
pub const BROWSE_HINT: &str = "Up and Down: choose. Enter: open. Delete: delete. Back: up.";
/// The top folder's: the check is of the whole card.
pub const TOP_HINT: &str = "Enter: open. Delete: delete. C: check card. Back: leave.";
pub const CHECK_HINT: &str = "Enter: check. Back: close.";
pub const RUNNING_HINT: &str = "Enter or Back: stop.";
pub const OVER_HINT: &str = "Enter or Back: close.";
/// What the top folder says of a card that is marked "not closed".
pub const UNCLOSED: (&str, &str) =
    ("Not closed properly", "The badge lost power while it wrote to this card. Press C to check the card for damage.");
pub const VIEW_HINT: &str = "Up and Down: scroll. Back: close.";

/// A size in words: bytes under 1 KiB, KiB under 1 MiB, then MiB.
pub fn size_text(size: u64) -> Line {
    let mut l = Line::new();
    let _ = match size {
        s if s < 1024 => write!(l, "{s} B"),
        s if s < 1 << 20 => write!(l, "{} KiB", s >> 10),
        s => write!(l, "{} MiB", s >> 20),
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
fn note(err: Option<FilesError>, empty: bool, more: usize) -> Line {
    let mut l = Line::new();
    let _ = match err {
        Some(FilesError::Unavailable) => l.write_str("No SD card, or it is not readable: insert one and press Back."),
        Some(FilesError::Busy) => l.write_str("The card is in use. This page tries again by itself."),
        Some(_) => l.write_str("This folder cannot be read."),
        None if empty => l.write_str("This folder is empty."),
        None if more > 0 => write!(l, "{more} more entries are not shown."),
        None => Ok(()),
    };
    l
}

pub struct FilesScreen<'a, P: FilePort> {
    files: Files<'a, P>,
    ui: State,
    scroll: Scroll,
}

impl<'a, P: FilePort> FilesScreen<'a, P> {
    pub fn new(port: P, room: &'a mut Room) -> Self {
        FilesScreen { files: Files::new(port, room), ui: State::new(), scroll: Scroll::default() }
    }
    pub fn files(&mut self) -> &mut Files<'a, P> {
        &mut self.files
    }
    pub fn refocus(&mut self) {
        self.files.reload();
        self.ui.invalidate();
    }

    /// One frame with `press`; the damage and whether the app should end.
    pub fn frame(&mut self, s: &mut Surface, press: Option<Press>) -> (Option<Rect>, bool) {
        let at = if self.ui.focus() == lichen_ui::NONE { 0 } else { self.ui.focus() as usize };
        let mut exit = false;
        let mut key = None;
        match press {
            // up and down move the focus in a folder, scroll in the viewer: the model owns the latter
            Some(Press::Key(k @ (Key::Up | Key::Down))) if self.files.mode() == Mode::Browse => key = Some(k),
            Some(p) => exit = self.files.press(p, at),
            None => {}
        }
        if self.files.take_reset() {
            self.ui.set_focus(0);
            self.scroll = Scroll::default();
            self.ui.invalidate();
        }
        if !matches!(self.files.mode(), Mode::Browse | Mode::Check) {
            self.ui.invalidate();
        }
        (self.render(s, key), exit)
    }

    fn render(&mut self, s: &mut Surface, key: Option<Key>) -> Option<Rect> {
        let b = s.bounds();
        let f = &self.files;
        if f.mode() == Mode::Check {
            let step = f.check().step;
            return Ui::frame(s, &mut self.ui, None, |ui| check_page(ui, step, b)).damage;
        }
        let (item, data, top) = f.viewing();
        let viewing = f.mode() == Mode::View;
        let list = f.list();
        let text = if viewing { None } else { Some(note(f.error(), list.is_empty(), list.more)) };
        let notice = if f.notice().is_empty() { text.unwrap_or_default() } else { notice_line(f.notice()) };
        let sub = if viewing { item.name() } else { subject(f.path()) };
        let offer = f.offers_check();
        let y = if offer { TOP + NOTE_H + 2 * SHADOW } else { TOP };
        let area = Rect::new(MARGIN, y, b.w - 2 * MARGIN, (b.h - y - 110).max(ROW_H));
        let hint = match (viewing, f.at_top()) {
            (true, _) => VIEW_HINT,
            (_, true) => TOP_HINT,
            _ => BROWSE_HINT,
        };
        let (st, sc) = (&mut self.ui, &mut self.scroll);
        let out = Ui::frame(s, st, key, |ui| {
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
                    let value = if it.dir { Line::new() } else { size_text(it.size) };
                    ui.row(i as u16, r, it.name(), if it.dir { "Folder" } else { value.as_str() });
                });
            }
            ui.label(Rect::new(MARGIN, b.h - 90, b.w - 2 * MARGIN, 20), notice.as_str(), TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, b.w - 2 * MARGIN, 20), hint, TextSize::Body, true);
        });
        out.damage
    }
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
