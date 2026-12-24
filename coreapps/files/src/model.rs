//! The Files state machine: the folder shown, the viewer, the delete question and the card check. No drawing, no fs
//! service.
use crate::check::{Check, Step};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::fs::{Inspect, Inspection};

/// Entries one folder shows; the rest are counted and said (R11 of docs/ui-standard.md: a limit says so).
pub const MAX_ITEMS: usize = 64;
/// The longest name kept (the service cuts at 100 bytes; the screen needs far less).
pub const NAME: usize = 48;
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

#[derive(Clone, Copy)]
pub struct Item {
    name: [u8; NAME],
    len: u8,
    pub dir: bool,
    pub size: u64,
}

impl Item {
    pub fn new(name: &str, dir: bool, size: u64) -> Self {
        let name = lichen_sdk::system::clip(name, NAME);
        let mut buf = [0; NAME];
        buf[..name.len()].copy_from_slice(name.as_bytes());
        Item { name: buf, len: name.len() as u8, dir, size }
    }
    pub fn name(&self) -> &str {
        core::str::from_utf8(self.buf()).unwrap_or("")
    }
    fn buf(&self) -> &[u8] {
        &self.name[..self.len as usize]
    }
}

/// A folder's entries, folders first.
pub struct Listing {
    items: [Item; MAX_ITEMS],
    n: usize,
    /// Entries that did not fit.
    pub more: usize,
}

impl Listing {
    pub const fn new() -> Self {
        Listing { items: [Item { name: [0; NAME], len: 0, dir: false, size: 0 }; MAX_ITEMS], n: 0, more: 0 }
    }
    pub fn clear(&mut self) {
        self.n = 0;
        self.more = 0;
    }
    pub fn push(&mut self, item: Item) {
        if self.n == MAX_ITEMS {
            self.more += 1;
            return;
        }
        // folders before files, otherwise in the order the card gives
        let at = if item.dir { self.items[..self.n].iter().take_while(|i| i.dir).count() } else { self.n };
        self.items.copy_within(at..self.n, at + 1);
        self.items[at] = item;
        self.n += 1;
    }
    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    pub fn get(&self, i: usize) -> Option<&Item> {
        self.items[..self.n].get(i)
    }
}

impl Default for Listing {
    fn default() -> Self {
        Self::new()
    }
}

/// What the app needs of the card.
pub trait FilePort {
    fn list(&mut self, path: &str, out: &mut Listing) -> Result<(), FilesError>;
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
    /// Delete is asked for the item at this index.
    Confirm(usize),
    /// The card check's page.
    Check,
}

/// The system's own trees under the card's root: shown, never changed.
pub fn protected(path: &str) -> bool {
    let Some(rest) = path.strip_prefix(ROOT) else { return false };
    ["/sys", "/apps", "/data"].iter().any(|t| rest.strip_prefix(t).is_some_and(|r| r.is_empty() || r.starts_with('/')))
}

/// The two large blocks of the app, about 8 KiB. The caller makes them once and `Files` borrows them: as fields they were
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
    /// How much of `room.view` the open file fills, the first line shown, and its name and size.
    vlen: usize,
    vtop: usize,
    vname: Item,
    /// A read of the folder failed: the screen says why instead of an empty list.
    err: Option<FilesError>,
    /// The focus moves to the top: a folder was entered or left.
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
            vlen: 0,
            vtop: 0,
            vname: Item::new("", false, 0),
            err: None,
            reset: true,
            check: Check::new(),
            unclosed: false,
        };
        f.set_path(ROOT);
        f.reload();
        f
    }

    fn set_path(&mut self, p: &str) {
        self.path[..p.len()].copy_from_slice(p.as_bytes());
        self.plen = p.len();
    }
    pub fn path(&self) -> &str {
        core::str::from_utf8(&self.path[..self.plen]).unwrap_or(ROOT)
    }
    pub fn list(&self) -> &Listing {
        &self.room.list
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
    /// Whether the focus was sent back to the first row (a folder changed); reading it clears it.
    pub fn take_reset(&mut self) -> bool {
        core::mem::take(&mut self.reset)
    }
    pub fn viewing(&self) -> (&Item, &[u8], usize) {
        (&self.vname, &self.room.view[..self.vlen], self.vtop)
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

    /// Some time went by: a running check is asked how far it is, a folder is read again.
    pub fn tick(&mut self) {
        match self.mode {
            Mode::Check if self.check.running() => self.inspect(Inspect::Status),
            Mode::Browse => self.reload(),
            _ => {}
        }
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
                self.reload();
            }
            _ => {}
        }
    }

    /// Reads the folder again (the card came or went, a file was deleted). Not on the check's page: a running check has
    /// the card.
    pub fn reload(&mut self) {
        if self.mode == Mode::Check {
            return;
        }
        self.room.list.clear();
        let path = self.path;
        let path = core::str::from_utf8(&path[..self.plen]).unwrap_or(ROOT);
        self.err = self.port.list(path, &mut self.room.list).err();
        if self.at_top() {
            self.unclosed = self.err.is_none() && self.port.inspect(Inspect::Status).is_ok_and(|i| i.unclosed);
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

    /// One key at the focused row `at`. True when the app should end (Back at the card's top folder).
    pub fn press(&mut self, press: Press, at: usize) -> bool {
        use lichen_ui::Key;
        let confirm = matches!(self.mode, Mode::Confirm(_));
        if !confirm || press != Press::Key(Key::Enter) {
            // a notice ends with the next key (R5)
            self.notice = Line::new();
        }
        match (self.mode, press) {
            (Mode::Browse, Press::Key(Key::Back)) => return self.up(),
            (Mode::Browse, Press::Key(Key::Enter)) => self.open(at),
            (Mode::Browse, Press::Delete) => self.ask(at),
            (Mode::Browse, Press::Check) if self.at_top() => {
                self.check = Check::new();
                self.mode = Mode::Check;
                self.reset = true;
            }
            (Mode::Check, Press::Key(k)) => self.check_key(k),
            (Mode::View, Press::Key(Key::Back)) => self.mode = Mode::Browse,
            (Mode::View, Press::Key(Key::Down)) => self.scroll(1),
            (Mode::View, Press::Key(Key::Up)) => self.scroll(-1),
            (Mode::Confirm(i), Press::Key(Key::Enter)) => self.delete(i),
            (Mode::Confirm(_), _) => {
                self.mode = Mode::Browse;
                self.say("Not deleted.");
            }
            _ => {}
        }
        false
    }

    fn up(&mut self) -> bool {
        let p = self.path();
        let Some(cut) = p.rfind('/').filter(|_| p.len() > ROOT.len()) else { return true };
        self.plen = cut;
        self.reload();
        self.reset = true;
        false
    }

    fn open(&mut self, at: usize) {
        let Some(item) = self.room.list.get(at).copied() else { return };
        let mut buf = [0; PATH];
        let Some(n) = self.join(item.name(), &mut buf) else { return self.say("That name is too long to open.") };
        let path = core::str::from_utf8(&buf[..n]).unwrap_or("");
        if item.dir {
            self.set_path(path);
            self.reload();
            self.reset = true;
            return;
        }
        match self.port.read(path, &mut self.room.view) {
            Ok(len) => {
                self.vlen = len;
                self.vtop = 0;
                self.vname = item;
                self.mode = Mode::View;
            }
            Err(e) => self.say(failure(e, "open")),
        }
    }

    fn ask(&mut self, at: usize) {
        let Some(item) = self.room.list.get(at) else { return };
        if protected(self.path()) {
            self.say("This folder belongs to the system: it can be looked at, not changed.");
            return;
        }
        let mut l = Line::new();
        let _ = write!(l, "Delete {}? Enter: yes. Other key: no.", item.name());
        self.notice = l;
        self.mode = Mode::Confirm(at);
    }

    fn delete(&mut self, at: usize) {
        self.mode = Mode::Browse;
        let Some(item) = self.room.list.get(at).copied() else { return };
        let mut buf = [0; PATH];
        let Some(n) = self.join(item.name(), &mut buf) else { return self.say("That name is too long to delete.") };
        let path = core::str::from_utf8(&buf[..n]).unwrap_or("");
        match self.port.remove(path) {
            Ok(()) => {
                self.reload();
                self.reset = true;
                let mut l = Line::new();
                let _ = write!(l, "Deleted {}.", item.name());
                self.notice = l;
            }
            Err(e) => self.say(failure(e, "delete")),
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
