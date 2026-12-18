//! The Publishers page (#864): who the owner trusts, and Revoke. There is no way to add one here: a publisher is trusted
//! only by the owner's key press at the badge when its package asks (`install`). Revoking leaves the apps it signed
//! launching and makes their next update ask again; the page says so. The page's logic is `browse`.
use crate::browse::{Browse, Detail, Items, Meta, View};
use crate::platform::{PublisherId, Trust};
use crate::screen::Frame;
use crate::text;
use alloc::vec::Vec;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{Key, Surface};

pub const HINT: &str = "Enter: details. Back: close.";
pub const DETAIL_HINT: &str = "Enter on Revoke: ask. Enter again: revoke. Back: list.";
/// What revoking does, shown on both views (R3: say what an act costs before it is asked).
pub const EFFECT: [&str; 2] = ["Its installed apps keep running.", "Its next update asks you again."];

struct Publishers<T: Trust> {
    trust: T,
    ids: Vec<PublisherId>,
}

fn line(s: &str) -> Line {
    let mut l = Line::new();
    let _ = l.write_str(s);
    l
}

impl<T: Trust> Items for Publishers<T> {
    fn meta(&self) -> Meta {
        Meta {
            kind: "Apps",
            subject: "Publishers",
            detail_kind: "Publishers",
            empty: ["You trust no publisher yet.", "A new one asks when its package installs."],
            aux: EFFECT[0],
            hint: HINT,
            detail_hint: DETAIL_HINT,
            act: "Revoke this publisher",
            confirm: "Press Enter again to revoke",
            direct: false,
        }
    }
    fn reload(&mut self) -> Result<(), &'static str> {
        self.ids = self.trust.list().map_err(text::failure).inspect_err(|_| self.ids.clear())?;
        Ok(())
    }
    fn count(&self) -> usize {
        self.ids.len()
    }
    fn row(&self, i: usize) -> (Line, Line) {
        (text::publisher_id(&self.ids[i]), line("trusted"))
    }
    fn detail(&self, i: usize) -> Option<Detail> {
        let id = self.ids.get(i)?;
        let mut lines = [Line::new(); crate::browse::DETAIL_LINES];
        lines[0] = line(EFFECT[0]);
        lines[1] = line(EFFECT[1]);
        Some(Detail { subject: text::publisher_id(id), lines, n: 2 })
    }
    fn act(&mut self, i: usize) -> Result<Line, &'static str> {
        let id = *self.ids.get(i).ok_or("That did not work: still trusted.")?;
        self.trust.revoke(id).map_err(text::revoke_failure)?;
        Ok(line("Revoked. Its apps keep running."))
    }
}

pub struct PublishersScreen<T: Trust> {
    page: Browse,
    items: Publishers<T>,
}

impl<T: Trust> PublishersScreen<T> {
    pub fn new(trust: T) -> Self {
        let mut s = PublishersScreen { page: Browse::new(), items: Publishers { trust, ids: Vec::new() } };
        s.page.reload(&mut s.items);
        s
    }

    pub fn invalidate(&mut self) {
        self.page.invalidate();
    }

    pub fn publishers(&self) -> &[PublisherId] {
        &self.items.ids
    }

    pub fn notice(&self) -> &str {
        self.page.notice.as_str()
    }

    /// Whether the revoke question is open.
    pub fn asking(&self) -> bool {
        matches!(self.page.view, View::Detail { confirm: true, .. })
    }

    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> Frame {
        self.page.frame(&mut self.items, s, key)
    }
}
