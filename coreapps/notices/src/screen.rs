//! The Notices screen (docs/ui-standard.md R1 heading, R2 nothing cut without a word, R3 clearing all asks once, R5 a message ends
//! with the next key, R6 a pinned hint, R8 the stripe's colour is also said in words, R11 an empty list explains itself).
use crate::model::{NoticeError, NoticePort, Notices, Press};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{Hue, Key, Rect, Scroll, State, Surface, TextSize, Ui, NOTE_H};

const MARGIN: i32 = 36;
const LIST_Y: i32 = 112;
pub const HINT: &str = "Enter: open the app. Backspace: remove. Right: clear all.";
pub const HINT2: &str = "Up, Down: choose. Back: close.";
/// With nothing to choose.
pub const HINT_EMPTY: &str = "Back: close.";
pub const CONFIRM: &str = "Clear all notices? Right again: clear. Other key: keep.";
pub const FAILED: &str = "Not removed: the system did not answer. Try again.";
pub const NO_APP: &str = "Not opened: this notice is gone or its app is not known.";
pub const NOT_OPENED: &str = "Not opened: the system did not answer. Try again.";

/// How long ago, in one unit.
pub fn ago(s: u32) -> Line {
    let mut l = Line::new();
    let (n, unit) = match s {
        0..60 => {
            let _ = l.write_str("just now");
            return l;
        }
        60..3600 => (s / 60, "min"),
        3600..86_400 => (s / 3600, "h"),
        86_400..172_800 => (1, "day"),
        _ => (s / 86_400, "days"),
    };
    let _ = write!(l, "{n} {unit} ago");
    l
}

pub struct NoticesScreen<P: NoticePort> {
    list: Notices<P>,
    ui: State,
    scroll: Scroll,
    /// The notice that was chosen on the screen as last drawn: what Backspace and Enter mean, whatever came in since.
    shown: Option<u32>,
    /// Clear all is asked, for the list with this newest notice.
    confirm: Option<u32>,
    say: Option<&'static str>,
}

impl<P: NoticePort> NoticesScreen<P> {
    pub fn new(port: P) -> Self {
        NoticesScreen {
            list: Notices::new(port),
            ui: State::new(),
            scroll: Scroll::default(),
            shown: None,
            confirm: None,
            say: None,
        }
    }
    pub fn list(&mut self) -> &mut Notices<P> {
        &mut self.list
    }
    /// The app came to the front: whatever is listed is seen.
    pub fn refocus(&mut self) {
        self.ui.invalidate();
        self.reload(true);
    }
    /// Time went by: ages, and what came in meanwhile. Nobody need be looking, so nothing is marked read.
    pub fn tick(&mut self) {
        self.reload(false);
    }

    fn chosen(&self) -> Option<usize> {
        Some(usize::from(self.ui.focus())).filter(|&i| i < self.list.len())
    }

    fn newest(&self) -> Option<u32> {
        self.list.get(0).map(|n| n.id)
    }

    /// Read again with the same notice chosen, wherever it moved to.
    fn reload(&mut self, seen: bool) {
        let id = self.chosen().and_then(|i| self.list.get(i)).map(|n| n.id);
        self.list.reload(seen);
        if let Some(i) = id.and_then(|id| self.list.position(id)) {
            self.ui.set_focus(i as u16);
        }
    }

    fn remove(&mut self, i: Option<usize>) {
        if self.list.remove(i).is_err() {
            self.say = Some(FAILED);
        }
        // the next older one takes the place of the one that went
        if let Some(i) = i {
            self.ui.set_focus(i.min(self.list.len().saturating_sub(1)) as u16);
        }
    }

    /// Enter: the app that posted the chosen notice is opened by Home when this one ends. True when it is to end now.
    fn open(&mut self) -> bool {
        let Some(id) = self.shown else { return false };
        self.say = match self.list.port().open(id) {
            Ok(true) => return true,
            Ok(false) => Some(NO_APP),
            Err(_) => Some(NOT_OPENED),
        };
        false
    }

    /// What a press does besides moving the choice; the key left for the list, and whether the app ends.
    fn press(&mut self, p: Press) -> (Option<Key>, bool) {
        self.say = None;
        let asked = self.confirm.take();
        self.reload(true);
        if let Some(newest) = asked {
            if p == Press::Key(Key::Right) {
                if self.newest() == Some(newest) {
                    self.remove(None);
                } else {
                    // one came in that the question was not about: it is on the screen now, so ask again
                    self.confirm = self.newest();
                }
            }
            return (None, false);
        }
        match p {
            Press::Delete => {
                // a full book may have given up the chosen one meanwhile: then nothing goes, never its neighbour
                if let Some(i) = self.shown.and_then(|id| self.list.position(id)) {
                    self.remove(Some(i));
                }
            }
            Press::Key(Key::Right) => self.confirm = self.newest(),
            Press::Key(Key::Enter) => return (None, self.open()),
            Press::Key(Key::Back) => return (None, true),
            Press::Key(k @ (Key::Up | Key::Down)) => return (Some(k), false),
            Press::Key(_) => {}
        }
        (None, false)
    }

    /// One frame with `press`; the damage and whether the app should end.
    pub fn frame(&mut self, s: &mut Surface, press: Option<Press>) -> (Option<Rect>, bool) {
        let (key, exit) = press.map_or((None, false), |p| self.press(p));
        let b = s.bounds();
        let w = b.w - 2 * MARGIN;
        let (list, scroll) = (&self.list, &mut self.scroll);
        let (kept, new) = (list.len(), list.new_count());
        let mut kind = Line::new();
        let _ = match (kept, new) {
            (0, _) => kind.write_str("Nothing kept"),
            (_, 0) => write!(kind, "{kept} kept"),
            _ => write!(kind, "{kept} kept, {new} new"),
        };
        let hint = if self.confirm.is_some() { CONFIRM } else { self.say.unwrap_or(HINT) };
        let asks = self.confirm.is_some() || self.say.is_some();
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, w, 60), kind.as_str(), "Notices");
            if kept == 0 {
                empty(ui, Rect::new(MARGIN, LIST_Y, w, 200), list.error());
            } else {
                let area = Rect::new(MARGIN, LIST_Y, w, 4 * (NOTE_H + lichen_ui::SHADOW));
                ui.list(area, scroll, 0, kept, NOTE_H, |ui, i, r| {
                    let Some(n) = list.get(i) else { return };
                    let new = list.is_new(n);
                    let mut when = Line::new();
                    let _ = write!(when, "{}{}", if new { "new, " } else { "" }, ago(n.age_s).as_str());
                    ui.note(i as u16, r, new.then_some(Hue::Sun), (n.app(), when.as_str()), n.title(), n.text());
                });
            }
            if kept > 0 || asks {
                ui.label(Rect::new(MARGIN, b.h - 60, w, 20), hint, TextSize::Body, !asks);
            }
            let hint2 = if kept > 0 { HINT2 } else { HINT_EMPTY };
            ui.label(Rect::new(MARGIN, b.h - 34, w, 20), hint2, TextSize::Body, true);
        });
        self.shown = self.chosen().and_then(|i| self.list.get(i)).map(|n| n.id);
        (out.damage, exit)
    }
}

/// The empty list, or why it cannot be shown.
fn empty(ui: &mut Ui, r: Rect, error: Option<NoticeError>) {
    let (title, lines) = match error {
        Some(NoticeError::Denied) => ("No access", ["This app may not read the notices.", "", ""]),
        Some(NoticeError::Unavailable) => {
            ("No answer", ["The system does not answer now.", "Close Notices and open it again.", ""])
        }
        None => (
            "No notices",
            [
                "Apps that work in the background leave their",
                "messages here. A notice stays until you remove it",
                "or the badge restarts.",
            ],
        ),
    };
    ui.label(Rect::new(r.x, r.y + 40, r.w, 40), title, TextSize::Heading, false);
    for (i, l) in lines.iter().enumerate() {
        ui.label(Rect::new(r.x, r.y + 96 + i as i32 * 28, r.w, 20), l, TextSize::Body, true);
    }
}
