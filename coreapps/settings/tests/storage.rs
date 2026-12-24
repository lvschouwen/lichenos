//! The Storage page (#836) over a scripted card: what it says for every card, the two pages before anything is erased,
//! and the only way to `prepare`. Who may ask the service at all is the fs service's test (fs/src/server/maint/tests.rs).
use lichen_sdk::fs::{Card, Volume};
use lichen_sdk::Error;
use lichen_settings::storage::{size_text, CardPort, Shown};
use lichen_settings::storagescreen::{failure, words, Page, StorageScreen, CHANGED};
use lichen_settings::storagescreen::{ACTION_HINT, CARD_HINT, CHECK_LINE, DONE_HINT, TYPE_HINT, WARN_HINT};
use lichen_settings::wifiscreen::Press;
use lichen_ui::{Key, Surface, TextSize};
use std::cell::RefCell;
use std::rc::Rc;

const N: usize = 720;
const GB32: u64 = 31_914_983_424;

#[derive(Clone, Copy)]
struct Slot {
    present: bool,
    read_only: bool,
    bytes: u64,
    volume: Volume,
    /// The free space read fails.
    failing: bool,
    generation: u32,
    /// The free space and volume questions time out.
    busy: bool,
    /// The card went after CARD answered.
    pulled: bool,
    /// Whether the card has a place for apps.
    apps: Result<bool, Error>,
    answer: Result<(), Error>,
}

const SLOT: Slot = Slot {
    present: true,
    read_only: false,
    bytes: GB32,
    volume: Volume::Foreign,
    failing: false,
    generation: 1,
    busy: false,
    pulled: false,
    apps: Ok(true),
    answer: Ok(()),
};

#[derive(Clone)]
struct Fake(Rc<RefCell<(Slot, Vec<Volume>)>>);

impl Fake {
    fn new(slot: Slot) -> Self {
        Fake(Rc::new(RefCell::new((slot, Vec::new()))))
    }
    fn set(&self, f: impl FnOnce(&mut Slot)) {
        f(&mut self.0.borrow_mut().0)
    }
    fn prepared(&self) -> Vec<Volume> {
        self.0.borrow().1.clone()
    }
}

impl CardPort for Fake {
    fn card(&mut self) -> Result<Card, Error> {
        let s = self.0.borrow().0;
        let mounted = s.present && s.volume == Volume::Ok;
        Ok(Card { present: s.present, mounted, read_only: s.read_only, capacity: s.bytes })
    }
    fn generation(&mut self) -> Result<u32, Error> {
        let s = self.0.borrow().0;
        if s.pulled {
            return Err(Error::NODEV);
        }
        Ok(s.generation)
    }
    fn volume(&mut self) -> Result<Volume, Error> {
        if self.0.borrow().0.busy {
            return Err(Error::TIMEDOUT);
        }
        Ok(self.0.borrow().0.volume)
    }
    fn space(&mut self) -> Result<Option<(u64, u64)>, Error> {
        let s = self.0.borrow().0;
        if s.busy {
            return Err(Error::TIMEDOUT);
        }
        if s.failing {
            return Err(Error::NODEV);
        }
        Ok(Some((s.bytes / 2, s.bytes)))
    }
    fn apps(&mut self) -> Result<bool, Error> {
        self.0.borrow().0.apps
    }
    fn prepare(&mut self, expect: Volume, generation: u32) -> Result<(), Error> {
        let mut c = self.0.borrow_mut();
        assert_eq!(generation, c.0.generation, "the card that was shown");
        c.1.push(expect);
        let answer = c.0.answer;
        if answer.is_ok() {
            (c.0.volume, c.0.apps) = (Volume::Ok, Ok(true));
        }
        answer
    }
}

struct Screen {
    s: StorageScreen<Fake>,
    px: Vec<u16>,
    exit: bool,
}

impl Screen {
    fn open(card: &Fake) -> Self {
        let mut p = Screen { s: StorageScreen::new(card.clone()), px: vec![0; N * N], exit: false };
        p.draw(None);
        p
    }
    fn draw(&mut self, press: Option<Press>) {
        let mut surf = Surface::new_panel(&mut self.px, N as u32, N as u32).unwrap();
        self.exit |= self.s.frame(&mut surf, press).1;
    }
    fn key(&mut self, k: Key) {
        self.draw(Some(Press::Key(k)));
    }
    fn typed(&mut self, word: &str) {
        for c in word.chars() {
            self.draw(Some(Press::Char(c)));
        }
    }
    /// What the app does after presenting a frame.
    fn finish(&mut self) {
        if self.s.working() {
            self.s.finish();
            self.draw(None);
        }
    }
    /// The card page's action, the warning's "Continue".
    fn type_page(&mut self) {
        self.key(Key::Enter);
        assert_eq!(self.s.page(), Page::Warn);
        self.key(Key::Right);
        self.key(Key::Enter);
        assert_eq!(self.s.page(), Page::Type);
    }
    fn save(&self, name: &str) {
        let mut out = b"P6\n720 720\n255\n".to_vec();
        for i in 0..N * N {
            // the framebuffer is the panel's, turned a quarter
            let v = self.px[(N - 1 - i % N) * N + i / N];
            out.extend([(v >> 11) << 3, (v >> 5 & 63) << 2, (v & 31) << 3].map(|c| c as u8));
        }
        let to = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("storage-{name}.ppm"));
        std::fs::write(to, out).unwrap();
    }
}

#[test]
fn nothing_is_erased_without_both_pages() {
    let card = Fake::new(SLOT);
    let mut p = Screen::open(&card);
    // Enter again and again: the warning's safe answer holds the focus
    for _ in 0..8 {
        p.key(Key::Enter);
        p.finish();
    }
    assert!(matches!(p.s.page(), Page::Card | Page::Warn));
    assert!(card.prepared().is_empty());
    // the second page does nothing without the word, and a key other than Enter does not stand for it
    let mut p = Screen::open(&card);
    p.type_page();
    for word in ["", "ERAS", "ERASX"] {
        p.typed(word);
        p.key(Key::Enter);
        p.finish();
        assert_eq!(p.s.page(), Page::Type, "{word:?}");
        for _ in 0..5 {
            p.draw(Some(Press::Backspace));
        }
    }
    p.typed("erase");
    p.key(Key::Right);
    p.finish();
    assert!(card.prepared().is_empty());
    // `finish` alone, from any page but the last, does nothing
    p.s.finish();
    assert_eq!((p.s.page(), card.prepared().len()), (Page::Type, 0));
}

#[test]
fn the_two_pages_prepare_the_card_that_was_shown() {
    for volume in [Volume::Blank, Volume::Foreign, Volume::Corrupt, Volume::Ok] {
        let card = Fake::new(Slot { volume, ..SLOT });
        let mut p = Screen::open(&card);
        p.type_page();
        p.typed("ERASE");
        p.key(Key::Enter);
        assert_eq!(p.s.page(), Page::Working);
        assert!(card.prepared().is_empty(), "the frame that says so comes first");
        // keys pressed while it works do nothing
        for k in [Key::Back, Key::Enter] {
            p.key(k);
            assert_eq!(p.s.page(), Page::Working);
        }
        p.finish();
        assert_eq!((p.s.page(), card.prepared()), (Page::Done(Ok(())), vec![volume]));
        p.key(Key::Enter);
        assert_eq!(p.s.page(), Page::Card);
        assert!(!p.exit);
    }
}

#[test]
fn back_goes_back_one_step_everywhere() {
    let card = Fake::new(SLOT);
    let mut p = Screen::open(&card);
    p.type_page();
    p.typed("ERA");
    p.key(Key::Back);
    assert_eq!(p.s.page(), Page::Warn);
    p.key(Key::Back);
    assert_eq!(p.s.page(), Page::Card);
    assert!(!p.exit);
    // the word starts over on the way in again
    p.type_page();
    p.typed("SE");
    p.key(Key::Enter);
    assert_eq!(p.s.page(), Page::Type);
    p.key(Key::Back);
    p.key(Key::Back);
    p.key(Key::Back);
    assert!(p.exit, "Back on the card page leaves");
    assert!(card.prepared().is_empty());
}

#[test]
fn a_card_that_changes_between_the_page_and_the_check_is_not_erased() {
    // at the last moment: between the word and the work
    for change in [
        |s: &mut Slot| s.volume = Volume::Ok,
        |s: &mut Slot| s.bytes /= 2,
        |s: &mut Slot| s.present = false,
        |s: &mut Slot| s.read_only = true,
        // another card of the same size and state
        |s: &mut Slot| s.generation += 1,
    ] {
        let card = Fake::new(SLOT);
        let mut p = Screen::open(&card);
        p.type_page();
        p.typed("ERASE");
        p.key(Key::Enter);
        card.set(change);
        p.finish();
        assert_eq!(p.s.page(), Page::Card);
        assert!(card.prepared().is_empty());
    }
    // while a page is up, the timer takes the person back to what is there now
    let card = Fake::new(SLOT);
    let mut p = Screen::open(&card);
    p.type_page();
    card.set(|s| s.volume = Volume::Blank);
    p.s.tick();
    assert_eq!(p.s.page(), Page::Card);
    assert!(card.prepared().is_empty());
    assert!(CHANGED.contains("nothing was erased"));
}

/// #985: a card from the shop holds files and no apps. It is not "Ready": the page offers to prepare it, and does.
#[test]
fn a_card_with_files_only_is_offered_for_preparing() {
    let plain = Slot { volume: Volume::Ok, apps: Ok(false), ..SLOT };
    let card = Fake::new(plain);
    let seen = Shown::read(&mut card.clone());
    let (title, _, lines) = words(seen);
    assert_eq!((title, lines), ("Files only", ["Apps need a prepared card.", "Preparing it erases what is on it."]));
    assert!(!seen.whole() && seen.erasable() == Some(Volume::Ok));
    let mut p = Screen::open(&card);
    p.type_page();
    p.typed("ERASE");
    p.key(Key::Enter);
    p.finish();
    assert_eq!((p.s.page(), card.prepared()), (Page::Done(Ok(())), vec![Volume::Ok]));
    let seen = Shown::read(&mut card.clone());
    assert!(seen.whole() && words(seen).0 == "Ready");
    // too small to prepare: said, and not offered
    let small = Shown::read(&mut Fake::new(Slot { bytes: 1 << 30, ..plain }));
    assert_eq!((words(small).2[0], small.erasable()), ("Too small for apps:", None));
    // no answer about it is no claim, and a service that is busy has said nothing of the card
    assert!(Shown::read(&mut Fake::new(Slot { apps: Err(Error::BUSY), ..plain })).whole());
    assert_eq!(Shown::read(&mut Fake::new(Slot { apps: Err(Error::TIMEDOUT), ..plain })), Shown::NoAnswer);
}

/// The service does not answer while it formats: that is no failed card, and nothing to erase.
#[test]
fn a_busy_service_is_not_a_failing_card() {
    for volume in [Volume::Ok, Volume::Foreign] {
        let card = Fake::new(Slot { volume, busy: true, ..SLOT });
        assert_eq!(Shown::read(&mut card.clone()), Shown::NoAnswer);
    }
}

#[test]
fn a_card_pulled_between_two_questions_is_no_card() {
    let card = Fake::new(Slot { pulled: true, ..SLOT });
    assert_eq!(Shown::read(&mut card.clone()), Shown::NoCard);
}

#[test]
fn a_protected_small_failing_or_missing_card_is_never_offered() {
    let never = [
        Slot { read_only: true, ..SLOT },
        Slot { bytes: 1 << 30, ..SLOT },
        Slot { volume: Volume::Failed, ..SLOT },
        // mounted, and it fails when it is read
        Slot { volume: Volume::Ok, failing: true, ..SLOT },
        Slot { present: false, ..SLOT },
    ];
    for slot in never {
        let card = Fake::new(slot);
        let mut p = Screen::open(&card);
        assert_eq!(Shown::read(&mut card.clone()).erasable(), None);
        for k in [Key::Enter, Key::Right, Key::Enter] {
            p.key(k);
        }
        p.typed("ERASE");
        p.key(Key::Enter);
        p.finish();
        assert_eq!(p.s.page(), Page::Card);
        assert!(card.prepared().is_empty());
    }
}

#[test]
fn a_failure_is_said_with_what_to_do() {
    let card = Fake::new(Slot { answer: Err(Error::TIMEDOUT), ..SLOT });
    let mut p = Screen::open(&card);
    p.type_page();
    p.typed("ERASE");
    p.key(Key::Enter);
    p.finish();
    assert_eq!(p.s.page(), Page::Done(Err(Error::TIMEDOUT)));
    for e in [Error::BUSY, Error::NODEV, Error::NOSPC, Error::PERM, Error::ACCES, Error::TIMEDOUT, Error::PROTO] {
        for line in failure(e) {
            assert!(Surface::text_width(line, TextSize::Body) <= 600, "inside the box: {line}");
        }
    }
}

#[test]
fn sizes_are_the_ones_on_the_card() {
    assert_eq!(size_text(GB32).as_str(), "32 GB");
    assert_eq!(size_text(3_900_000_000).as_str(), "3.9 GB");
    assert_eq!(size_text(512_000_000).as_str(), "512 MB");
}

#[test]
fn every_fixed_line_fits_the_screen() {
    for line in [CARD_HINT, ACTION_HINT, WARN_HINT, TYPE_HINT, DONE_HINT, CHECK_LINE, CHANGED] {
        assert!(Surface::text_width(line, TextSize::Body) <= 648, "{line}");
    }
}

#[test]
fn a_ready_card_shows_no_loud_button() {
    let card = Fake::new(Slot { volume: Volume::Ok, ..SLOT });
    let p = Screen::open(&card);
    let at = |x: usize, y: usize| p.px[(N - 1 - x) * N + y];
    // inside the erase row's stripe
    let danger = at(44, 570);
    assert_ne!(danger, at(360, 620), "a stripe in the danger's colour");
    let painted = p.px.iter().filter(|&&v| v == danger).count();
    assert!(painted <= 16 * 64, "only the stripe has it, not the whole row: {painted}");
}

/// The pages, also as pictures in the test's own directory.
#[test]
fn the_pages_draw() {
    let cards = [
        ("ready", Slot { volume: Volume::Ok, ..SLOT }),
        ("filesonly", Slot { volume: Volume::Ok, apps: Ok(false), ..SLOT }),
        ("blank", Slot { volume: Volume::Blank, ..SLOT }),
        ("foreign", SLOT),
        ("damaged", Slot { volume: Volume::Corrupt, ..SLOT }),
        ("protected", Slot { read_only: true, ..SLOT }),
        ("failing", Slot { volume: Volume::Failed, ..SLOT }),
        ("nocard", Slot { present: false, ..SLOT }),
        ("busy", Slot { busy: true, ..SLOT }),
    ];
    for (name, slot) in cards {
        Screen::open(&Fake::new(slot)).save(name);
    }
    let card = Fake::new(Slot { volume: Volume::Ok, ..SLOT });
    let mut p = Screen::open(&card);
    p.key(Key::Enter);
    p.save("warn");
    p.key(Key::Right);
    p.key(Key::Enter);
    p.typed("ERA");
    p.save("type");
    p.typed("SE");
    p.save("typed");
    p.key(Key::Enter);
    p.save("working");
    p.finish();
    p.save("done");
    card.set(|s| (s.volume, s.answer) = (Volume::Foreign, Err(Error(lichen_sdk::abi::err::EIO))));
    let mut p = Screen::open(&card);
    p.type_page();
    p.typed("ERASE");
    p.key(Key::Enter);
    p.finish();
    p.save("notdone");
}
