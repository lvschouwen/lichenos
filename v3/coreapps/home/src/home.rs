//! The Home screen (#635): a poster-wall grid of the installed apps, a status strip and one pinned hint line
//! (docs/ui-standard.md R1 heading, R5 status lines that end, R6 hint and focus by key, R11 empty states).
use crate::apps::{AppList, NAME_MAX};
use crate::platform::{LaunchError, Platform, Sd, Status};
use core::fmt::Write;
use lichen_ui::{Grid, Hue, Key, Output, Rect, State, Surface, TextSize, Ui, NONE};

pub const COLS: usize = 2;
pub const ROWS: usize = 3;
pub const PER_PAGE: usize = COLS * ROWS;
const MARGIN: i32 = 36;
const GAP: i32 = 12;
const LINE: usize = 96;

/// A fixed text line that cuts instead of failing (no allocation, and a long name must not break the screen).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Line {
    buf: [u8; LINE],
    len: usize,
}

impl Line {
    pub const fn new() -> Self {
        Line { buf: [0; LINE], len: 0 }
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl Default for Line {
    fn default() -> Self {
        Self::new()
    }
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = LINE - self.len;
        let s = lichen_sdk::system::clip(s, room);
        self.buf[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
        Ok(())
    }
}

/// The status strip: what is true now, in plain words.
pub fn strip(status: &Status, page: usize, pages: usize) -> Line {
    let mut l = Line::new();
    let _ = match status.sd {
        Sd::Ready => l.write_str("SD card ready"),
        Sd::Missing => l.write_str("No SD card: insert one to add apps"),
        Sd::Unavailable => l.write_str("SD card not readable: take it out and put it back"),
    };
    if let Some(p) = status.battery_pct {
        let _ = write!(l, " | Battery {p}%");
    }
    if pages > 1 {
        let _ = write!(l, " | Page {} of {}", page + 1, pages);
    }
    l
}

/// A failed launch: why, and what next (R3).
pub fn launch_failure(name: &str, why: LaunchError) -> Line {
    let mut l = Line::new();
    let _ = match why {
        LaunchError::NoMemory => write!(l, "{name} did not start: not enough memory. Close an app and try again."),
        LaunchError::NotFound => write!(l, "{name} did not start: it is gone. Check the SD card."),
        LaunchError::Denied => write!(l, "{name} did not start: it is not allowed to run."),
        LaunchError::Other => write!(l, "{name} did not start. Try again."),
    };
    l
}

pub struct Home<P: Platform> {
    platform: P,
    ui: State,
    apps: AppList,
    status: Status,
    page: usize,
    notice: Line,
}

impl<P: Platform> Home<P> {
    pub fn new(platform: P) -> Self {
        let mut h = Home {
            platform,
            ui: State::new(),
            apps: AppList::new(),
            status: Status { sd: Sd::Unavailable, battery_pct: None },
            page: 0,
            notice: Line::new(),
        };
        h.refresh();
        h
    }

    pub fn apps(&self) -> &AppList {
        &self.apps
    }
    pub fn page(&self) -> usize {
        self.page
    }
    pub fn notice(&self) -> &str {
        self.notice.as_str()
    }
    pub fn platform(&mut self) -> &mut P {
        &mut self.platform
    }
    pub fn pages(&self) -> usize {
        self.apps.len().div_ceil(PER_PAGE).max(1)
    }
    /// The app under focus, by position in the list.
    pub fn focused(&self) -> Option<usize> {
        let f = self.ui.focus();
        (f != NONE).then(|| self.page * PER_PAGE + f as usize).filter(|&i| i < self.apps.len())
    }

    /// Re-reads the list and the strip (an SD card came or went). Focus follows the app, not the index (R6).
    pub fn refresh(&mut self) {
        let mut keep = [0u8; NAME_MAX];
        let kept = self.focused().and_then(|i| self.apps.get(i)).map(|n| {
            keep[..n.len()].copy_from_slice(n.as_bytes());
            n.len()
        });
        self.platform.list_apps(&mut self.apps);
        self.status = self.platform.status();
        let at = kept.and_then(|n| core::str::from_utf8(&keep[..n]).ok()).and_then(|n| self.apps.position(n));
        let at = at.unwrap_or(0);
        self.page = (at / PER_PAGE).min(self.pages() - 1);
        self.ui.set_focus((at % PER_PAGE) as u16);
        self.ui.invalidate();
    }

    /// Page switches: Down on the last occupied row goes to the next page, Up on the first row to the previous.
    /// True when the key was used.
    fn page_key(&mut self, key: Option<Key>) -> bool {
        let f = self.ui.focus();
        if f == NONE {
            return false;
        }
        let (row, col) = (f as usize / COLS, f as usize % COLS);
        let on_page = (self.apps.len() - self.page * PER_PAGE).min(PER_PAGE);
        let to = match key {
            Some(Key::Down) if row == (on_page - 1) / COLS && self.page + 1 < self.pages() => {
                let next = (self.apps.len() - (self.page + 1) * PER_PAGE).min(PER_PAGE);
                self.page += 1;
                col.min(next - 1)
            }
            Some(Key::Up) if row == 0 && self.page > 0 => {
                self.page -= 1;
                (ROWS - 1) * COLS + col
            }
            _ => return false,
        };
        self.ui.set_focus(to as u16);
        self.ui.invalidate();
        true
    }

    /// One frame: applies `key`, draws what changed, launches on Enter. The returned damage is for the compositor.
    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> Output {
        let key = if self.page_key(key) { None } else { key };
        let b = s.bounds();
        let grid = Grid::new(
            Rect::new(MARGIN, 130, b.w - 2 * MARGIN, (b.h - 130 - 150).max(0)),
            COLS as i32,
            ROWS as i32,
            GAP,
        );
        let strip_line = strip(&self.status, self.page, self.pages());
        let (apps, page, notice) = (&self.apps, self.page, self.notice);
        let line = |row: i32| Rect::new(MARGIN, b.h - 150 + row * 30, b.w - 2 * MARGIN, 20);
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), "Lichen OS", "Home");
            let first = page * PER_PAGE;
            for slot in 0..PER_PAGE {
                let Some(name) = apps.get(first + slot) else { break };
                ui.card(slot as u16, grid.cell(slot), name, hue(first + slot));
            }
            if apps.is_empty() {
                ui.label(grid.cell(0), "No apps yet: copy some onto the SD card.", TextSize::Body, true);
            }
            ui.label(line(0), strip_line.as_str(), TextSize::Body, true);
            ui.label(line(1), notice.as_str(), TextSize::Body, false);
            ui.label(line(3), "Arrows: move | Enter: open", TextSize::Body, true);
        });
        if let Some(slot) = out.activated {
            self.launch(self.page * PER_PAGE + slot as usize);
        }
        out
    }

    /// The launch request. A failure is shown, never fatal; a success clears the old notice (the app takes over).
    fn launch(&mut self, index: usize) {
        let Some(name) = self.apps.get(index) else { return };
        let mut n = [0u8; NAME_MAX];
        n[..name.len()].copy_from_slice(name.as_bytes());
        let name = core::str::from_utf8(&n[..name.len()]).unwrap_or("");
        let res = self.platform.launch(name);
        self.notice = match res {
            Ok(()) => Line::new(),
            Err(e) => launch_failure(name, e),
        };
        self.ui.invalidate();
    }
}

/// The three hues in turn: one meaning each is for the apps to assign (ui-standard 8), Home only varies them.
fn hue(i: usize) -> Hue {
    [Hue::Sky, Hue::Sun, Hue::Coral][i % 3]
}
