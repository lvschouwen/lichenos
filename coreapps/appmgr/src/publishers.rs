//! The Publishers page (#864): who the owner trusts, and Revoke. There is no way to add one here: a publisher is trusted
//! only by the owner's key press at the badge when its package asks (`install`). Revoking leaves the apps it signed
//! launching and makes their next update ask again; the page says so.
use crate::platform::{PublisherId, Trust};
use crate::screen::Frame;
use crate::text;
use alloc::vec::Vec;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{Hue, Key, Rect, Scroll, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const ROW_H: i32 = 48;
const REVOKE_ID: u16 = 100;
pub const HINT: &str = "Enter: details. Back: close.";
pub const DETAIL_HINT: &str = "Enter on Revoke: ask. Enter again: revoke. Back: list.";
/// What revoking does, shown on both views (R3: say what an act costs before it is asked).
pub const EFFECT: [&str; 2] = ["Its installed apps keep running.", "Its next update asks you again."];

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    List,
    Detail { index: usize, confirm: bool },
}

pub struct PublishersScreen<T: Trust> {
    trust: T,
    ui: State,
    scroll: Scroll,
    ids: Vec<PublisherId>,
    view: View,
    notice: Line,
}

impl<T: Trust> PublishersScreen<T> {
    pub fn new(trust: T) -> Self {
        let mut s = PublishersScreen {
            trust,
            ui: State::new(),
            scroll: Scroll::default(),
            ids: Vec::new(),
            view: View::List,
            notice: Line::new(),
        };
        s.reload();
        s
    }

    pub fn invalidate(&mut self) {
        self.ui.invalidate();
    }

    pub fn publishers(&self) -> &[PublisherId] {
        &self.ids
    }

    pub fn notice(&self) -> &str {
        self.notice.as_str()
    }

    /// Whether the revoke question is open.
    pub fn asking(&self) -> bool {
        matches!(self.view, View::Detail { confirm: true, .. })
    }

    fn say(&mut self, what: &str) {
        self.notice = Line::new();
        let _ = self.notice.write_str(what);
    }

    fn reload(&mut self) {
        match self.trust.list() {
            Ok(v) => self.ids = v,
            Err(e) => {
                self.ids.clear();
                self.say(text::failure(e));
            }
        }
    }

    fn show(&mut self, view: View) {
        self.view = view;
        self.ui = State::new();
        self.scroll = Scroll::default();
    }

    fn revoke(&mut self, index: usize) {
        let Some(id) = self.ids.get(index).copied() else { return };
        match self.trust.revoke(id) {
            Ok(()) => {
                self.show(View::List);
                self.reload();
                self.say("Revoked. Its apps keep running.");
            }
            Err(e) => {
                // still trusted: the list is read again so the page shows what is true
                self.reload();
                self.say(text::revoke_failure(e));
                self.show(View::List);
            }
        }
    }

    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> Frame {
        let mut ui_key = key;
        if key.is_some() {
            self.notice = Line::new();
        }
        let mut exit = false;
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
        let area = Rect::new(MARGIN, 130, w, (b.h - 130 - 150).max(ROW_H));
        let (ids, scroll, notice) = (&self.ids, &mut self.scroll, self.notice);
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, w, 60), "Apps", "Publishers");
            if ids.is_empty() {
                ui.label(Rect::new(MARGIN, 140, w, 24), "You trust no publisher yet.", TextSize::Body, false);
                ui.label(
                    Rect::new(MARGIN, 170, w, 24),
                    "A new one asks when its package installs.",
                    TextSize::Body,
                    true,
                );
            } else {
                ui.list(area, scroll, 0, ids.len(), ROW_H, |ui, i, r| {
                    ui.row(i as u16, r, text::publisher_id(&ids[i]).as_str(), "trusted");
                });
            }
            ui.label(Rect::new(MARGIN, b.h - 120, w, 20), EFFECT[0], TextSize::Body, true);
            ui.label(Rect::new(MARGIN, b.h - 96, w, 20), notice.as_str(), TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, w, 20), HINT, TextSize::Body, true);
        });
        if let Some(i) = out.activated.map(usize::from).filter(|&i| i < self.ids.len()) {
            self.show(View::Detail { index: i, confirm: false });
            return self.draw_detail(s, None, i, false);
        }
        out.damage
    }

    fn draw_detail(&mut self, s: &mut Surface, key: Option<Key>, index: usize, confirm: bool) -> Option<Rect> {
        let Some(id) = self.ids.get(index).copied() else {
            self.show(View::List);
            return self.draw_list(s, None);
        };
        let b = s.bounds();
        let w = b.w - 2 * MARGIN;
        let notice = self.notice;
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, w, 60), "Publishers", text::publisher_id(&id).as_str());
            for (i, l) in EFFECT.iter().enumerate() {
                ui.label(Rect::new(MARGIN, 140 + i as i32 * 34, w, 28), l, TextSize::Body, false);
            }
            let label = if confirm { "Press Enter again to revoke" } else { "Revoke this publisher" };
            let hue = if confirm { Hue::Coral } else { Hue::Sky };
            ui.button(REVOKE_ID, Rect::new(MARGIN, 140 + 3 * 34, w, 56), label, hue);
            ui.label(Rect::new(MARGIN, b.h - 90, w, 20), notice.as_str(), TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, w, 20), DETAIL_HINT, TextSize::Body, true);
        });
        if out.activated == Some(REVOKE_ID) {
            if confirm {
                self.revoke(index);
                self.ui.invalidate();
                return match self.view {
                    View::List => self.draw_list(s, None),
                    View::Detail { index, confirm } => self.draw_detail(s, None, index, confirm),
                };
            }
            self.view = View::Detail { index, confirm: true };
            return self.draw_detail(s, None, index, true);
        }
        out.damage
    }
}
