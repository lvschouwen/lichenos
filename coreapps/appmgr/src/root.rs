//! The Apps app's top page (#863, #864): three pages behind three buttons. Each page's platform is made when it opens
//! and dropped when Back leaves it.
use crate::browse::{Browse, Detail, Items, Meta};
use crate::install::InstallScreen;
use crate::platform::Make;
use crate::publishers::PublishersScreen;
use crate::screen::{AppsScreen, Frame};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_ui::{Key, Surface};

const PAGES: [(&str, &str); 3] =
    [("Install from the card", "Packages"), ("Installed apps", "Remove"), ("Publishers", "Revoke")];
pub const HINT: &str = "Enter: open. Back: close.";

// One value in the root; a Box would pull the allocator's code into the 64 KiB place for nothing.
#[allow(clippy::large_enum_variant)]
enum Page<M: Make> {
    Root,
    Install(InstallScreen<M::Install>),
    Installed(AppsScreen<M::Apps>),
    Publishers(PublishersScreen<M::Trust>),
}

pub struct Root<M: Make> {
    make: M,
    page: Page<M>,
    menu: Browse,
    menu_items: Menu,
}

impl<M: Make> Root<M> {
    pub fn new(make: M) -> Self {
        Root { make, page: Page::Root, menu: Browse::new(), menu_items: Menu { chosen: None } }
    }

    pub fn invalidate(&mut self) {
        self.menu.invalidate();
        match &mut self.page {
            Page::Root => {}
            Page::Install(p) => p.invalidate(),
            Page::Installed(p) => p.invalidate(),
            Page::Publishers(p) => p.invalidate(),
        }
    }

    /// Whether the kernel's question is on the screen. Its answer is a key that only the kernel sees, so the app looks
    /// soon enough for the page to follow it at once.
    pub fn asking(&self) -> bool {
        matches!(&self.page, Page::Install(p) if p.question().is_some())
    }

    /// Whether an install is being followed: the app reads its state often.
    pub fn busy(&self) -> bool {
        matches!(&self.page, Page::Install(p) if p.busy())
    }

    pub fn refresh(&mut self) {
        if let Page::Install(p) = &mut self.page {
            p.refresh();
        }
    }

    /// Which page is open: 0 the top page, 1 install, 2 installed apps, 3 publishers.
    pub fn page(&self) -> u8 {
        match self.page {
            Page::Root => 0,
            Page::Install(_) => 1,
            Page::Installed(_) => 2,
            Page::Publishers(_) => 3,
        }
    }

    /// One frame; `exit` only when Back leaves the app from the top page.
    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> Frame {
        let f = match &mut self.page {
            Page::Root => return self.frame_root(s, key),
            Page::Install(p) => p.frame(s, key),
            Page::Installed(p) => p.frame(s, key),
            Page::Publishers(p) => p.frame(s, key),
        };
        if f.exit {
            self.page = Page::Root;
            self.menu.invalidate();
            return Frame { damage: self.frame_root(s, None).damage, exit: false };
        }
        f
    }

    fn frame_root(&mut self, s: &mut Surface, key: Option<Key>) -> Frame {
        let f = self.menu.frame(&mut self.menu_items, s, key);
        match self.menu_items.chosen.take() {
            Some(0) => self.page = Page::Install(InstallScreen::new(self.make.install())),
            Some(1) => self.page = Page::Installed(AppsScreen::new(self.make.apps())),
            Some(2) => self.page = Page::Publishers(PublishersScreen::new(self.make.trust())),
            _ => return f,
        }
        self.menu.invalidate();
        self.frame(s, None)
    }
}

/// The top page's three rows: Enter on one chooses it (the root reads `chosen` after the frame).
struct Menu {
    chosen: Option<usize>,
}

impl Items for Menu {
    fn meta(&self) -> Meta {
        Meta {
            kind: "Lichen OS",
            subject: "Apps",
            detail_kind: "",
            empty: ["", ""],
            aux: "",
            hint: HINT,
            detail_hint: "",
            act: "",
            confirm: "",
            direct: true,
        }
    }
    fn reload(&mut self) -> Result<(), &'static str> {
        Ok(())
    }
    fn count(&self) -> usize {
        PAGES.len()
    }
    fn row(&self, i: usize) -> (Line, Line) {
        let (mut label, mut value) = (Line::new(), Line::new());
        let _ = label.write_str(PAGES[i].0);
        let _ = value.write_str(PAGES[i].1);
        (label, value)
    }
    fn detail(&self, _: usize) -> Option<Detail> {
        None
    }
    fn act(&mut self, i: usize) -> Result<Line, &'static str> {
        self.chosen = Some(i);
        Ok(Line::new())
    }
}
