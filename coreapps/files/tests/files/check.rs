//! The card check's page (#960): the offer, the way through it, and what each end says.
use super::*;
use lichen_files::check::{finding, words, Outcome, Step};
use lichen_files::screen::UNCLOSED;
use lichen_ui::TextSize;

fn at(state: InspectState, unclosed: bool) -> Result<Inspection, FilesError> {
    Ok(Inspection { state, unclosed, permille: 0, findings: 0, first: 0 })
}

/// Files on a card that answers the check with `answers`, the first at once (the top folder asks for the mark).
fn files(answers: Vec<Result<Inspection, FilesError>>) -> (Files<'static, Card>, Rc<RefCell<Vec<Inspect>>>) {
    let c = Card { answers, ..card() };
    let asked = c.asked.clone();
    (Files::new(c, room()), asked)
}

fn enter(f: &mut Files<Card>) {
    assert!(!f.press(key(Key::Enter), 0));
}

#[test]
fn a_card_left_open_offers_the_check_in_its_top_folder_only() {
    let (mut f, _) = files(vec![at(InspectState::None, true)]);
    assert!(f.offers_check());
    enter(&mut f);
    assert_eq!(f.path(), "/sd/music");
    assert!(!f.offers_check());
    f.press(Press::Check, 0);
    assert_eq!(f.mode(), Mode::Browse, "the hint names C in the top folder only");
    assert!(!files(vec![at(InspectState::None, false)]).0.offers_check());
    assert!(!files(vec![]).0.offers_check(), "a card that cannot be checked");
}

#[test]
fn nothing_starts_before_enter_and_the_mark_goes_with_a_clean_end() {
    let run = Ok(Inspection { state: InspectState::Running, unclosed: true, permille: 420, findings: 0, first: 0 });
    let (mut f, asked) = files(vec![at(InspectState::None, true), run, run, at(InspectState::Clean, false)]);
    f.press(Press::Check, 0);
    assert_eq!((f.mode(), f.check().step), (Mode::Check, Step::Offer));
    f.tick();
    assert_eq!(*asked.borrow(), [Inspect::Status], "only the top folder's look");
    enter(&mut f);
    assert_eq!(asked.borrow().last(), Some(&Inspect::Start));
    f.tick();
    assert_eq!(f.check().step, Step::Running { permille: 420, stopping: false });
    f.reload();
    assert_eq!(asked.borrow().len(), 3, "a focus change reads no folder while the check has the card");
    f.tick();
    assert_eq!(f.check().step, Step::Over(Outcome::Clean { closed: true }));
    f.tick();
    assert_eq!(asked.borrow().len(), 4, "the end is not asked about again");
    enter(&mut f);
    assert_eq!(f.mode(), Mode::Browse);
    assert!(!f.offers_check());
}

#[test]
fn enter_and_back_both_stop_a_running_check_once_and_the_page_stays_for_the_end() {
    for k in [Key::Enter, Key::Back] {
        let run = at(InspectState::Running, true);
        let (mut f, asked) = files(vec![at(InspectState::None, true), run, run, run, at(InspectState::Stopped, true)]);
        f.press(Press::Check, 0);
        enter(&mut f);
        assert!(!f.press(key(k), 0));
        assert_eq!(f.check().step, Step::Running { permille: 0, stopping: true });
        assert!(!f.press(key(k), 0), "a second press asks nothing");
        f.tick();
        assert_eq!(f.check().step, Step::Running { permille: 0, stopping: true }, "still stopping");
        f.tick();
        assert_eq!(f.check().step, Step::Over(Outcome::Stopped));
        assert_eq!(asked.borrow().iter().filter(|a| **a == Inspect::Stop).count(), 1);
        assert!(!f.press(key(Key::Back), 0));
        assert!(f.offers_check(), "the mark is still there, and so is the offer");
    }
}

#[test]
fn every_other_end_is_said_as_what_it_is() {
    let ends = [
        (at(InspectState::Kept, true), Outcome::Kept),
        (at(InspectState::Clean, true), Outcome::Kept),
        (at(InspectState::Failed, true), Outcome::Failed),
        (at(InspectState::None, false), Outcome::Refused(FilesError::Unavailable)),
        (Err(FilesError::Unavailable), Outcome::Refused(FilesError::Unavailable)),
        (Err(FilesError::Busy), Outcome::Refused(FilesError::Busy)),
    ];
    for (answer, end) in ends {
        let (mut f, _) = files(vec![at(InspectState::None, true), at(InspectState::Running, true), answer]);
        f.press(Press::Check, 0);
        enter(&mut f);
        f.tick();
        assert_eq!(f.check().step, Step::Over(end));
        // only a clean end may say that the card is closed again
        assert!(!words(f.check().step).text.as_str().contains("properly closed"), "{end:?}");
    }
}

#[test]
fn the_words_fit_their_card() {
    let mut steps = vec![
        Step::Offer,
        Step::Running { permille: 0, stopping: false },
        Step::Running { permille: 0, stopping: true },
        Step::Over(Outcome::Clean { closed: true }),
        Step::Over(Outcome::Clean { closed: false }),
        Step::Over(Outcome::Kept),
        Step::Over(Outcome::Stopped),
        Step::Over(Outcome::Failed),
    ];
    use FilesError::*;
    steps.extend(
        [Unavailable, Denied, NotFound, NotEmpty, Busy, Unsupported, Failed].map(|e| Step::Over(Outcome::Refused(e))),
    );
    steps.extend((0..=21).map(|first| Step::Over(Outcome::Found { findings: 9999, first })));
    let fits = |title: &str, text: &str| {
        assert!(Surface::text_width(title, TextSize::Heading) <= 580, "{title}");
        // the card shows two lines of 58 characters, the first broken at its last space
        let one = if text.len() <= 58 { text.len() } else { text[..59].rfind(' ').unwrap() };
        assert!(text.is_ascii() && text[one..].trim_start().len() <= 58, "{text:?} is cut");
    };
    for s in steps {
        let w = words(s);
        fits(w.title, w.text.as_str());
    }
    fits(UNCLOSED.0, UNCLOSED.1);
    assert_ne!(finding(8), finding(12));
}

/// The pages, also as pictures in the test's own directory.
#[test]
fn the_pages_draw() {
    let run = Ok(Inspection { state: InspectState::Running, unclosed: true, permille: 420, findings: 0, first: 0 });
    let found = Ok(Inspection { state: InspectState::Found, unclosed: true, permille: 0, findings: 3, first: 12 });
    let mut s = FilesScreen::new(Card { answers: vec![at(InspectState::None, true), run, found], ..card() }, room());
    let mut px = vec![0u16; 720 * 720];
    let mut shot = |s: &mut FilesScreen<Card>, p: Option<Press>, name: &str| {
        let mut surf = Surface::new_panel(&mut px, 720, 720).unwrap();
        assert!(s.frame(&mut surf, p).0.is_some(), "{name} paints");
        let mut out = b"P6\n720 720\n255\n".to_vec();
        for i in 0..720 * 720 {
            let v = px[(719 - i % 720) * 720 + i / 720];
            out.extend([(v >> 11) << 3, (v >> 5 & 63) << 2, (v & 31) << 3].map(|c| c as u8));
        }
        let to = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("files-{name}.ppm"));
        std::fs::write(to, out).unwrap();
    };
    shot(&mut s, None, "unclosed");
    shot(&mut s, Some(Press::Check), "offer");
    shot(&mut s, Some(key(Key::Enter)), "running");
    s.files().tick();
    shot(&mut s, None, "found");
}
