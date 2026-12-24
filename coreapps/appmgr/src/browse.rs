//! The list-and-details page with one act that asks twice (Remove an app, Revoke a publisher; ui-standard R3 an act that
//! is hard to undo asks first, R6 Back clears the question before it leaves). One copy of the logic for both pages,
//! over `Items` as a trait object: the app's 64 KiB text place has no room for a second one (#864).
use crate::screen::Frame;
use crate::view::{self, DetailSpec, ListSpec};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{Hue, Key, Rect, Scroll, State, Surface};

pub const DETAIL_LINES: usize = 7;

/// What a page says that does not change with the items.
pub struct Meta {
    pub kind: &'static str,
    pub subject: &'static str,
    pub detail_kind: &'static str,
    pub empty: [&'static str; 2],
    pub aux: &'static str,
    pub hint: &'static str,
    pub detail_hint: &'static str,
    pub act: &'static str,
    pub confirm: &'static str,
    /// Enter on a row acts at once (no details page, no second press).
    pub direct: bool,
}

/// One item's details: a heading and up to `DETAIL_LINES` lines (every one but the first is dim, R3).
pub struct Detail {
    pub subject: Line,
    pub lines: [Line; DETAIL_LINES],
    pub n: usize,
}

pub trait Items {
    fn meta(&self) -> Meta;
    /// Read the items again; the words of why not when that failed.
    fn reload(&mut self) -> Result<(), &'static str>;
    fn count(&self) -> usize;
    fn row(&self, i: usize) -> (Line, Line);
    fn detail(&self, i: usize) -> Option<Detail>;
    /// The details of item `i` are about to open: what only they show is read now.
    fn opened(&mut self, _i: usize) {}
    /// The act on item `i`: what it says when it worked, or why it did not.
    fn act(&mut self, i: usize) -> Result<Line, &'static str>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    List,
    Detail { index: usize, confirm: bool },
}

pub struct Browse {
    ui: State,
    scroll: Scroll,
    pub view: View,
    pub notice: Line,
}

pub fn say(l: &mut Line, what: &str) {
    *l = Line::new();
    let _ = l.write_str(what);
}

impl Default for Browse {
    fn default() -> Self {
        Self::new()
    }
}

impl Browse {
    pub fn new() -> Self {
        Browse { ui: State::new(), scroll: Scroll::default(), view: View::List, notice: Line::new() }
    }

    pub fn invalidate(&mut self) {
        self.ui.invalidate();
    }

    pub fn reload(&mut self, items: &mut dyn Items) {
        if let Err(e) = items.reload() {
            say(&mut self.notice, e);
        }
    }

    fn show(&mut self, view: View) {
        self.view = view;
        self.ui = State::new();
        self.scroll = Scroll::default();
    }

    pub fn frame(&mut self, items: &mut dyn Items, s: &mut Surface, key: Option<Key>) -> Frame {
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
        let damage = self.draw(items, s, ui_key);
        Frame { damage, exit }
    }

    fn draw(&mut self, items: &mut dyn Items, s: &mut Surface, key: Option<Key>) -> Option<Rect> {
        match self.view {
            View::List => self.draw_list(items, s, key),
            View::Detail { index, confirm } => self.draw_detail(items, s, key, index, confirm),
        }
    }

    fn draw_list(&mut self, items: &mut dyn Items, s: &mut Surface, key: Option<Key>) -> Option<Rect> {
        let m = items.meta();
        let row = |i: usize| items.row(i);
        let spec = ListSpec {
            kind: m.kind,
            subject: m.subject,
            empty: m.empty,
            count: items.count(),
            row: &row,
            aux: m.aux,
            notice: self.notice.as_str(),
            hint: m.hint,
        };
        let out = view::list(s, &mut self.ui, &mut self.scroll, key, &spec);
        let Some(i) = out.activated.map(usize::from).filter(|&i| i < items.count()) else { return out.damage };
        if m.direct {
            match items.act(i) {
                Ok(said) => self.notice = said,
                Err(why) => say(&mut self.notice, why),
            }
            self.ui.invalidate();
            return self.draw_list(items, s, None);
        }
        items.opened(i);
        self.show(View::Detail { index: i, confirm: false });
        self.draw_detail(items, s, None, i, false)
    }

    fn draw_detail(
        &mut self,
        items: &mut dyn Items,
        s: &mut Surface,
        key: Option<Key>,
        index: usize,
        confirm: bool,
    ) -> Option<Rect> {
        let Some(d) = items.detail(index) else {
            self.show(View::List);
            return self.draw_list(items, s, None);
        };
        let m = items.meta();
        let mut lines = [""; DETAIL_LINES];
        for (o, l) in lines.iter_mut().zip(&d.lines) {
            *o = l.as_str();
        }
        let spec = DetailSpec {
            kind: m.detail_kind,
            subject: d.subject.as_str(),
            lines: &lines[..d.n],
            dim: !1,
            button: Some((if confirm { m.confirm } else { m.act }, if confirm { Hue::Coral } else { Hue::Sky })),
            notice: self.notice.as_str(),
            hint: m.detail_hint,
        };
        let out = view::detail(s, &mut self.ui, key, &spec);
        if out.activated != Some(view::BUTTON) {
            return out.damage;
        }
        if !confirm {
            self.view = View::Detail { index, confirm: true };
            return self.draw_detail(items, s, None, index, true);
        }
        match items.act(index) {
            Ok(said) => {
                self.show(View::List);
                self.reload(items);
                self.notice = said;
            }
            Err(why) => {
                self.view = View::Detail { index, confirm: false };
                self.reload(items);
                // what only the details show was dropped with the old list
                items.opened(index);
                say(&mut self.notice, why);
            }
        }
        self.ui.invalidate();
        self.draw(items, s, None)
    }
}
