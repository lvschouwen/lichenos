//! The Apps app's top page (#863, #864): three pages behind three buttons. Each page's platform is made when it opens
//! and dropped when Back leaves it.
use crate::install::InstallScreen;
use crate::platform::Make;
use crate::publishers::PublishersScreen;
use crate::screen::{AppsScreen, Frame};
use lichen_ui::{Hue, Key, Rect, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const BUTTONS: [(&str, &str); 3] = [
    ("Install from the card", "Packages on the SD card"),
    ("Installed apps", "Details and remove"),
    ("Publishers", "Who you trust"),
];
pub const HINT: &str = "Enter: open. Back: close.";

enum Page<M: Make> {
    Root,
    Install(InstallScreen<M::Install>),
    Installed(AppsScreen<M::Apps>),
    Publishers(PublishersScreen<M::Trust>),
}

pub struct Root<M: Make> {
    make: M,
    page: Page<M>,
    ui: State,
}

impl<M: Make> Root<M> {
    pub fn new(make: M) -> Self {
        Root { make, page: Page::Root, ui: State::new() }
    }

    pub fn invalidate(&mut self) {
        self.ui.invalidate();
        match &mut self.page {
            Page::Root => {}
            Page::Install(p) => p.invalidate(),
            Page::Installed(p) => p.invalidate(),
            Page::Publishers(p) => p.invalidate(),
        }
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
            self.ui = State::new();
            return Frame { damage: self.frame_root(s, None).damage, exit: false };
        }
        f
    }

    fn frame_root(&mut self, s: &mut Surface, key: Option<Key>) -> Frame {
        if key == Some(Key::Back) {
            return Frame { damage: None, exit: true };
        }
        let b = s.bounds();
        let w = b.w - 2 * MARGIN;
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, w, 60), "Lichen OS", "Apps");
            for (i, (label, _)) in BUTTONS.iter().enumerate() {
                ui.button(i as u16, Rect::new(MARGIN, 140 + i as i32 * 76, w, 56), label, Hue::Sky);
            }
            ui.label(Rect::new(MARGIN, b.h - 60, w, 20), HINT, TextSize::Body, true);
        });
        match out.activated {
            Some(0) => self.page = Page::Install(InstallScreen::new(self.make.install())),
            Some(1) => self.page = Page::Installed(AppsScreen::new(self.make.apps())),
            Some(2) => self.page = Page::Publishers(PublishersScreen::new(self.make.trust())),
            _ => return Frame { damage: out.damage, exit: false },
        }
        self.ui = State::new();
        self.frame(s, None)
    }
}
