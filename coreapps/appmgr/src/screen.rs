//! The page (docs/ui-standard.md R1 heading, R3 an act that is hard to undo asks first, R5 a failure says why, R6 Back
//! clears the question before it leaves, R11 an empty list explains): the list of apps, one app's details, Remove.
use crate::platform::{App, Platform};
use crate::text;
use alloc::vec::Vec;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{Hue, Key, Rect, Scroll, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const ROW_H: i32 = 48;
const REMOVE_ID: u16 = 100;
pub const HINT: &str = "Enter: details. Back: close.";
pub const DETAIL_HINT: &str = "Enter on Remove: ask. Enter again: remove. Back: list.";

/// What a frame produced for the app loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub damage: Option<Rect>,
    /// Back left the page.
    pub exit: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    List,
    Detail { index: usize, confirm: bool },
}

pub struct AppsScreen<P: Platform> {
    platform: P,
    ui: State,
    scroll: Scroll,
    apps: Vec<App>,
    view: View,
    /// What the last act said (it ends with the next key).
    notice: Line,
}

impl<P: Platform> AppsScreen<P> {
    pub fn new(platform: P) -> Self {
        let mut s = AppsScreen {
            platform,
            ui: State::new(),
            scroll: Scroll::default(),
            apps: Vec::new(),
            view: View::List,
            notice: Line::new(),
        };
        s.reload();
        s
    }

    pub fn invalidate(&mut self) {
        self.ui.invalidate();
    }

    pub fn apps(&self) -> &[App] {
        &self.apps
    }

    pub fn notice(&self) -> &str {
        self.notice.as_str()
    }

    /// The app whose details are open.
    pub fn open(&self) -> Option<&App> {
        match self.view {
            View::Detail { index, .. } => self.apps.get(index),
            View::List => None,
        }
    }

    /// Whether the remove question is open.
    pub fn asking(&self) -> bool {
        matches!(self.view, View::Detail { confirm: true, .. })
    }

    fn say(&mut self, what: &str) {
        self.notice = Line::new();
        let _ = self.notice.write_str(what);
    }

    fn reload(&mut self) {
        match self.platform.list() {
            Ok(a) => self.apps = a,
            Err(e) => {
                self.apps.clear();
                self.say(text::failure(e));
            }
        }
    }

    fn show(&mut self, view: View) {
        self.view = view;
        self.ui = State::new();
        self.scroll = Scroll::default();
    }

    fn remove(&mut self, index: usize) {
        let Some(app) = self.apps.get(index).copied() else { return };
        match self.platform.remove(app.id.as_str()) {
            Ok(()) => {
                self.show(View::List);
                self.reload();
                self.notice = Line::new();
                let _ = write!(self.notice, "Removed {}.", app.title.as_str());
            }
            Err(e) => {
                self.say(text::failure(e));
                self.view = View::Detail { index, confirm: false };
            }
        }
    }

    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> Frame {
        let mut ui_key = key;
        let mut exit = false;
        if key.is_some() {
            self.notice = Line::new();
        }
        match (self.view, key) {
            (View::Detail { index, confirm: true }, Some(Key::Back)) => {
                self.view = View::Detail { index, confirm: false };
                ui_key = None;
            }
            (View::Detail { .. }, Some(Key::Back)) => {
                self.show(View::List);
                ui_key = None;
            }
            (View::List, Some(Key::Back)) => {
                exit = true;
                ui_key = None;
            }
            // any key but Enter drops the question
            (View::Detail { index, confirm: true }, Some(k)) if k != Key::Enter => {
                self.view = View::Detail { index, confirm: false };
            }
            _ => {}
        }
        let damage = match self.view {
            View::List => self.draw_list(s, ui_key),
            View::Detail { index, confirm } => self.draw_detail(s, ui_key, index, confirm),
        };
        Frame { damage, exit }
    }

    fn draw_list(&mut self, s: &mut Surface, key: Option<Key>) -> Option<Rect> {
        let b = s.bounds();
        let w = b.w - 2 * MARGIN;
        let area = Rect::new(MARGIN, 130, w, (b.h - 130 - 120).max(ROW_H));
        let (apps, scroll, notice) = (&self.apps, &mut self.scroll, self.notice);
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, w, 60), "Lichen OS", "Apps");
            if apps.is_empty() {
                ui.label(Rect::new(MARGIN, 140, w, 24), "No apps are installed.", TextSize::Body, false);
                ui.label(Rect::new(MARGIN, 170, w, 24), "Install one with its signed package.", TextSize::Body, true);
            } else {
                ui.list(area, scroll, 0, apps.len(), ROW_H, |ui, i, r| {
                    ui.row(i as u16, r, apps[i].title.as_str(), text::summary(&apps[i]).as_str());
                });
            }
            ui.label(Rect::new(MARGIN, b.h - 90, w, 20), notice.as_str(), TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, w, 20), HINT, TextSize::Body, true);
        });
        if let Some(i) = out.activated.map(usize::from).filter(|&i| i < self.apps.len()) {
            self.show(View::Detail { index: i, confirm: false });
            return self.draw_detail(s, None, i, false);
        }
        out.damage
    }

    fn draw_detail(&mut self, s: &mut Surface, key: Option<Key>, index: usize, confirm: bool) -> Option<Rect> {
        let Some(app) = self.apps.get(index).copied() else {
            self.show(View::List);
            return self.draw_list(s, None);
        };
        let b = s.bounds();
        let w = b.w - 2 * MARGIN;
        let (lines, notice) = (text::details(&app), self.notice);
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, w, 60), "Apps", app.title.as_str());
            for (i, l) in lines.iter().enumerate() {
                ui.label(Rect::new(MARGIN, 140 + i as i32 * 34, w, 28), l.as_str(), TextSize::Body, i > 0);
            }
            let label = if confirm { "Press Enter again to remove" } else { "Remove this app" };
            let hue = if confirm { Hue::Coral } else { Hue::Sky };
            ui.button(REMOVE_ID, Rect::new(MARGIN, 140 + 6 * 34 + 16, w, 56), label, hue);
            ui.label(Rect::new(MARGIN, b.h - 90, w, 20), notice.as_str(), TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, w, 20), DETAIL_HINT, TextSize::Body, true);
        });
        if out.activated == Some(REMOVE_ID) {
            if confirm {
                self.remove(index);
                let d = self.draw_current(s);
                return d;
            }
            self.view = View::Detail { index, confirm: true };
            return self.draw_detail(s, None, index, true);
        }
        out.damage
    }

    fn draw_current(&mut self, s: &mut Surface) -> Option<Rect> {
        self.ui.invalidate();
        match self.view {
            View::List => self.draw_list(s, None),
            View::Detail { index, confirm } => self.draw_detail(s, None, index, confirm),
        }
    }
}
