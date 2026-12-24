//! The installed apps page (docs/ui-standard.md R1 heading, R3 an act that is hard to undo asks first, R5 a failure says
//! why, R6 Back clears the question before it leaves, R11 an empty list explains): the list of apps, one app's details,
//! Remove. The page's logic is `browse`, shared with the Publishers page.
use crate::browse::{Browse, Detail, Items, Meta, View, DETAIL_LINES};
use crate::platform::{line, App, Platform, MAX_APPS, UNPREPARED};

// the number is written out on the page
const _: () = assert!(MAX_APPS == 128);
use crate::text;
use alloc::vec::Vec;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::abi::apprec::Health;
use lichen_ui::{Key, Rect, Surface};

pub const HINT: &str = "Enter: details. Back: close.";
pub const DETAIL_HINT: &str = "Enter on Remove: ask. Enter again: remove. Back: list.";

/// What a frame produced for the app loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub damage: Option<Rect>,
    /// Back left the page.
    pub exit: bool,
}

struct Apps<P: Platform> {
    platform: P,
    apps: Vec<App>,
    /// The card has no place for apps (`UNPREPARED`).
    plain: bool,
}

impl<P: Platform> Items for Apps<P> {
    fn meta(&self) -> Meta {
        Meta {
            kind: "Lichen OS",
            subject: "Installed apps",
            detail_kind: "Apps",
            empty: if self.plain {
                text::NOT_PREPARED
            } else {
                ["No apps are installed.", "Install one with its signed package."]
            },
            aux: if self.apps.len() > MAX_APPS { "Only the first 128 apps are shown." } else { "" },
            hint: HINT,
            detail_hint: DETAIL_HINT,
            act: "Remove this app",
            confirm: "Press Enter again to remove",
            direct: false,
        }
    }
    fn reload(&mut self) -> Result<(), &'static str> {
        self.apps.clear();
        let read = self.platform.list(&mut self.apps).inspect_err(|_| self.apps.clear());
        self.plain = matches!(read, Err(UNPREPARED));
        match read {
            // the page itself says it, for as long as that card is in
            Err(UNPREPARED) => Ok(()),
            r => r.map_err(text::failure),
        }
    }
    fn opened(&mut self, i: usize) {
        if let Some(a) = self.apps.get_mut(i).filter(|a| a.health == Health::Unregistered) {
            self.platform.ask(a);
        }
    }
    fn count(&self) -> usize {
        self.apps.len().min(MAX_APPS)
    }
    fn row(&self, i: usize) -> (Line, Line) {
        (line(self.apps[i].title.as_str()), text::summary(&self.apps[i]))
    }
    fn detail(&self, i: usize) -> Option<Detail> {
        let app = self.apps.get(i)?;
        let lines = text::details(app);
        let n = DETAIL_LINES - usize::from(lines[DETAIL_LINES - 1].as_str().is_empty());
        Some(Detail { subject: line(app.title.as_str()), lines, n })
    }
    fn act(&mut self, i: usize) -> Result<Line, &'static str> {
        let app = *self.apps.get(i).ok_or("That did not work. Try again.")?;
        self.platform.remove(app.id.as_str()).map_err(text::remove_failure)?;
        let mut l = Line::new();
        let _ = write!(l, "Removed {}.", app.title.as_str());
        Ok(l)
    }
}

pub struct AppsScreen<P: Platform> {
    page: Browse,
    items: Apps<P>,
}

impl<P: Platform> AppsScreen<P> {
    pub fn new(platform: P) -> Self {
        let mut s = AppsScreen {
            page: Browse::new(),
            items: Apps { platform, apps: Vec::with_capacity(MAX_APPS + 1), plain: false },
        };
        s.page.reload(&mut s.items);
        s
    }

    pub fn invalidate(&mut self) {
        self.page.invalidate();
    }

    /// The apps the page lists.
    pub fn apps(&self) -> &[App] {
        &self.items.apps[..self.items.count()]
    }

    pub fn notice(&self) -> &str {
        self.page.notice.as_str()
    }

    /// What the page says while its list is empty.
    pub fn empty(&self) -> [&'static str; 2] {
        self.items.meta().empty
    }

    /// The app whose details are open.
    pub fn open(&self) -> Option<&App> {
        match self.page.view {
            View::Detail { index, .. } => self.items.apps.get(index),
            View::List => None,
        }
    }

    /// Whether the remove question is open.
    pub fn asking(&self) -> bool {
        matches!(self.page.view, View::Detail { confirm: true, .. })
    }

    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> Frame {
        self.page.frame(&mut self.items, s, key)
    }
}
