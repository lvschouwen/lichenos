//! The two page shapes every page of the Apps app uses (ui-standard R1 heading, R6 hint pinned): a list with a notice
//! and a hint, and a detail page of text lines with at most one button. Not generic, so the pages share one copy of the
//! drawing code (the app's 64 KiB text place is tight, #864).
use alloc::vec::Vec;
use lichen_home::home::Line;
use lichen_ui::{Hue, Key, Output, Rect, Scroll, State, Surface, TextSize, Ui};

pub const MARGIN: i32 = 36;
const ROW_H: i32 = 48;
const LINE_H: i32 = 34;
/// The id of a detail page's button.
pub const BUTTON: u16 = 100;

/// A list page. `row(i)` is row `i`'s label and value.
pub struct ListSpec<'a> {
    pub kind: &'a str,
    pub subject: &'a str,
    /// Two lines that explain an empty list (R11).
    pub empty: [&'a str; 2],
    pub count: usize,
    pub row: &'a dyn Fn(usize) -> (Line, Line),
    /// A dim line above the notice, "" for none.
    pub aux: &'a str,
    pub notice: &'a str,
    pub hint: &'a str,
}

pub fn list(s: &mut Surface, ui: &mut State, scroll: &mut Scroll, key: Option<Key>, p: &ListSpec) -> Output {
    let b = s.bounds();
    let w = b.w - 2 * MARGIN;
    let area = Rect::new(MARGIN, 130, w, (b.h - 130 - 150).max(ROW_H));
    Ui::frame(s, ui, key, |ui| {
        ui.heading(Rect::new(MARGIN, MARGIN, w, 60), p.kind, p.subject);
        if p.count == 0 {
            ui.label(Rect::new(MARGIN, 140, w, 24), p.empty[0], TextSize::Body, false);
            ui.label(Rect::new(MARGIN, 170, w, 24), p.empty[1], TextSize::Body, true);
        } else {
            ui.list(area, scroll, 0, p.count, ROW_H, |ui, i, r| {
                let (label, value) = (p.row)(i);
                ui.row(i as u16, r, label.as_str(), value.as_str());
            });
        }
        ui.label(Rect::new(MARGIN, b.h - 120, w, 20), p.aux, TextSize::Body, true);
        ui.label(Rect::new(MARGIN, b.h - 90, w, 20), p.notice, TextSize::Body, false);
        ui.label(Rect::new(MARGIN, b.h - 60, w, 20), p.hint, TextSize::Body, true);
    })
}

/// A detail page: `lines` below the heading (those whose bit is set in `dim` are dim), then the button if there is one.
pub struct DetailSpec<'a> {
    pub kind: &'a str,
    pub subject: &'a str,
    pub lines: &'a [&'a str],
    pub dim: u32,
    pub button: Option<(&'a str, Hue)>,
    pub notice: &'a str,
    pub hint: &'a str,
}

pub fn detail(s: &mut Surface, ui: &mut State, key: Option<Key>, p: &DetailSpec) -> Output {
    let b = s.bounds();
    let w = b.w - 2 * MARGIN;
    Ui::frame(s, ui, key, |ui| {
        ui.heading(Rect::new(MARGIN, MARGIN, w, 60), p.kind, p.subject);
        for (i, l) in p.lines.iter().enumerate() {
            ui.label(Rect::new(MARGIN, 140 + i as i32 * LINE_H, w, 28), l, TextSize::Body, p.dim >> i & 1 != 0);
        }
        if let Some((label, hue)) = p.button {
            ui.button(BUTTON, Rect::new(MARGIN, 140 + p.lines.len() as i32 * LINE_H + 16, w, 56), label, hue);
        }
        ui.label(Rect::new(MARGIN, b.h - 90, w, 20), p.notice, TextSize::Body, false);
        ui.label(Rect::new(MARGIN, b.h - 60, w, 20), p.hint, TextSize::Body, true);
    })
}

/// `Line`s as `&str`s for a detail page.
pub fn as_strs<'a>(lines: &'a [Line], out: &mut Vec<&'a str>) {
    out.extend(lines.iter().map(Line::as_str));
}
