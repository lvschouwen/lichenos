//! Files on a scripted card: browsing, the viewer, the delete question and what a refusal says.
use lichen_files::model::{
    is_text, protected, view_lines, FilePort, Files, FilesError, Item, Listing, Mode, Press, Room, COLS, ROOT, VIEW_MAX,
};
use lichen_files::screen::{size_text, subject, FilesScreen};
use lichen_sdk::fs::{Inspect, InspectState, Inspection};
use lichen_ui::{Key, Surface};

#[path = "files/check.rs"]
mod check;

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
}

impl FilePort for Card {
    fn list(&mut self, path: &str, out: &mut Listing) -> Result<(), FilesError> {
        if let Some(e) = self.refuse.filter(|_| path == ROOT) {
            return Err(e);
        }
        let (_, items) = self.dirs.iter().find(|d| d.0 == path).ok_or(FilesError::NotFound)?;
        for (n, dir, size) in items {
            out.push(Item::new(n, *dir, *size));
        }
        Ok(())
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

#[test]
fn folders_come_first_and_enter_opens_a_folder_and_back_goes_up() {
    let mut f = Files::new(card(), room());
    let names: Vec<&str> = (0..3).map(|i| f.list().get(i).unwrap().name()).collect();
    assert_eq!(names, ["music", "notes.txt", "blob.bin"]);
    assert!(!f.press(key(Key::Enter), 0));
    assert_eq!(f.path(), "/sd/music");
    assert!(f.take_reset());
    assert!(f.list().is_empty());
    assert!(!f.press(key(Key::Back), 0), "Back goes up");
    assert_eq!(f.path(), "/sd");
    assert!(f.press(key(Key::Back), 0), "Back at the top leaves the app");
}

#[test]
fn a_text_file_is_viewed_scrolled_and_closed() {
    let mut f = Files::new(card(), room());
    f.press(key(Key::Enter), 1);
    assert_eq!(f.mode(), Mode::View);
    let (item, data, top) = f.viewing();
    assert_eq!((item.name(), top), ("notes.txt", 0));
    let lines: Vec<&[u8]> = view_lines(data).collect();
    assert_eq!(lines, [&b"hello"[..], b"world"]);
    f.press(key(Key::Down), 0);
    assert_eq!(f.viewing().2, 0, "two lines do not scroll");
    f.press(key(Key::Back), 0);
    assert_eq!(f.mode(), Mode::Browse);
}

#[test]
fn a_file_that_is_not_text_is_said_so_and_long_lines_wrap() {
    let mut f = Files::new(card(), room());
    f.press(key(Key::Enter), 2);
    assert!(!is_text(f.viewing().1));
    let long = vec![b'a'; COLS * 2 + 5];
    assert_eq!(view_lines(&long).map(<[u8]>::len).collect::<Vec<_>>(), [COLS, COLS, 5]);
    assert_eq!(view_lines(b"a\r\nb").collect::<Vec<_>>(), [&b"a"[..], b"b"]);
    assert!(VIEW_MAX >= 4096);
}

#[test]
fn delete_asks_first_and_any_other_key_keeps_the_file() {
    let mut f = Files::new(card(), room());
    f.press(Press::Delete, 1);
    assert_eq!(f.mode(), Mode::Confirm(1));
    assert_eq!(f.notice(), "Delete notes.txt? Enter: yes. Other key: no.");
    f.press(key(Key::Down), 0);
    assert_eq!(f.mode(), Mode::Browse);
    assert_eq!(f.notice(), "Not deleted.");
    assert!(f.list().get(1).is_some_and(|i| i.name() == "notes.txt"));
}

#[test]
fn enter_on_the_question_deletes_and_the_list_is_read_again() {
    let mut f = Files::new(card(), room());
    f.press(Press::Delete, 1);
    f.press(key(Key::Enter), 0);
    assert_eq!(f.notice(), "Deleted notes.txt.");
    assert_eq!(f.list().len(), 2);
    assert!(f.list().get(1).is_some_and(|i| i.name() == "blob.bin"));
}

#[test]
fn a_refusal_says_why_and_the_system_trees_are_not_even_asked_about() {
    let mut c = card();
    c.refuse = Some(FilesError::Denied);
    let f = Files::new(c, room());
    // list on the root is refused too in this script: nothing to delete, the error shows
    assert_eq!(f.error(), Some(FilesError::Denied));
    let mut f = Files::new(card(), room());
    f.press(Press::Delete, 0);
    f.press(key(Key::Enter), 0);
    assert_eq!(f.mode(), Mode::Browse);
    assert!(protected("/sd/apps") && protected("/sd/apps/x") && protected("/sd/sys") && protected("/sd/data/x"));
    assert!(!protected("/sd/appsx") && !protected("/sd/music") && !protected("/other/apps"));
}

#[test]
fn no_card_is_an_error_the_screen_can_word() {
    let mut c = card();
    c.refuse = Some(FilesError::Unavailable);
    let f = Files::new(c, room());
    assert_eq!(f.error(), Some(FilesError::Unavailable));
    assert!(f.list().is_empty());
}

#[test]
fn texts_for_sizes_and_folders() {
    assert_eq!(size_text(12).as_str(), "12 B");
    assert_eq!(size_text(5000).as_str(), "4 KiB");
    assert_eq!(size_text(3 << 20).as_str(), "3 MiB");
    assert_eq!(subject("/sd"), "Card");
    assert_eq!(subject("/sd/music/a"), "/music/a");
}

#[test]
fn the_screen_draws_every_mode_and_a_delete_key_reaches_the_model() {
    let mut px = vec![0u16; 720 * 720];
    let mut s = FilesScreen::new(card(), room());
    let mut frame = |sc: &mut FilesScreen<Card>, p: Option<Press>| {
        let mut surf = Surface::new_panel(&mut px, 720, 720).unwrap();
        sc.frame(&mut surf, p)
    };
    assert!(frame(&mut s, None).0.is_some(), "the first frame paints");
    frame(&mut s, Some(key(Key::Down)));
    frame(&mut s, Some(key(Key::Enter)));
    assert_eq!(s.files().mode(), Mode::View);
    assert!(frame(&mut s, Some(key(Key::Back))).0.is_some());
    frame(&mut s, Some(Press::Delete));
    assert!(matches!(s.files().mode(), Mode::Confirm(_)));
    assert!(frame(&mut s, Some(key(Key::Back))).0.is_some());
    assert!(frame(&mut s, Some(key(Key::Back))).1, "Back at the top ends the app");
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
