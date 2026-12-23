//! The Notices app on a scripted service: order, ages, what is new, removing one and all, and the screens in both palettes
//! (written as .ppm to the target's tmp dir for a look).
use lichen_notices::screen::{ago, CONFIRM};
use lichen_notices::{press_of, NoticeError, NoticePort, NoticesScreen, Press};
use lichen_sdk::abi::svc::notice::Item;
use lichen_sdk::notices::{Notice, KEEP};
use lichen_ui::{set_mode, Key, Mode, Surface};

#[derive(Default)]
struct Fake {
    /// `(id, age, app, title, text, read)`, oldest first.
    kept: Vec<(u32, u32, &'static str, String, String, bool)>,
    next: u32,
    fail: Option<NoticeError>,
    opened: Vec<u32>,
}

impl Fake {
    fn add(&mut self, age: u32, app: &'static str, title: &str, text: &str) {
        self.next += 1;
        self.kept.push((self.next, age, app, title.into(), text.into(), false));
    }
}

impl NoticePort for Fake {
    fn read(&mut self, before: u32, seen: bool) -> Result<Option<Notice>, NoticeError> {
        self.fail.map_or(Ok(()), Err)?;
        let Some(n) = self.kept.iter_mut().rev().find(|n| before == 0 || n.0 < before) else { return Ok(None) };
        let got = Notice::new(&Item { id: n.0, age_s: n.1, new: !n.5, app: n.2, title: &n.3, text: &n.4 });
        n.5 |= seen;
        Ok(Some(got))
    }
    fn remove(&mut self, id: u32) -> Result<(), NoticeError> {
        self.fail.map_or(Ok(()), Err)?;
        self.kept.retain(|n| id != 0 && n.0 != id);
        Ok(())
    }
    fn open(&mut self, id: u32) -> Result<bool, NoticeError> {
        self.fail.map_or(Ok(()), Err)?;
        let known = self.kept.iter().any(|n| n.0 == id && n.2 != "Unknown app");
        self.opened.extend(known.then_some(id));
        Ok(known)
    }
}

const N: usize = 720;

struct Bench {
    app: NoticesScreen<Fake>,
    buf: Vec<u16>,
}

impl Bench {
    fn new(f: Fake) -> Bench {
        let mut b = Bench { app: NoticesScreen::new(f), buf: vec![0; N * N] };
        b.frame(None);
        b
    }
    fn frame(&mut self, p: Option<Press>) -> bool {
        let mut s = Surface::new(&mut self.buf, N as u32, N as u32, N).unwrap();
        self.app.frame(&mut s, p).1
    }
    fn key(&mut self, k: Key) -> bool {
        self.frame(Some(Press::Key(k)))
    }
    fn titles(&mut self) -> Vec<String> {
        self.app.list().items().map(|n| n.title().to_string()).collect()
    }
    fn save(&self, name: &str) {
        let mut out = b"P6\n720 720\n255\n".to_vec();
        for p in &self.buf {
            let (r, g, b) = (p >> 11 & 31, p >> 5 & 63, p & 31);
            out.extend([(r << 3 | r >> 2) as u8, (g << 2 | g >> 4) as u8, (b << 3 | b >> 2) as u8]);
        }
        std::fs::write(std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(name), out).unwrap();
    }
}

fn some() -> Fake {
    let mut f = Fake::default();
    f.add(7300, "noticetool", "Series 1", "The oldest of three.");
    f.add(300, "meshcore", "Ada", "Are you coming to the workshop at four? Bring the soldering iro...");
    f.kept.iter_mut().for_each(|n| n.5 = true);
    f.add(125, "meshcore", "The very long name of a channel", "Bob: hello");
    f.add(70, "meshcore", "Town square", "Cleo: the talk starts in ten minutes in the big tent");
    f.add(4, "meshcore", "Ada", "On my way.");
    f
}

#[test]
fn newest_first_and_what_was_new_stays_marked_for_the_visit() {
    let mut b = Bench::new(some());
    assert_eq!(b.titles()[..2], ["Ada", "Town square"]);
    assert_eq!((b.app.list().len(), b.app.list().new_count()), (5, 3));
    b.key(Key::Down);
    assert_eq!(b.app.list().new_count(), 3, "read by looking, but still marked");
    assert!(b.app.list().port().kept.iter().all(|n| n.5), "the service knows they are read");
    // time alone reads nothing: the badge may lie in a pocket
    b.app.list().port().add(0, "x", "Late", "");
    b.app.tick();
    assert_eq!(b.titles()[0], "Late");
    assert!(!b.app.list().port().kept.last().unwrap().5);
    b.key(Key::Down);
    assert!(b.app.list().port().kept.last().unwrap().5);
}

#[test]
fn backspace_removes_the_chosen_one_even_when_another_came_in_above_it() {
    let mut b = Bench::new(some());
    b.key(Key::Down);
    b.app.list().port().add(0, "x", "Late", "");
    b.frame(Some(Press::Delete));
    assert_eq!(b.titles(), ["Late", "Ada", "The very long name of a channel", "Ada", "Series 1"]);
    // the next older one is chosen now; at the end of the list the last one is
    b.frame(Some(Press::Delete));
    assert_eq!(b.titles(), ["Late", "Ada", "Ada", "Series 1"]);
    for _ in 0..4 {
        b.frame(Some(Press::Delete));
    }
    assert!(b.titles().is_empty());
    b.frame(Some(Press::Delete));
}

#[test]
fn backspace_removes_nothing_when_the_chosen_one_was_pushed_out() {
    // seen by the reload of the key itself, and by the timer's just before it
    for tick in [false, true] {
        let mut f = Fake::default();
        (0..KEEP).for_each(|i| f.add(9, "a", &format!("n{i}"), ""));
        let mut b = Bench::new(f);
        b.key(Key::Up);
        let port = b.app.list().port();
        port.kept.remove(0);
        port.add(0, "a", "Late", "");
        if tick {
            b.app.tick();
        }
        b.frame(Some(Press::Delete));
        let t = b.titles();
        assert_eq!((t.len(), t[0].as_str(), t[KEEP - 1].as_str()), (KEEP, "Late", "n1"));
        b.frame(Some(Press::Delete));
        assert_eq!(b.titles().last().unwrap(), "n2", "the one on the screen now goes");
    }
}

#[test]
fn enter_asks_for_the_app_of_the_chosen_notice_and_ends() {
    let mut b = Bench::new(some());
    b.key(Key::Down);
    // the one on the screen, also when another came in above it
    b.app.list().port().add(0, "x", "Late", "");
    assert!(b.key(Key::Enter), "Home opens the app, so this one ends");
    assert_eq!(b.app.list().port().opened, [4]);
}

#[test]
fn enter_that_cannot_open_says_so_and_stays() {
    // nobody knows who sent it
    let mut f = Fake::default();
    f.add(1, "Unknown app", "Who?", "");
    let mut b = Bench::new(f);
    let was = b.buf.clone();
    assert!(!b.key(Key::Enter));
    assert!(was != b.buf, "it is said");
    // it was pushed out or taken back meanwhile
    let mut b = Bench::new(some());
    b.app.list().port().kept.pop();
    assert!(!b.key(Key::Enter));
    // no answer
    let mut b = Bench::new(some());
    b.app.list().port().fail = Some(NoticeError::Unavailable);
    assert!(!b.key(Key::Enter));
    assert!(b.app.list().port().opened.is_empty());
    // nothing there, and as the answer to "clear all?" it only keeps them
    let mut b = Bench::new(Fake::default());
    assert!(!b.key(Key::Enter));
    let mut b = Bench::new(some());
    b.key(Key::Right);
    assert!(!b.key(Key::Enter));
    assert!(b.app.list().port().opened.is_empty() && b.titles().len() == 5);
}

#[test]
fn clearing_asks_again_when_one_came_in_after_the_question() {
    for tick in [false, true] {
        let mut b = Bench::new(some());
        b.key(Key::Right);
        b.app.list().port().add(0, "x", "Late", "");
        if tick {
            b.app.tick();
            b.frame(None);
        }
        b.key(Key::Right);
        assert_eq!((b.titles().len(), b.titles()[0].as_str()), (6, "Late"));
        b.key(Key::Right);
        assert!(b.titles().is_empty());
    }
}

#[test]
fn clearing_all_asks_once_and_any_other_key_keeps_them() {
    let mut b = Bench::new(some());
    b.key(Key::Right);
    assert!(!b.key(Key::Back), "Back only answers the question");
    assert_eq!(b.titles().len(), 5);
    b.key(Key::Right);
    b.key(Key::Right);
    assert!(b.titles().is_empty());
    b.key(Key::Right);
    assert!(b.key(Key::Back), "nothing to ask about an empty list");
}

#[test]
fn a_service_that_fails_is_said_and_a_failed_removal_too() {
    for e in [NoticeError::Denied, NoticeError::Unavailable] {
        let mut b = Bench::new(Fake { fail: Some(e), ..Fake::default() });
        assert_eq!(b.app.list().error(), Some(e));
        assert!(b.key(Key::Back));
    }
    let mut b = Bench::new(some());
    let was = b.buf.clone();
    b.app.list().port().fail = Some(NoticeError::Unavailable);
    b.app.list().remove(Some(0)).unwrap_err();
    b.frame(None);
    assert!(was != b.buf);
}

#[test]
fn ages_are_in_one_unit() {
    for (s, want) in [
        (0, "just now"),
        (59, "just now"),
        (60, "1 min ago"),
        (3599, "59 min ago"),
        (3600, "1 h ago"),
        (86_400, "1 day ago"),
        (172_800, "2 days ago"),
        (u32::MAX, "49710 days ago"),
    ] {
        assert_eq!(ago(s).as_str(), want);
    }
}

#[test]
fn keys_map_and_a_full_book_scrolls() {
    assert_eq!((press_of(0x2A), press_of(0x4C)), (Some(Press::Delete), Some(Press::Delete)));
    assert_eq!((press_of(0x51), press_of(0x04)), (Some(Press::Key(Key::Down)), None));
    let mut f = Fake::default();
    (0..KEEP).for_each(|i| f.add(9, "a", &format!("n{i}"), ""));
    let mut b = Bench::new(f);
    b.key(Key::Up);
    b.frame(Some(Press::Delete));
    assert_eq!(b.titles().last().unwrap(), "n1", "Up from the first is the last, the oldest");
}

/// One test for every picture: the palette is global.
#[test]
fn the_screens_in_both_palettes() {
    for (mode, tag) in [(Mode::Dark, "dark"), (Mode::Light, "light")] {
        set_mode(mode);
        let mut b = Bench::new(some());
        b.key(Key::Down);
        b.save(&format!("notices-{tag}.ppm"));
        let list = b.buf.clone();
        b.key(Key::Right);
        assert!(b.buf != list, "{CONFIRM}");
        b.save(&format!("notices-confirm-{tag}.ppm"));
        let mut b = Bench::new(Fake::default());
        b.save(&format!("notices-empty-{tag}.ppm"));
        b.frame(None);
    }
    set_mode(Mode::Dark);
}
