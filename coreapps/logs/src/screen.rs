//! The Logs screen (docs/ui-standard.md R1 heading, R3 a refusal says why, R5 a notice ends with the next key, R6 one pinned
//! hint, R10 every key shows something, R11 an empty log and a missing service say what to do). Text only: no focusable rows.
use crate::model::{rows, LogError, LogPort, Logs, Press, ROWS};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{Rect, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const LINE_H: i32 = 26;
/// The second hint line: the keys that do not fit the first beside it (R6 allows more than one line, each whole).
pub const HINT2: &str = "Back: close.";
pub const HINT: &str = "Up and Down: scroll. Left: crash. Right: end. Enter: reload.";

pub struct LogsScreen<P: LogPort> {
    logs: Logs<P>,
    ui: State,
}

impl<P: LogPort> LogsScreen<P> {
    pub fn new(port: P) -> Self {
        LogsScreen { logs: Logs::new(port), ui: State::new() }
    }
    pub fn logs(&mut self) -> &mut Logs<P> {
        &mut self.logs
    }
    pub fn refocus(&mut self) {
        self.ui.invalidate();
    }

    /// One frame with `press`; the damage and whether the app should end.
    pub fn frame(&mut self, s: &mut Surface, press: Option<Press>) -> (Option<lichen_ui::Rect>, bool) {
        let exit = press.is_some_and(|p| self.logs.press(p));
        if press.is_some() {
            // the rows shift under the same widgets: repaint them whole
            self.ui.invalidate();
        }
        let b = s.bounds();
        let l = &self.logs;
        let note = match (l.error(), l.data().is_empty()) {
            (Some(LogError::Denied), _) => "This app may not read the kernel log.",
            (Some(LogError::Unavailable), _) => "This build keeps no log history.",
            (None, true) => "The log is empty.",
            (None, false) => l.notice(),
        };
        let (data, top) = (l.data(), l.top());
        let out = Ui::frame(s, &mut self.ui, None, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), "Logs", "Kernel");
            for (i, row) in rows(data).skip(top).take(ROWS).enumerate() {
                let mut line = Line::new();
                for &c in row {
                    let _ = line.write_char(if (b' '..=b'~').contains(&c) { c as char } else { '.' });
                }
                ui.label(
                    Rect::new(MARGIN, 120 + i as i32 * LINE_H, b.w - 2 * MARGIN, 20),
                    line.as_str(),
                    TextSize::Body,
                    false,
                );
            }
            ui.label(Rect::new(MARGIN, b.h - 90, b.w - 2 * MARGIN, 20), note, TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, b.w - 2 * MARGIN, 20), HINT, TextSize::Body, true);
            ui.label(Rect::new(MARGIN, b.h - 34, b.w - 2 * MARGIN, 20), HINT2, TextSize::Body, true);
        });
        (out.damage, exit)
    }
}
