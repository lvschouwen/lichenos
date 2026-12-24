//! The Storage page (#836, docs/ui-standard.md R1 heading, R3 a destructive thing asks first, R5 the wait says how long
//! and ends in done or failed with what to do, R6 focus on the safe answer and one pinned hint, R8 the state is a word
//! beside its colour). The card page, then two pages before anything is erased: a warning, and the word ERASE.
use crate::storage::{size_text, CardPort, Seen, Shown};
use crate::wifiscreen::Press;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::fs::{Volume, CARD_MIN_BYTES};
use lichen_sdk::Error;
use lichen_ui::{Hue, Key, Rect, State, Surface, TextSize, Ui, NONE};

const MARGIN: i32 = 36;
const TOP: i32 = 130;
const BUTTON_H: i32 = 64;
/// The colour stripe at the left of the card's box and of a ready card's erase row.
const STRIPE: i32 = 16;
const WORD: &[u8; 5] = b"ERASE";

pub const CARD_HINT: &str = "Back: settings.";
pub const ACTION_HINT: &str = "Enter: choose. Back: settings.";
pub const WARN_HINT: &str = "Left and Right: choose. Enter: select. Back: cancel.";
pub const TYPE_HINT: &str = "Type the word. Enter: erase. Backspace: delete. Back: go back.";
pub const DONE_HINT: &str = "Enter or Back: close.";
pub const CHECK_LINE: &str = "To check the card: open Files on Home, then press C.";
pub const CHANGED: &str = "The card changed: nothing was erased. Look again.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Card,
    Warn,
    Type,
    /// The "preparing" frame: `finish` does the work once it is on the screen.
    Working,
    Done(Result<(), Error>),
}

pub struct StorageScreen<P: CardPort> {
    port: P,
    ui: State,
    page: Page,
    seen: Shown,
    typed: [u8; 5],
    len: usize,
    notice: &'static str,
}

/// What the card's box says: its title, its colour and two lines.
pub type Words = (&'static str, Option<Hue>, [&'static str; 2]);

/// A card's state in words.
pub fn words(shown: Shown) -> Words {
    let Shown::Card(c) = shown else {
        return match shown {
            Shown::NoCard => ("No card", None, ["Put an SD card in the badge.", ""]),
            // a format takes longer than a call waits: a restart now would cut it
            _ => (
                "Storage is busy",
                Some(Hue::Sun),
                ["Wait a moment.", "If this stays for some minutes, restart the badge."],
            ),
        };
    };
    match c.volume {
        Volume::Failed => ("Card failing", Some(Hue::Coral), ["It cannot be read.", "It is not erased from here."]),
        _ if c.read_only => ("Write protected", Some(Hue::Sun), ["Nothing on this card can be changed.", ""]),
        Volume::Ok if c.plain && c.bytes < CARD_MIN_BYTES => {
            ("Files only", Some(Hue::Sun), ["Too small for apps:", "they need a card of 4 GB or more."])
        }
        Volume::Ok if c.plain => {
            ("Files only", Some(Hue::Sun), ["Apps need a prepared card.", "Preparing it erases what is on it."])
        }
        Volume::Ok => ("Ready", Some(Hue::Sky), ["Apps and files are on this card.", ""]),
        v => {
            let (title, hue, about) = match v {
                Volume::Blank => ("Blank card", Hue::Sun, "Nothing was found on it."),
                Volume::Foreign => ("Other layout", Hue::Sun, "It is made for something else."),
                _ => ("Damaged", Hue::Coral, "Lichen cannot read what is on it."),
            };
            let next = if c.bytes < CARD_MIN_BYTES {
                "Too small: Lichen needs a card of 4 GB or more."
            } else {
                "Prepare it to add apps and files."
            };
            (title, Some(hue), [about, next])
        }
    }
}

/// Why the card was not prepared, and what to do.
pub fn failure(e: Error) -> [&'static str; 2] {
    const UNTOUCHED: &str = "Nothing was erased.";
    match e {
        Error::BUSY => ["The card is in use. Try again in a minute.", UNTOUCHED],
        Error::NODEV => ["The card is gone.", "Put it back and look again."],
        Error::NOSPC => ["The card is too small.", UNTOUCHED],
        Error::PERM | Error::ACCES => ["Settings may not do this.", UNTOUCHED],
        Error::TIMEDOUT => {
            ["Storage is still busy. Leave the card in.", "Restart only if this stays for some minutes."]
        }
        _ => ["The card failed while it was written.", "Prepare it again."],
    }
}

fn col(b: Rect, y: i32, h: i32) -> Rect {
    Rect::new(MARGIN, y, b.w - 2 * MARGIN, h)
}

/// The card's own box, the state at a glance: a stripe in its colour, the state as a word, the size at the right.
fn card_box(ui: &mut Ui, b: Rect, size: &str, (title, hue, lines): Words) {
    const H: i32 = 130;
    let (x, right) = (MARGIN + STRIPE + 12, b.w - MARGIN - 12);
    let at = |dy, h| Rect::new(x, TOP + dy, right - x, h);
    ui.row(NONE, col(b, TOP, H), "", "");
    if let Some(hue) = hue {
        ui.button(NONE, Rect::new(MARGIN, TOP, STRIPE, H), "", hue);
    }
    ui.label(at(10, 20), "SD card", TextSize::Body, true);
    let w = Surface::text_width(size, TextSize::Body);
    ui.label(Rect::new(right - w, TOP + 10, w, 20), size, TextSize::Body, true);
    ui.label(at(34, 40), title, TextSize::Heading, false);
    ui.label(at(80, 20), lines[0], TextSize::Body, false);
    ui.label(at(102, 20), lines[1], TextSize::Body, false);
}

/// A body line at height `y`. Not inlined: the pages have a dozen of them.
#[inline(never)]
fn line(ui: &mut Ui, b: Rect, y: i32, text: &str, dim: bool) {
    ui.label(col(b, y, 20), text, TextSize::Body, dim);
}

fn size_of(shown: Shown) -> Line {
    match shown {
        Shown::Card(c) => size_text(c.bytes),
        _ => Line::new(),
    }
}

/// The card page below the box: the room on a ready card, how to check it, and the one thing that can be done.
fn card_body(ui: &mut Ui, b: Rect, shown: Shown) {
    if let Shown::Card(Seen { volume: Volume::Ok, space, .. }) = shown {
        let mut value = Line::new();
        let used = match space {
            Some((free, total)) => {
                let _ = write!(value, "{} free", size_text(free).as_str());
                let (f, t) = ((free >> 20) as u32, ((total >> 20) as u32).max(1));
                1000 - (f.saturating_mul(1000) / t).min(1000)
            }
            None => {
                let _ = value.write_str("counting...");
                0
            }
        };
        ui.meter(col(b, 280, 30), (80, 400), "Used", used as u16, Hue::Sky, value.as_str());
        line(ui, b, 330, CHECK_LINE, true);
    }
    match shown.erasable() {
        // nothing is wrong with this card: a quiet row, low on the page, with the danger's colour as its stripe
        Some(_) if shown.whole() => {
            let r = col(b, 540, BUTTON_H);
            ui.button(NONE, Rect::new(r.x, r.y, STRIPE, r.h), "", Hue::Coral);
            ui.row(0, Rect::new(r.x + STRIPE, r.y, r.w - STRIPE, r.h), "Erase everything", "");
        }
        Some(_) => ui.button(0, col(b, 500, BUTTON_H), "Prepare this card", Hue::Sun),
        None => {}
    }
}

fn warn_body(ui: &mut Ui, b: Rect, shown: Shown) {
    let lost = if shown.whole() {
        "All apps, files and saved data on this card are lost."
    } else {
        "Whatever is on this card now is lost."
    };
    let words = ("Everything is erased", Some(Hue::Coral), [lost, "This cannot be undone."]);
    card_box(ui, b, size_of(shown).as_str(), words);
    line(ui, b, 290, "It takes about 40 seconds, minutes for a large card.", false);
    line(ui, b, 320, "Do not remove the card or switch off the badge.", false);
    let half = (b.w - 2 * MARGIN - 24) / 2;
    ui.button(0, Rect::new(MARGIN, 500, half, BUTTON_H), "Keep the card", Hue::Sky);
    ui.button(1, Rect::new(MARGIN + half + 24, 500, half, BUTTON_H), "Continue", Hue::Coral);
}

/// Five tiles that fill as the word is typed.
fn type_body(ui: &mut Ui, b: Rect, typed: &[u8]) {
    line(ui, b, TOP + 20, "Type ERASE to erase the card.", false);
    const TILE: i32 = 96;
    const GAP: i32 = 16;
    let x = (b.w - 5 * TILE - 4 * GAP) / 2;
    for i in 0..WORD.len() {
        let r = Rect::new(x + i as i32 * (TILE + GAP), 260, TILE, TILE);
        match typed.get(i..i + 1).and_then(|c| core::str::from_utf8(c).ok()) {
            Some(c) => ui.button(NONE, r, c, Hue::Coral),
            None => ui.row(NONE, r, "", ""),
        }
    }
}

fn working_body(ui: &mut Ui, b: Rect, shown: Shown) {
    let lines = ["Leave the card in.", "The badge cannot be used until this is done."];
    card_box(ui, b, size_of(shown).as_str(), ("Do not switch off", Some(Hue::Sun), lines));
    line(ui, b, 290, "This takes about 40 seconds, minutes for a large card.", false);
    line(ui, b, 320, "The screen stays as it is while it works.", true);
}

fn done_body(ui: &mut Ui, b: Rect, shown: Shown, result: Result<(), Error>) {
    let words = match result {
        Ok(()) => ("Card ready", Some(Hue::Sky), ["It is empty.", "Apps and files can go on it now."]),
        Err(e @ Error::TIMEDOUT) => ("Not finished yet", Some(Hue::Sun), failure(e)),
        Err(e) => ("Not done", Some(Hue::Coral), failure(e)),
    };
    card_box(ui, b, size_of(shown).as_str(), words);
    ui.button(0, col(b, 500, BUTTON_H), "Done", Hue::Sky);
}

impl<P: CardPort> StorageScreen<P> {
    pub fn new(mut port: P) -> Self {
        let seen = Shown::read(&mut port);
        StorageScreen { port, ui: State::new(), page: Page::Card, seen, typed: [0; 5], len: 0, notice: "" }
    }

    pub fn page(&self) -> Page {
        self.page
    }

    pub fn refocus(&mut self) {
        self.ui.invalidate();
    }

    fn go(&mut self, page: Page) {
        self.page = page;
        self.len = 0;
        self.notice = "";
        self.ui.invalidate();
        self.ui.set_focus(0);
    }

    /// Reads the card again (the app's timer). A card that is not the one on the screen ends the two pages.
    pub fn tick(&mut self) {
        if matches!(self.page, Page::Working | Page::Done(_)) {
            return;
        }
        let now = Shown::read(&mut self.port);
        let other = !now.same_card(self.seen);
        self.seen = now;
        if other && self.page != Page::Card {
            self.go(Page::Card);
            self.notice = CHANGED;
        }
    }

    /// Whether the "preparing" frame is up: the app presents it and then calls `finish`.
    pub fn working(&self) -> bool {
        self.page == Page::Working
    }

    /// Prepares the card (blocks for the whole format). Only from the `Working` page, and only the card that was shown:
    /// it is read once more here and the service checks the state again.
    pub fn finish(&mut self) {
        if self.page != Page::Working {
            return;
        }
        let now = Shown::read(&mut self.port);
        if !now.same_card(self.seen) {
            self.seen = now;
            self.go(Page::Card);
            self.notice = CHANGED;
            return;
        }
        let result = match (self.seen.erasable(), self.seen) {
            (Some(volume), Shown::Card(c)) => self.port.prepare(volume, c.generation),
            _ => Err(Error::BUSY),
        };
        self.seen = Shown::read(&mut self.port);
        self.go(Page::Done(result));
    }

    /// The word so far. A letter counts in either case.
    fn entry(&mut self, press: Press) {
        match press {
            Press::Char(c) if c.is_ascii_alphabetic() && self.len < WORD.len() => {
                self.typed[self.len] = c.to_ascii_uppercase() as u8;
                self.len += 1;
                self.notice = "";
            }
            Press::Backspace => {
                self.len = self.len.saturating_sub(1);
                self.notice = "";
            }
            Press::Key(Key::Back) => self.go(Page::Warn),
            Press::Key(Key::Enter) if self.typed[..self.len] == WORD[..] => self.go(Page::Working),
            Press::Key(Key::Enter) => self.notice = "That is not ERASE. Nothing was erased.",
            _ => {}
        }
    }

    /// One frame with the key of this wake, if any; true in the second place when the page was left.
    pub fn frame(&mut self, s: &mut Surface, press: Option<Press>) -> (Option<Rect>, bool) {
        let before = self.page;
        let mut key = None;
        match (before, press) {
            (Page::Working, _) => {}
            (Page::Type, Some(p)) => self.entry(p),
            (_, Some(Press::Key(k))) => key = Some(k),
            _ => {}
        }
        if key.is_some() {
            self.notice = "";
        }
        let shown = self.page;
        let (mut damage, out) = self.render(s, key);
        let exit = out.1 && shown == Page::Card;
        match (shown, out) {
            (Page::Card, (Some(0), _)) if self.seen.erasable().is_some() => self.go(Page::Warn),
            (Page::Warn, (Some(1), _)) => self.go(Page::Type),
            (Page::Warn, (Some(_), _) | (_, true)) | (Page::Done(_), (Some(_), _) | (_, true)) => self.go(Page::Card),
            _ => {}
        }
        // a key that opened another page: paint it now, not at the next key (R10). `go` asked for the whole surface, so
        // this damage covers the first one (merging the two links a memmove of 800 B into the image)
        if self.page != shown {
            damage = self.render(s, None).0;
        }
        (damage, exit)
    }

    /// Draws the page; answers the damage and (the widget Enter hit, Back).
    fn render(&mut self, s: &mut Surface, key: Option<Key>) -> (Option<Rect>, (Option<u16>, bool)) {
        let b = s.bounds();
        let (page, shown, notice) = (self.page, self.seen, self.notice);
        let typed = &self.typed[..self.len];
        let ready = shown.whole();
        let (subject, hint) = match page {
            Page::Card if shown.erasable().is_some() => ("Storage", ACTION_HINT),
            Page::Card => ("Storage", CARD_HINT),
            Page::Warn if ready => ("Erase this card?", WARN_HINT),
            Page::Warn => ("Prepare this card?", WARN_HINT),
            Page::Type => ("Type ERASE", TYPE_HINT),
            Page::Working => ("Preparing the card", ""),
            Page::Done(Ok(())) => ("Card prepared", DONE_HINT),
            Page::Done(Err(Error::TIMEDOUT)) => ("Card not ready yet", DONE_HINT),
            Page::Done(Err(_)) => ("Card not prepared", DONE_HINT),
        };
        let notice = if page == Page::Type && typed == WORD { "Press Enter to erase the card." } else { notice };
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            let kind = if page == Page::Card { "Settings" } else { "Storage" };
            ui.heading(col(b, MARGIN, 60), kind, subject);
            match page {
                Page::Card => {
                    card_box(ui, b, size_of(shown).as_str(), words(shown));
                    card_body(ui, b, shown);
                }
                Page::Warn => warn_body(ui, b, shown),
                Page::Type => type_body(ui, b, typed),
                Page::Working => working_body(ui, b, shown),
                Page::Done(r) => done_body(ui, b, shown, r),
            }
            line(ui, b, b.h - 90, notice, false);
            line(ui, b, b.h - 60, hint, true);
        });
        (out.damage, (out.activated, out.back))
    }
}
