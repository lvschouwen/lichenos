//! The Settings screen (docs/ui-standard.md R1 heading, R3 value always visible, R5 notices that end, R6 hint pinned):
//! a heading, one list of settings with their values, a notice line and a hint. Up and Down move, Left and Right
//! change the value (Enter steps it round), Back closes (`Output::back`).
use crate::model::{offset_mc, ChangeError, Dir, Kind, Settings, DEFS};
use crate::store::{Store, StoreError};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{Key, Output, Rect, Scroll, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const ROW_H: i32 = 48;
/// Where the trusted publishers are (Settings has no page for them: one place to revoke).
pub const PUBLISHERS_NOTE: &str = "Trusted publishers: open Apps from Home.";
/// The answer to a radio switch while the radio chip has no Wi-Fi and LoRa (#984).
pub const NO_RADIO: &str = "The radio chip is on its recovery image: see Status.";
pub const HINT: &str = "Up and Down: choose. Left and Right: change. Back: close.";

/// A value in words, as the row shows it.
pub fn value_text(i: usize, v: u16) -> Line {
    let mut l = Line::new();
    let _ = match DEFS[i].kind {
        Kind::Percent { .. } => write!(l, "{v}%"),
        Kind::Toggle | Kind::Switch { .. } => l.write_str(if v == 0 { "Off" } else { "On" }),
        Kind::Offset => match offset_mc(v) {
            0 => l.write_str("As measured"),
            mc => {
                let (t, word) = (mc.unsigned_abs() / 100, if mc < 0 { "less" } else { "more" });
                write!(l, "{}.{} C {word}", t / 10, t % 10)
            }
        },
        Kind::Page => l.write_str("Set"),
        Kind::Storage => l.write_str("SD card"),
        Kind::Choice(list) => {
            let w = list.get(v as usize).copied().unwrap_or("");
            let mut c = w.chars();
            c.next().map_or(Ok(()), |f| write!(l, "{}{}", f.to_ascii_uppercase(), c.as_str()))
        }
        Kind::ReadOnlyFlag => l.write_str(if v == 0 { "Off (not changed here)" } else { "On (not changed here)" }),
        Kind::Seconds(_) => match v {
            0 => l.write_str("Never"),
            s if s < 60 => write!(l, "{s} s"),
            s => write!(l, "{} min", s / 60),
        },
    };
    l
}

/// A row's value as the list shows it: one that cannot work says so (#984), and a radio that is allowed but held off by
/// airplane mode says both (#952).
pub fn row_value(i: usize, v: u16, airplane: bool, works: bool) -> Line {
    if !works {
        let mut l = Line::new();
        let _ = l.write_str("Not available");
        return l;
    }
    if airplane && v == 1 && DEFS[i].kind == (Kind::Switch { fail: 0 }) {
        let mut l = Line::new();
        let _ = l.write_str("On, off in airplane mode");
        return l;
    }
    value_text(i, v)
}

/// Why a change failed, with what to do (R3).
pub fn change_failure(e: ChangeError) -> Line {
    let mut l = Line::new();
    let _ = l.write_str(match e {
        ChangeError::ReadOnly => "This one is set by the radio, not here.",
        ChangeError::NoRadio => NO_RADIO,
        ChangeError::Store(StoreError::Unavailable) => "Could not save: settings are not available right now.",
        ChangeError::Store(StoreError::Denied) => "Could not save: Settings is not allowed to change this.",
        ChangeError::Store(StoreError::ReadOnly) => "This one is set by the radio, not here.",
        ChangeError::Store(StoreError::Full) => "Could not save: the settings store is full.",
        ChangeError::Store(StoreError::Busy) => "Too many changes at once: wait a few seconds.",
        ChangeError::Store(StoreError::NotSet) | ChangeError::NotApplied => "Could not save: the change did not stick.",
    });
    l
}

pub struct SettingsScreen<S: Store> {
    settings: Settings<S>,
    ui: State,
    scroll: Scroll,
    notice: Line,
    /// A Back was held because the value could not be stored yet; the next one leaves without it.
    held_back: bool,
    /// Enter was pressed on a row that opens a page (`take_page`).
    page: Option<usize>,
}

impl<S: Store> SettingsScreen<S> {
    pub fn new(settings: Settings<S>) -> Self {
        let mut s = SettingsScreen {
            settings,
            ui: State::new(),
            scroll: Scroll::default(),
            notice: Line::new(),
            held_back: false,
            page: None,
        };
        s.note_availability();
        s
    }

    pub fn settings(&mut self) -> &mut Settings<S> {
        &mut self.settings
    }
    /// The row whose page the person opened, once (the app shows it; Back brings the list back).
    pub fn take_page(&mut self) -> Option<&'static str> {
        self.page.take().map(|i| DEFS[i].key)
    }
    pub fn notice(&self) -> &str {
        self.notice.as_str()
    }

    fn note_availability(&mut self) {
        self.notice = Line::new();
        if !self.settings.available() {
            let _ = self.notice.write_str("Settings are not available right now: showing the defaults.");
        }
    }

    /// The focus came back (another app drew over the screen): read the values again and repaint.
    pub fn refocus(&mut self) {
        self.settings.reload();
        self.note_availability();
        self.ui.invalidate();
    }

    fn apply(&mut self, i: usize, dir: Dir, wrap: bool) {
        self.notice = match self.settings.nudge(i, dir, wrap) {
            Ok(_) => Line::new(),
            Err(e) => return self.notice = change_failure(e),
        };
        // a radio switch holds from the key press, not from the next quiet moment (#952)
        if matches!(DEFS[i].kind, Kind::Switch { .. }) {
            self.settle();
        }
    }

    /// The theme row's value is the palette in force, stepped or restored: the change shows at once, and a change that
    /// did not stick is shown undone (`Ui::frame` repaints everything when the palette changes).
    fn apply_theme(&self) {
        if let Some(i) = DEFS.iter().position(|d| d.key == lichen_ui::SETTING_KEY) {
            let word = match DEFS[i].kind {
                Kind::Choice(list) => list.get(self.settings.value(i) as usize).copied(),
                _ => None,
            };
            lichen_ui::set_from_setting(word.map(str::as_bytes));
        }
    }

    /// Whether Left and Right move the focused value along a range with two ends. Only there may a held key go on: a
    /// switch would flip to and fro with every repeat.
    pub fn slides(&self) -> bool {
        matches!(
            DEFS.get(usize::from(self.ui.focus())).map(|d| d.kind),
            Some(Kind::Percent { .. } | Kind::Seconds(_) | Kind::Offset)
        )
    }

    /// Whether a value waits to be stored: the app then calls `settle` once the keys have been quiet.
    pub fn pending(&self) -> bool {
        self.settings.pending()
    }

    /// Stores the waiting value: after a quiet moment, on leaving its row and on losing the screen. False when it
    /// did not work; the notice says why, and `pending` says whether to try again.
    pub fn settle(&mut self) -> bool {
        let r = self.settings.commit();
        match r {
            Ok(()) => {
                if self.settings.available() {
                    self.notice = Line::new();
                }
            }
            Err(e) => self.notice = change_failure(e),
        }
        r.is_ok()
    }

    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> Output {
        let focus = (self.ui.focus() != lichen_ui::NONE).then(|| self.ui.focus() as usize).filter(|&i| i < DEFS.len());
        // Left, Right and Enter change the focused value here (Enter steps it round); the library would only move the
        // focus or report the activation after the frame was drawn
        let on_page = focus.is_some_and(|i| matches!(DEFS[i].kind, Kind::Page | Kind::Storage));
        if on_page && key == Some(Key::Enter) {
            self.page = focus;
        }
        let change = match (key, focus.filter(|_| !on_page)) {
            (Some(Key::Left), Some(i)) => Some((i, Dir::Down, false)),
            (Some(Key::Right), Some(i)) => Some((i, Dir::Up, false)),
            (Some(Key::Enter), Some(i)) => Some((i, Dir::Up, true)),
            _ => None,
        };
        let mut key = match change {
            Some((i, dir, wrap)) => {
                self.apply(i, dir, wrap);
                None
            }
            None => {
                // a notice ends with the next key (R5); the unavailable one is true again at once
                if key.is_some() {
                    self.note_availability();
                }
                key
            }
        };
        // any other key leaves the row or the screen: store what was stepped first
        if key.is_some() && !self.settle() && key == Some(Key::Back) && self.pending() && !self.held_back {
            self.held_back = true;
            key = None;
        } else if key.is_some() || change.is_some() {
            self.held_back = false;
        }
        self.apply_theme();
        let b = s.bounds();
        let area = Rect::new(MARGIN, 130, b.w - 2 * MARGIN, (b.h - 130 - 120).max(ROW_H));
        let (st, scroll, notice) = (&self.settings, &mut self.scroll, self.notice);
        // the switch airplane mode (`fail: 1`) overrides the other two
        let airplane = DEFS.iter().position(|d| d.kind == (Kind::Switch { fail: 1 })).is_some_and(|i| st.value(i) == 1);
        Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), "Lichen OS", "Settings");
            ui.list(area, scroll, 0, DEFS.len(), ROW_H, |ui, i, r| {
                ui.row(i as u16, r, DEFS[i].label, row_value(i, st.value(i), airplane, st.works(i)).as_str());
            });
            ui.label(Rect::new(MARGIN, b.h - 90, b.w - 2 * MARGIN, 20), notice.as_str(), TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, b.w - 2 * MARGIN, 20), HINT, TextSize::Body, true);
            // publishers are managed where apps are installed (#864)
            ui.label(Rect::new(MARGIN, b.h - 34, b.w - 2 * MARGIN, 20), PUBLISHERS_NOTE, TextSize::Body, true);
        })
    }
}
