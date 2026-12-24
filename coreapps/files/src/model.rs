//! The Files state machine: the folder shown and how it is read, the viewer, the delete question and the card check. No
//! drawing, no fs service.
//!
//! **A folder is read in parts** (#980): `work` takes some entries at a time, so a folder with thousands leaves room for
//! keys, and only the entries around the focus are kept (`listing`). A walk past them reads the folder again around the
//! new place. By itself the app only looks whether the folder is still what the list was built from; that ends at a key.
use crate::check::{Check, Step};
use crate::listing::{fit, Item, Listing, Place, MOST, ROWS};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::fs::{Inspect, Inspection};

/// Entries one `work` takes: a few milliseconds.
pub const PART: usize = 32;
/// The bytes of a file the viewer reads.
pub const VIEW_MAX: usize = 4096;
/// The longest path (`lichen_sdk::fs::PATH_MAX`).
pub const PATH: usize = 116;
/// The card as clients name it.
pub const ROOT: &str = "/sd";
/// Characters per viewer line at the body size.
pub const COLS: usize = 60;
/// Viewer lines per screen.
pub const LINES: usize = 16;
/// Characters of a name that fit in the delete question, which is one line of `COLS`.
const ASKED: usize = COLS - "Delete ? Enter: yes. Other key: no.".len();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilesError {
    /// No card, or the storage service does not answer.
    Unavailable,
    /// The service refused (a system tree, or no right).
    Denied,
    NotFound,
    /// A folder that is not empty.
    NotEmpty,
    /// Something else has the card: an open file, or a check.
    Busy,
    /// The card has nothing the service can do this on.
    Unsupported,
    Failed,
}

/// What the app needs of the card.
pub trait FilePort {
    /// Begins to read the folder at `path`; one that was being read is given up.
    fn open_dir(&mut self, path: &str) -> Result<(), FilesError>;
    /// The next entry of that folder; None when there are no more. After None and after an error nothing is open.
    fn next(&mut self) -> Result<Option<Item>, FilesError>;
    /// Gives up the folder that is being read, if any.
    fn close_dir(&mut self);
    /// Up to `buf.len()` bytes from the start of the file.
    fn read(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, FilesError>;
    fn remove(&mut self, path: &str) -> Result<(), FilesError>;
    /// Asks for the card check, for how it stands, or for its end.
    fn inspect(&mut self, act: Inspect) -> Result<Inspection, FilesError>;
}

/// The keys the app uses: the UI's, Delete, and C for the card check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    Key(lichen_ui::Key),
    Delete,
    Check,
}

/// A key code as a press: Backspace and Delete delete, C checks, the rest as the UI maps it.
pub fn press_of(code: u16) -> Option<Press> {
    match code {
        0x2A | 0x4C => Some(Press::Delete),
        0x06 => Some(Press::Check),
        c => lichen_home::keys::ui_key(c).map(Press::Key),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Browse,
    /// A text file is open.
    View,
    /// Delete is asked for one entry (`Files::asked`).
    Confirm,
    /// The card check's page.
    Check,
}

/// The system's own trees under the card's root: shown, never changed.
pub fn protected(path: &str) -> bool {
    let Some(rest) = path.strip_prefix(ROOT) else { return false };
    ["/sys", "/apps", "/data"].iter().any(|t| rest.strip_prefix(t).is_some_and(|r| r.is_empty() || r.starts_with('/')))
}

/// Why the folder is being read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Why {
    /// The person waits for the list.
    Open,
    /// It changed by itself: the old list stays on the screen until the new one is there.
    Refresh,
    /// Only to see whether it is still what the list was built from.
    Look,
}

/// A folder that is being read.
struct Reading {
    why: Why,
    /// Rows from the place it is read around to the one that gets the focus.
    step: isize,
    open: bool,
    seen: usize,
    sum: u32,
}

/// The two large blocks of the app, about 10 KiB. The caller makes them once and `Files` borrows them: as fields they were
/// copied with every move of the value on its way to its place, and each copy was one more 8 KiB of stack (#980).
pub struct Room {
    list: Listing,
    /// The open file's bytes.
    view: [u8; VIEW_MAX],
}
impl Room {
    pub const fn new() -> Self {
        Room { list: Listing::new(), view: [0; VIEW_MAX] }
    }
}
impl Default for Room {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Files<'a, P: FilePort> {
    port: P,
    room: &'a mut Room,
    path: [u8; PATH],
    plen: usize,
    mode: Mode,
    notice: Line,
    /// The entry with the focus, by its number in the folder.
    at: usize,
    reading: Option<Reading>,
    /// What the list was built from (`Item::mix`).
    sum: u32,
    /// How much of `room.view` the open file fills, and the first line shown.
    vlen: usize,
    vtop: usize,
    /// The open file, or the entry that a delete is asked for.
    item: Item,
    /// A read of the folder failed: the screen says why instead of an empty list.
    err: Option<FilesError>,
    /// Another page: a folder was entered or left, or the check's page opened or closed.
    reset: bool,
    check: Check,
    /// The card is marked "not closed"; looked at with the top folder.
    unclosed: bool,
}

impl<'a, P: FilePort> Files<'a, P> {
    pub fn new(port: P, room: &'a mut Room) -> Self {
        let mut f = Files {
            port,
            room,
            path: [0; PATH],
            plen: 0,
            mode: Mode::Browse,
            notice: Line::new(),
            at: 0,
            reading: None,
            sum: 0,
            vlen: 0,
            vtop: 0,
            item: Item::new("", false, 0),
            err: None,
            reset: true,
            check: Check::new(),
            unclosed: false,
        };
        f.set_path(ROOT);
        f.begin(Why::Open, Place::First, 0);
        f
    }

    fn set_path(&mut self, p: &str) {
        self.path[..p.len()].copy_from_slice(p.as_bytes());
        self.plen = p.len();
    }
    pub fn path(&self) -> &str {
        core::str::from_utf8(&self.path[..self.plen]).unwrap_or(ROOT)
    }
    /// The card under the app, for a test that changes it.
    #[doc(hidden)]
    pub fn port_mut<T>(&mut self, f: impl FnOnce(&mut P) -> T) -> T {
        f(&mut self.port)
    }
    pub fn list(&self) -> &Listing {
        &self.room.list
    }
    /// The entry with the focus, by its number in the folder.
    pub fn focus(&self) -> usize {
        self.at
    }
    /// The entry that a delete is asked for.
    pub fn asked(&self) -> &Item {
        &self.item
    }
    pub fn mode(&self) -> Mode {
        self.mode
    }
    pub fn notice(&self) -> &str {
        self.notice.as_str()
    }
    pub fn error(&self) -> Option<FilesError> {
        self.err
    }
    /// Whether another page is shown now (a folder was entered or left); reading it clears it.
    pub fn take_reset(&mut self) -> bool {
        core::mem::take(&mut self.reset)
    }
    pub fn viewing(&self) -> (&Item, &[u8], usize) {
        (&self.item, &self.room.view[..self.vlen], self.vtop)
    }

    pub fn at_top(&self) -> bool {
        self.plen == ROOT.len()
    }
    pub fn check(&self) -> &Check {
        &self.check
    }
    /// Whether the top folder offers the check: the badge lost its power while it wrote to this card.
    pub fn offers_check(&self) -> bool {
        self.unclosed && self.mode != Mode::Check && self.at_top()
    }

    /// Some time went by: a running check is asked how far it is, the folder is looked at again. True when there is
    /// something new to show.
    pub fn tick(&mut self) -> bool {
        match self.mode {
            Mode::Check if self.check.running() => self.inspect(Inspect::Status),
            Mode::Browse if self.reading.is_none() => {
                self.begin(Why::Look, Place::First, 0);
                return false;
            }
            _ => return false,
        }
        true
    }

    /// Something is being read: `work` goes on with it.
    pub fn busy(&self) -> bool {
        self.reading.is_some()
    }
    /// The list is being built. Until it is there, only `press` with Back means anything.
    pub fn building(&self) -> bool {
        self.reading.as_ref().is_some_and(|r| r.why != Why::Look)
    }
    /// Somebody waits for the list that is being built.
    pub fn hurry(&mut self) {
        if let Some(r) = self.reading.as_mut().filter(|r| r.why == Why::Refresh) {
            r.why = Why::Open;
        }
    }
    /// The entries read so far of a folder that the person waits for.
    pub fn waited_for(&self) -> Option<usize> {
        self.reading.as_ref().filter(|r| r.why == Why::Open).map(|r| r.seen)
    }

    fn begin(&mut self, why: Why, around: Place, step: isize) {
        self.port.close_dir();
        if why != Why::Look {
            self.room.list.begin(around);
        }
        self.reading = Some(Reading { why, step, open: false, seen: 0, sum: 0 });
    }

    /// Goes on with what is being read, `PART` entries at most. True when there is something new to show.
    pub fn work(&mut self) -> bool {
        let Some(mut r) = self.reading.take() else { return false };
        match self.read_on(&mut r) {
            Ok(false) => {
                self.reading = Some(r);
                false
            }
            Ok(true) => self.read(r),
            Err(e) => self.not_read(r.why, e),
        }
    }

    /// True at the folder's end.
    fn read_on(&mut self, r: &mut Reading) -> Result<bool, FilesError> {
        if !r.open {
            let path = self.path;
            self.port.open_dir(core::str::from_utf8(&path[..self.plen]).unwrap_or(ROOT))?;
            r.open = true;
        }
        for _ in 0..PART {
            let Some(item) = self.port.next()? else { return Ok(true) };
            r.sum = item.mix(r.sum);
            r.seen += 1;
            if r.why != Why::Look && r.seen <= MOST {
                self.room.list.push(item);
            }
        }
        Ok(false)
    }

    fn read(&mut self, r: Reading) -> bool {
        let unclosed = self.at_top() && self.port.inspect(Inspect::Status).is_ok_and(|i| i.unclosed);
        let news = core::mem::replace(&mut self.unclosed, unclosed) != unclosed;
        if r.why == Why::Look {
            if self.err.is_some() || r.sum != self.sum || r.seen.min(MOST) != self.room.list.len() {
                let here = self.here();
                self.begin(Why::Refresh, here, 0);
            }
            return news;
        }
        self.err = None;
        self.sum = r.sum;
        let last = self.room.list.len().saturating_sub(1);
        self.at = self.room.list.lead().saturating_add_signed(r.step).min(last);
        true
    }

    fn not_read(&mut self, why: Why, e: FilesError) -> bool {
        if why == Why::Look && self.err == Some(e) {
            return false;
        }
        // empty, but it still knows its place for when the card is back
        let here = self.here();
        self.room.list.begin(here);
        self.err = Some(e);
        self.at = 0;
        self.unclosed = false;
        true
    }

    /// Where the focus is; what the list was last read around when it holds nothing.
    fn here(&self) -> Place {
        self.room.list.get(self.at).map_or(self.room.list.around(), |i| Place::At(*i))
    }

    /// Moves the focus `by` rows, a page at most; one row past either end comes in at the other, more rows end there.
    pub fn walk(&mut self, by: isize) {
        let (at, n) = (self.at, self.room.list.len());
        if self.mode != Mode::Browse || self.building() || n == 0 {
            return;
        }
        let by = by.clamp(-(ROWS as isize), ROWS as isize);
        let to = match by {
            -1 if at == 0 => n - 1,
            1 if at == n - 1 => 0,
            _ => at.saturating_add_signed(by).min(n - 1),
        };
        self.notice = Line::new();
        // whatever a screen can show around it
        let (first, last) = (to.saturating_sub(ROWS - 1), (to + ROWS - 1).min(n - 1));
        let kept = self.room.list.kept();
        if kept.contains(&first) && kept.contains(&last) {
            self.at = to;
            return;
        }
        // read again around it, or the kept entry next to it, or that end of the folder
        let near = to.clamp(kept.start, kept.end - 1);
        let (around, step) = match self.room.list.place(near) {
            _ if to == 0 => (Place::First, 0),
            _ if to == n - 1 => (Place::Last, -1),
            Some((place, extra)) => (place, to as isize - near as isize + extra as isize),
            None => (Place::First, 0),
        };
        self.begin(Why::Open, around, step);
    }

    fn inspect(&mut self, act: Inspect) {
        let r = self.port.inspect(act);
        self.check.answer(r, act == Inspect::Stop);
    }

    /// A key on the check's page: Enter is its one button, Back stops a running check and else leaves.
    fn check_key(&mut self, key: lichen_ui::Key) {
        use lichen_ui::Key;
        match (self.check.step, key) {
            (Step::Offer, Key::Enter) => self.inspect(Inspect::Start),
            (Step::Running { stopping: false, .. }, Key::Enter | Key::Back) => self.inspect(Inspect::Stop),
            (Step::Offer, Key::Back) | (Step::Over(_), Key::Enter | Key::Back) => {
                self.mode = Mode::Browse;
                self.reset = true;
                let here = self.here();
                self.begin(Why::Open, here, 0);
            }
            _ => {}
        }
    }

    /// The path of `name` inside the folder shown; None when it would pass `PATH`.
    fn join(&self, name: &str, out: &mut [u8; PATH]) -> Option<usize> {
        let (p, n) = (self.path().as_bytes(), name.as_bytes());
        let len = p.len() + 1 + n.len();
        if len > PATH {
            return None;
        }
        out[..p.len()].copy_from_slice(p);
        out[p.len()] = b'/';
        out[p.len() + 1..len].copy_from_slice(n);
        Some(len)
    }

    fn say(&mut self, text: &str) {
        self.notice = Line::new();
        let _ = self.notice.write_str(text);
    }

    /// One key, for the entry with the focus. True when the app should end (Back at the card's top folder).
    pub fn press(&mut self, press: Press) -> bool {
        use lichen_ui::Key;
        if self.building() && press != Press::Key(Key::Back) {
            return false;
        }
        // a look gives way: it is made again after a while
        self.port.close_dir();
        self.reading = None;
        // a notice ends with the next key (R5)
        self.notice = Line::new();
        match (self.mode, press) {
            (Mode::Browse, Press::Key(Key::Back)) => return self.up(),
            (Mode::Browse, Press::Key(Key::Enter)) => self.open(),
            (Mode::Browse, Press::Key(Key::Up)) => self.walk(-1),
            (Mode::Browse, Press::Key(Key::Down)) => self.walk(1),
            (Mode::Browse, Press::Delete) => self.ask(),
            (Mode::Browse, Press::Check) if self.at_top() => {
                self.check = Check::new();
                self.mode = Mode::Check;
                self.reset = true;
            }
            (Mode::Check, Press::Key(k)) => self.check_key(k),
            (Mode::View, Press::Key(Key::Back)) => self.mode = Mode::Browse,
            (Mode::View, Press::Key(Key::Down)) => self.scroll(1),
            (Mode::View, Press::Key(Key::Up)) => self.scroll(-1),
            (Mode::View, Press::Key(Key::Right)) => self.scroll(LINES as isize),
            (Mode::View, Press::Key(Key::Left)) => self.scroll(-(LINES as isize)),
            (Mode::Confirm, Press::Key(Key::Enter)) => self.delete(),
            (Mode::Confirm, _) => {
                self.mode = Mode::Browse;
                self.say("Not deleted.");
            }
            _ => {}
        }
        false
    }

    /// To the folder above, with the focus on the one that is left.
    fn up(&mut self) -> bool {
        let p = self.path();
        let Some(cut) = p.rfind('/').filter(|_| p.len() > ROOT.len()) else { return true };
        let left = Place::At(Item::new(&p[cut + 1..], true, 0));
        self.plen = cut;
        self.reset = true;
        self.begin(Why::Open, left, 0);
        false
    }

    /// The path of `item`, for the service; None when it cannot be named: too long, or its name was cut.
    fn path_of(&self, item: &Item, out: &mut [u8; PATH]) -> Option<usize> {
        if item.cut {
            None
        } else {
            self.join(item.name(), out)
        }
    }

    fn open(&mut self) {
        let Some(item) = self.room.list.get(self.at).copied() else { return };
        let mut buf = [0; PATH];
        let Some(n) = self.path_of(&item, &mut buf) else { return self.say("That name is too long to open.") };
        let path = core::str::from_utf8(&buf[..n]).unwrap_or("");
        if item.dir {
            self.set_path(path);
            self.reset = true;
            return self.begin(Why::Open, Place::First, 0);
        }
        match self.port.read(path, &mut self.room.view) {
            Ok(len) => {
                self.vlen = len;
                self.vtop = 0;
                self.item = item;
                self.mode = Mode::View;
            }
            Err(e) => self.trouble(e, "open"),
        }
    }

    /// Says why a step failed; when its entry is gone, the folder is read again.
    fn trouble(&mut self, e: FilesError, what: &str) {
        self.say(failure(e, what));
        if e == FilesError::NotFound {
            let here = self.here();
            self.begin(Why::Refresh, here, 0);
        }
    }

    fn ask(&mut self) {
        let Some(item) = self.room.list.get(self.at).copied() else { return };
        if protected(self.path()) {
            self.say("This folder belongs to the system: it can be looked at, not changed.");
            return;
        }
        let mut l = Line::new();
        let _ = write!(l, "Delete {}? Enter: yes. Other key: no.", fit(item.name(), ASKED).as_str());
        self.notice = l;
        self.item = item;
        self.mode = Mode::Confirm;
    }

    fn delete(&mut self) {
        self.mode = Mode::Browse;
        let item = self.item;
        let mut buf = [0; PATH];
        let Some(n) = self.path_of(&item, &mut buf) else { return self.say("That name is too long to delete.") };
        let path = core::str::from_utf8(&buf[..n]).unwrap_or("");
        match self.port.remove(path) {
            Ok(()) => {
                // the focus goes to what follows it, or to the new last one
                self.begin(Why::Open, Place::At(item), 0);
                let mut l = Line::new();
                let _ = write!(l, "Deleted {}.", fit(item.name(), COLS - 9).as_str());
                self.notice = l;
            }
            Err(e) => self.trouble(e, "delete"),
        }
    }

    fn scroll(&mut self, by: isize) {
        let lines = view_lines(&self.room.view[..self.vlen]).count();
        let top = self.vtop as isize + by;
        self.vtop = top.clamp(0, lines.saturating_sub(LINES) as isize) as usize;
    }
}

/// What a failed step says, with what to do (R3).
fn failure(e: FilesError, what: &str) -> &'static str {
    match (e, what) {
        (FilesError::Unavailable, _) => "The card is not available: check that it is in the badge.",
        (FilesError::Denied, "delete") => "The system does not allow deleting that.",
        (FilesError::Denied, _) => "The system does not allow opening that.",
        (FilesError::NotFound, _) => "It is gone: the folder was read again.",
        (FilesError::NotEmpty, _) => "That folder is not empty: delete what is inside first.",
        (FilesError::Busy, _) => "The card is in use. Try again in a moment.",
        (FilesError::Failed | FilesError::Unsupported, "delete") => "Deleting failed. Try again.",
        (FilesError::Failed | FilesError::Unsupported, _) => "Opening failed. Try again.",
    }
}

/// The text lines of a viewed file, cut at `COLS` characters; each is printable ASCII with anything else shown as `.`.
/// A file that is mostly not text yields no lines (`is_text`).
pub fn view_lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = data;
    core::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = rest.iter().position(|&b| b == b'\n').map_or(rest.len(), |p| p.min(COLS));
        let end = end.min(COLS);
        let line = &rest[..end];
        let skip = if rest.get(end) == Some(&b'\n') { end + 1 } else { end };
        rest = &rest[skip..];
        Some(line.strip_suffix(b"\r").unwrap_or(line))
    })
}

/// Whether the bytes read as text: printable ASCII, tabs and line ends, with a small allowance for others (UTF-8).
pub fn is_text(data: &[u8]) -> bool {
    let odd = data.iter().filter(|&&b| b == 0 || (b < 32 && !matches!(b, b'\n' | b'\r' | b'\t'))).count();
    odd == 0
}
