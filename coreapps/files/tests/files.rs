//! Files on a scripted card: browsing, the viewer, the delete question and what a refusal says.
use lichen_files::listing::Item;
use lichen_files::model::{
    is_text, protected, view_lines, FilePort, Files, FilesError, Mode, Press, Room, COLS, ROOT, VIEW_MAX,
};
use lichen_files::screen::{size_text, subject, FilesScreen};
use lichen_sdk::fs::{Inspect, InspectState, Inspection};
use lichen_ui::{Key, Surface};

#[path = "files/check.rs"]
mod check;
#[path = "files/long.rs"]
mod long;

use std::cell::RefCell;
use std::rc::Rc;

#[derive(Default)]
struct Card {
    /// (path of the folder, entries)
    dirs: Vec<(String, Vec<(String, bool, u64)>)>,
    files: Vec<(String, Vec<u8>)>,
    removed: Vec<String>,
    refuse: Option<FilesError>,
    /// What the card check answers, in order; the last one stays. None at all: this card cannot be checked.
    answers: Vec<Result<Inspection, FilesError>>,
    asked: Rc<RefCell<Vec<Inspect>>>,
    /// The folder that is being read, how far, and how many times one was opened.
    dir: Option<(String, usize)>,
    opened: usize,
    /// Reading fails after so many entries of a folder.
    fails_at: Option<usize>,
}

impl FilePort for Card {
    fn open_dir(&mut self, path: &str) -> Result<(), FilesError> {
        assert!(self.dir.is_none(), "the folder before this one is still open");
        self.opened += 1;
        if let Some(e) = self.refuse.filter(|_| path == ROOT) {
            return Err(e);
        }
        self.dirs.iter().find(|d| d.0 == path).ok_or(FilesError::NotFound)?;
        self.dir = Some((path.into(), 0));
        Ok(())
    }
    fn next(&mut self) -> Result<Option<Item>, FilesError> {
        let (path, at) = self.dir.as_mut().expect("a folder is open");
        let (_, items) = self.dirs.iter().find(|d| d.0 == *path).unwrap();
        if self.fails_at == Some(*at) {
            self.dir = None;
            return Err(FilesError::Unavailable);
        }
        let Some((n, dir, size)) = items.get(*at) else {
            self.dir = None;
            return Ok(None);
        };
        *at += 1;
        Ok(Some(Item::new(n, *dir, *size)))
    }
    fn close_dir(&mut self) {
        self.dir = None;
    }
    fn read(&mut self, path: &str, buf: &mut [u8]) -> Result<usize, FilesError> {
        let (_, data) = self.files.iter().find(|f| f.0 == path).ok_or(FilesError::NotFound)?;
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok(n)
    }
    fn remove(&mut self, path: &str) -> Result<(), FilesError> {
        if let Some(e) = self.refuse {
            return Err(e);
        }
        self.removed.push(path.into());
        let (dir, name) = path.rsplit_once('/').unwrap();
        if let Some(d) = self.dirs.iter_mut().find(|d| d.0 == dir) {
            d.1.retain(|e| e.0 != name);
        }
        Ok(())
    }
    fn inspect(&mut self, act: Inspect) -> Result<Inspection, FilesError> {
        self.asked.borrow_mut().push(act);
        match self.answers.len() {
            0 => Err(FilesError::Unsupported),
            1 => self.answers[0],
            _ => self.answers.remove(0),
        }
    }
}

fn card() -> Card {
    Card {
        dirs: vec![
            (
                "/sd".into(),
                vec![("notes.txt".into(), false, 12), ("music".into(), true, 0), ("blob.bin".into(), false, 4)],
            ),
            ("/sd/music".into(), vec![]),
            ("/sd/apps".into(), vec![("x".into(), true, 0)]),
        ],
        files: vec![("/sd/notes.txt".into(), b"hello\nworld\n".to_vec()), ("/sd/blob.bin".into(), vec![0, 1, 2, 3])],
        ..Card::default()
    }
}

/// The blocks a test's Files borrows, for as long as the test runs.
fn room() -> &'static mut Room {
    Box::leak(Box::new(Room::new()))
}

fn key(k: Key) -> Press {
    Press::Key(k)
}

/// Reads on until nothing is being read.
fn settle(f: &mut Files<Card>) {
    while f.busy() {
        f.work();
    }
}
fn open(c: Card) -> Files<'static, Card> {
    let mut f = Files::new(c, room());
    settle(&mut f);
    f
}
/// One key with the focus on row `at` of the folder; true when the app ends.
fn press(f: &mut Files<Card>, p: Press, at: usize) -> bool {
    while f.focus() != at {
        f.walk(1);
        settle(f);
    }
    let end = f.press(p);
    settle(f);
    end
}
fn names(f: &Files<Card>) -> Vec<String> {
    f.list().kept().map(|i| f.list().get(i).unwrap().name().into()).collect()
}

#[test]
fn folders_come_first_and_enter_opens_a_folder_and_back_goes_up() {
    let mut f = open(card());
    assert_eq!(names(&f), ["music", "blob.bin", "notes.txt"]);
    assert!(!press(&mut f, key(Key::Enter), 0));
    assert_eq!(f.path(), "/sd/music");
    assert!(f.take_reset());
    assert!(f.list().is_empty());
    assert!(!press(&mut f, key(Key::Back), 0), "Back goes up");
    assert_eq!(f.path(), "/sd");
    assert!(press(&mut f, key(Key::Back), 0), "Back at the top leaves the app");
}

#[test]
fn a_text_file_is_viewed_scrolled_and_closed() {
    let mut f = open(card());
    press(&mut f, key(Key::Enter), 2);
    assert_eq!(f.mode(), Mode::View);
    let (item, data, top) = f.viewing();
    assert_eq!((item.name(), top), ("notes.txt", 0));
    let lines: Vec<&[u8]> = view_lines(data).collect();
    assert_eq!(lines, [&b"hello"[..], b"world"]);
    f.press(key(Key::Down));
    assert_eq!(f.viewing().2, 0, "two lines do not scroll");
    f.press(key(Key::Back));
    assert_eq!((f.mode(), f.focus()), (Mode::Browse, 2));
}

#[test]
fn a_long_text_scrolls_by_lines_and_by_pages_and_stops_at_its_ends() {
    let mut c = card();
    c.files[0].1 = "line\n".repeat(40).into_bytes();
    let mut f = open(c);
    press(&mut f, key(Key::Enter), 2);
    let mut top = |k: Key| {
        f.press(key(k));
        f.viewing().2
    };
    assert_eq!((top(Key::Down), top(Key::Right), top(Key::Right), top(Key::Down)), (1, 17, 24, 24));
    assert_eq!((top(Key::Left), top(Key::Up), top(Key::Left), top(Key::Up)), (8, 7, 0, 0));
}

#[test]
fn a_file_that_is_not_text_is_said_so_and_long_lines_wrap() {
    let mut f = open(card());
    press(&mut f, key(Key::Enter), 1);
    assert!(!is_text(f.viewing().1));
    let long = vec![b'a'; COLS * 2 + 5];
    assert_eq!(view_lines(&long).map(<[u8]>::len).collect::<Vec<_>>(), [COLS, COLS, 5]);
    assert_eq!(view_lines(b"a\r\nb").collect::<Vec<_>>(), [&b"a"[..], b"b"]);
    assert!(VIEW_MAX >= 4096);
}

#[test]
fn delete_asks_first_and_any_other_key_keeps_the_file() {
    let mut f = open(card());
    press(&mut f, Press::Delete, 2);
    assert_eq!((f.mode(), f.asked().name()), (Mode::Confirm, "notes.txt"));
    assert_eq!(f.notice(), "Delete notes.txt? Enter: yes. Other key: no.");
    f.press(key(Key::Down));
    assert_eq!(f.mode(), Mode::Browse);
    assert_eq!(f.notice(), "Not deleted.");
    assert_eq!((names(&f), f.focus()), (vec!["music".into(), "blob.bin".into(), "notes.txt".into()], 2));
}

#[test]
fn enter_on_the_question_deletes_and_the_list_is_read_again() {
    let mut f = open(card());
    press(&mut f, Press::Delete, 1);
    f.press(key(Key::Enter));
    settle(&mut f);
    assert_eq!(f.notice(), "Deleted blob.bin.");
    assert_eq!(names(&f), ["music", "notes.txt"]);
    assert_eq!(f.focus(), 1, "on what followed it");
    f.press(Press::Delete);
    f.press(key(Key::Enter));
    settle(&mut f);
    assert_eq!((names(&f), f.focus()), (vec!["music".into()], 0), "the last one: on the new last one");
}

#[test]
fn a_refusal_says_why_and_the_system_trees_are_not_even_asked_about() {
    let mut c = card();
    c.refuse = Some(FilesError::Denied);
    let f = open(c);
    // the root cannot be read in this script either: nothing to delete, the error shows
    assert_eq!(f.error(), Some(FilesError::Denied));
    let mut c = card();
    c.dirs[0].1.push(("apps".into(), true, 0));
    let mut f = open(c);
    press(&mut f, key(Key::Enter), 0);
    assert_eq!(f.path(), "/sd/apps");
    f.press(Press::Delete);
    assert_eq!(
        (f.mode(), f.notice()),
        (Mode::Browse, "This folder belongs to the system: it can be looked at, not changed.")
    );
    assert!(protected("/sd/apps") && protected("/sd/apps/x") && protected("/sd/sys") && protected("/sd/data/x"));
    assert!(!protected("/sd/appsx") && !protected("/sd/music") && !protected("/other/apps"));
}

#[test]
fn no_card_is_an_error_the_screen_can_word() {
    let mut c = card();
    c.refuse = Some(FilesError::Unavailable);
    let f = open(c);
    assert_eq!(f.error(), Some(FilesError::Unavailable));
    assert!(f.list().is_empty());
}

#[test]
fn texts_for_sizes_and_folders() {
    let sizes = [0, 12, 1023, 1024, 5000, 10_300, (1 << 20) - 1, 1 << 20, 1_752_000, 3 << 20, 900 << 20, 5 << 32];
    let words = [
        "0 B",
        "12 B",
        "1023 B",
        "1 KiB",
        "4.8 KiB",
        "10 KiB",
        "1023 KiB",
        "1 MiB",
        "1.6 MiB",
        "3 MiB",
        "900 MiB",
        "20480 MiB",
    ];
    for (size, text) in sizes.into_iter().zip(words) {
        assert_eq!(size_text(size).as_str(), text);
    }
    assert_eq!(subject("/sd"), "Card");
    assert_eq!(subject("/sd/music/a"), "/music/a");
}

#[test]
fn the_screen_draws_every_mode_and_a_delete_key_reaches_the_model() {
    let mut s = Shown::new(card());
    assert!(s.code(&[]), "the first frame paints");
    assert!(s.code(&[DOWN, ENTER]));
    assert_eq!(s.screen.files().mode(), Mode::View);
    assert!(s.code(&[BACK]));
    assert!(s.code(&[DELETE]));
    assert_eq!(s.screen.files().mode(), Mode::Confirm);
    assert!(s.code(&[BACK]) && !s.exit);
    s.code(&[BACK]);
    assert!(s.exit, "Back at the top ends the app");
}

/// Key codes as the input service gives them.
const ENTER: u16 = 0x28;
const BACK: u16 = 0x29;
const DELETE: u16 = 0x2A;
const CHECK: u16 = 0x06;
const RIGHT: u16 = 0x4F;
const LEFT: u16 = 0x50;
const DOWN: u16 = 0x51;
const UP: u16 = 0x52;

/// The app without a badge: the screen's turns with a clock of their own, and the picture.
struct Shown {
    screen: FilesScreen<'static, Card>,
    asked: Rc<RefCell<Vec<Inspect>>>,
    px: Vec<u16>,
    now: u64,
    /// What one turn takes.
    step: u64,
    exit: bool,
    frames: usize,
}
impl Shown {
    fn new(c: Card) -> Self {
        let asked = c.asked.clone();
        let screen = FilesScreen::new(c, room());
        Shown { screen, asked, px: vec![0; 720 * 720], now: 1, step: 100, exit: false, frames: 0 }
    }
    /// How often the card check was started, looked at or stopped.
    fn asked(&self) -> usize {
        self.asked.borrow().len()
    }
    /// One turn, drawn when it says so; true when the app would wait now.
    fn turn(&mut self) -> bool {
        self.now += self.step;
        let t = self.screen.turn(self.now);
        self.exit |= t.exit;
        if t.draw {
            let mut surf = Surface::new_panel(&mut self.px, 720, 720).unwrap();
            self.frames += usize::from(self.screen.frame(&mut surf).is_some());
        }
        t.exit || t.next != lichen_files::Next::Now
    }
    /// The keys, and turns until the app would wait; true when something was painted.
    fn code(&mut self, codes: &[u16]) -> bool {
        let before = self.frames;
        codes.iter().for_each(|c| self.screen.key(*c));
        while !self.turn() {}
        self.frames > before
    }
    /// So much time goes by.
    fn later(&mut self, us: u64) {
        self.now += us;
        self.code(&[]);
    }
    /// The picture as a file in the test's own directory.
    fn shot(&self, name: &str) {
        let mut out = b"P6\n720 720\n255\n".to_vec();
        for i in 0..720 * 720 {
            let v = self.px[(719 - i % 720) * 720 + i / 720];
            out.extend([(v >> 11) << 3, (v >> 5 & 63) << 2, (v & 31) << 3].map(|c| c as u8));
        }
        let to = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("files-{name}.ppm"));
        std::fs::write(to, out).unwrap();
    }
}

#[test]
fn keys_map_to_presses() {
    use lichen_files::press_of;
    assert_eq!(press_of(0x2A), Some(Press::Delete));
    assert_eq!(press_of(0x4C), Some(Press::Delete));
    assert_eq!(press_of(0x28), Some(key(Key::Enter)));
    assert_eq!(press_of(0x06), Some(Press::Check));
    assert_eq!(press_of(0x04), None);
}
