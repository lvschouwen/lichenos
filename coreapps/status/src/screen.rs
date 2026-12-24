//! The Status screen (docs/ui-standard.md R1 heading, R3 values always visible, R6 hint pinned, R11 empty states):
//! a heading, one scrolling list of read-only rows, a hint line. Up and Down scroll; Back closes (`Output::back`).
use crate::platform::{Platform, Snapshot};
use crate::rows::{self, COUNT, LABELS};
use lichen_ui::{Key, Output, Rect, Scroll, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const ROW_H: i32 = 40;
/// What to do about a radio chip that stays on its recovery image (#984).
pub const RECOVERY: &str = "Radio chip: copy the update files to the card and restart.";
pub const HINT: &str = "Up and Down: scroll. Enter: open a page. Back: close.";

/// The pages a row opens (the app shows them in place of the list).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Power,
    Battery,
    About,
}

pub struct Status<P: Platform> {
    platform: P,
    ui: State,
    scroll: Scroll,
    snap: Snapshot,
    /// Enter was pressed on a row that opens a page (`take_page`).
    page: Option<Page>,
}

impl<P: Platform> Status<P> {
    pub fn new(mut platform: P) -> Self {
        let snap = platform.snapshot();
        Status { platform, ui: State::new(), scroll: Scroll::default(), snap, page: None }
    }

    /// Reads the system again (the caller's timer); the next frame draws only the rows whose text changed.
    pub fn refresh(&mut self) {
        self.snap = self.platform.snapshot();
    }

    /// Call after the surface was drawn over by someone else (the focus came back).
    pub fn invalidate(&mut self) {
        self.ui.invalidate();
    }

    /// The page whose row was opened since the last call (once; the app shows it, Back returns here).
    pub fn take_page(&mut self) -> Option<Page> {
        self.page.take()
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snap
    }

    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> Output {
        let b = s.bounds();
        let area = Rect::new(MARGIN, 130, b.w - 2 * MARGIN, (b.h - 130 - 90).max(ROW_H));
        let (snap, scroll) = (&self.snap, &mut self.scroll);
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), "Lichen OS", "Status");
            ui.list(area, scroll, 0, COUNT, ROW_H, |ui, i, r| {
                ui.row(i as u16, r, LABELS[i], rows::value(i, snap).as_str());
            });
            let note = if snap.recovery() { RECOVERY } else { "" };
            ui.label(Rect::new(MARGIN, b.h - 88, b.w - 2 * MARGIN, 20), note, TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, b.w - 2 * MARGIN, 20), HINT, TextSize::Body, true);
        });
        self.page = match out.activated.map(usize::from) {
            Some(rows::POWER_ROW) => Some(Page::Power),
            Some(rows::BATTERY_ROW) => Some(Page::Battery),
            Some(rows::ABOUT_ROW) => Some(Page::About),
            _ => self.page,
        };
        out
    }
}
