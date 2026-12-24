//! The install page, the publishers page and the top page over scripted platforms: the packages listed, an install
//! followed to its end, the trust question shown and never answered by the page, refusals in words, Revoke asked twice
//! and its effect said, and that the pages offer no way to add a publisher.
use lichen_appmgr::packages::{Package, Packages, MAX_PACKAGES};
use lichen_appmgr::platform::{Installer, Make, Platform, PublisherId, Trust, UNPREPARED};
use lichen_appmgr::{rights, text, App, Frame, InstallScreen, PublishersScreen, Root};
use lichen_home::present::render_with;
use lichen_sdk::abi::manifest::{cap, told_services};
use lichen_sdk::abi::svc::id;
use lichen_sdk::pkginstall::{Phase, PkgStatus, Question};
use lichen_sdk::system::Label;
use lichen_sdk::Error;
use lichen_ui::{Key, Surface, TextSize};
use std::cell::RefCell;
use std::rc::Rc;

const N: u16 = 720;
const ID: PublisherId = [0xab, 0, 1, 2, 3, 4, 5, 0xff];

fn status(phase: Phase, reason: &str) -> PkgStatus {
    let asking = phase == Phase::Asking;
    PkgStatus {
        phase,
        reason: Label::new(reason),
        publisher: if asking { ID } else { [0; 8] },
        title: Label::new(if asking { "Tetris" } else { "" }),
        version: Label::new(if asking { "1.2.0" } else { "" }),
        caps: if asking { lichen_sdk::abi::manifest::cap::NET } else { 0 },
        question: Question::Publisher,
        heap: 0,
        shm: 0,
        services: 0,
    }
}

#[derive(Default)]
struct World {
    packages: Vec<&'static str>,
    /// Files in the folder whose names are no app's.
    misnamed: Vec<&'static str>,
    /// Why the packages cannot be read.
    unread: Option<Error>,
    /// Ids whose ELF is on the card already.
    installed: Vec<&'static str>,
    start: Option<Error>,
    /// What status answers, one per call, the last one repeating.
    script: Vec<PkgStatus>,
    calls: usize,
    /// An install runs (started by `install`, or already when the page opens).
    live: bool,
    started: Vec<String>,
    trusted: Vec<PublisherId>,
    revoked: Vec<PublisherId>,
    revoke_fail: Option<Error>,
    /// The status cannot be read.
    deaf: bool,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<World>>);

impl Installer for Fake {
    fn packages(&mut self) -> Result<Packages, Error> {
        let (w, mut out) = (self.0.borrow(), Packages::default());
        w.packages.iter().for_each(|p| out.add(Package::app(p)));
        w.misnamed.iter().for_each(|p| out.add(Package::of_file(p).unwrap()));
        w.unread.map_or(Ok(out), Err)
    }
    fn install(&mut self, id: &str) -> Result<(), Error> {
        let mut w = self.0.borrow_mut();
        if let Some(e) = w.start {
            return Err(e);
        }
        w.started.push(id.into());
        w.calls = 0;
        w.live = true;
        Ok(())
    }
    fn status(&mut self) -> Result<PkgStatus, Error> {
        let mut w = self.0.borrow_mut();
        if w.deaf {
            return Err(Error::AGAIN);
        }
        if !w.live || w.script.is_empty() {
            return Ok(status(Phase::Idle, ""));
        }
        let i = w.calls.min(w.script.len() - 1);
        w.calls += 1;
        Ok(w.script[i])
    }
    fn installed(&mut self, id: &str) -> bool {
        self.0.borrow().installed.contains(&id)
    }
}

impl Trust for Fake {
    fn list(&mut self) -> Result<Vec<PublisherId>, Error> {
        Ok(self.0.borrow().trusted.clone())
    }
    fn revoke(&mut self, id: PublisherId) -> Result<(), Error> {
        let mut w = self.0.borrow_mut();
        if let Some(e) = w.revoke_fail {
            return Err(e);
        }
        w.revoked.push(id);
        w.trusted.retain(|t| *t != id);
        Ok(())
    }
}

impl Platform for Fake {
    fn list(&mut self, _: &mut Vec<App>) -> Result<(), Error> {
        Ok(())
    }
    fn ask(&mut self, _: &mut App) {}
    fn remove(&mut self, _: &str) -> Result<(), Error> {
        Ok(())
    }
}

impl Make for Fake {
    type Apps = Fake;
    type Install = Fake;
    type Trust = Fake;
    fn apps(&self) -> Fake {
        self.clone()
    }
    fn install(&self) -> Fake {
        self.clone()
    }
    fn trust(&self) -> Fake {
        self.clone()
    }
}

fn world(f: impl FnOnce(&mut World)) -> Fake {
    let w = Fake::default();
    f(&mut w.0.borrow_mut());
    w
}

fn draw(px: &mut [u16], mut frame: impl FnMut(&mut lichen_ui::Surface) -> Frame) -> bool {
    let mut exit = false;
    render_with(px, N, N, |s| {
        let f = frame(s);
        exit = f.exit;
        f.damage
    });
    exit
}

fn buf() -> Vec<u16> {
    vec![0u16; N as usize * N as usize]
}

fn inst(s: &mut InstallScreen<Fake>, px: &mut [u16], k: Option<Key>) -> bool {
    draw(px, |surface| s.frame(surface, k))
}

fn pubs(s: &mut PublishersScreen<Fake>, px: &mut [u16], k: Option<Key>) -> bool {
    draw(px, |surface| s.frame(surface, k))
}

#[test]
fn packages_on_the_card_are_listed_and_an_empty_card_says_so() {
    let mut px = buf();
    let mut s = InstallScreen::new(world(|w| w.packages = vec!["tetris", "ssh"]));
    inst(&mut s, &mut px, None);
    assert_eq!(s.packages().len(), 2);
    let mut s = InstallScreen::new(world(|_| {}));
    inst(&mut s, &mut px, None);
    assert!(s.packages().is_empty());
    assert_eq!(s.empty(), ["No package is on the card.", "Put <name>.pkg in a folder named packages on the card."]);
}

/// #985: what a browser makes of a second download is on the list with what is wrong, and starts nothing.
#[test]
fn a_file_that_is_not_named_as_an_app_says_so() {
    let w = world(|w| (w.packages, w.misnamed) = (vec!["ssh"], vec!["calc (1).pkg"]));
    let mut px = buf();
    let mut s = InstallScreen::new(w.clone());
    inst(&mut s, &mut px, None);
    assert_eq!(s.packages()[1].name.as_str(), "calc (1).pkg");
    inst(&mut s, &mut px, Some(Key::Down));
    inst(&mut s, &mut px, Some(Key::Enter));
    assert!(w.0.borrow().started.is_empty() && !s.busy());
    assert_eq!(s.notice(), "The file needs its app's own name, like calc.pkg. Rename it.");
}

/// #985: a card from the shop has no place for apps: the page says that and where to go, not that a package is missing,
/// and goes on saying it after a key.
#[test]
fn a_card_that_is_not_prepared_says_where_to_prepare_it() {
    let mut px = buf();
    let mut s = InstallScreen::new(world(|w| w.unread = Some(UNPREPARED)));
    for key in [None, Some(Key::Down)] {
        inst(&mut s, &mut px, key);
        assert_eq!((s.empty(), s.notice()), (text::NOT_PREPARED, ""));
    }
    // any other failure is told as before
    let s = InstallScreen::new(world(|w| w.unread = Some(Error::NODEV)));
    assert_eq!(s.notice(), "No SD card: insert one.");
}

/// The page as pictures in the test's own directory.
#[test]
fn the_install_page_draws() {
    let list = world(|w| {
        w.packages = vec!["calc", "tetris"];
        w.misnamed = vec!["calc (1).pkg", "a-very-long-name-that-a-computer-gave-this-package.pkg"];
    });
    for (name, w) in [("list", list), ("empty", world(|_| {})), ("plain", world(|w| w.unread = Some(UNPREPARED)))] {
        let mut px = buf();
        let mut s = InstallScreen::new(w);
        inst(&mut s, &mut px, None);
        let n = usize::from(N);
        let mut out = b"P6\n720 720\n255\n".to_vec();
        for i in 0..n * n {
            // the framebuffer is the panel's, turned a quarter
            let v = px[(n - 1 - i % n) * n + i / n];
            out.extend([(v >> 11) << 3, (v >> 5 & 63) << 2, (v & 31) << 3].map(|c| c as u8));
        }
        let to = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("install-{name}.ppm"));
        std::fs::write(to, out).unwrap();
    }
}

/// Every sentence of the page fits its line.
#[test]
fn the_words_about_packages_fit_the_screen() {
    let said = [
        "Put <name>.pkg in a folder named packages on the card.",
        "The file needs its app's own name, like calc.pkg. Rename it.",
        "There are too many files: not every package is shown.",
        text::install_failure("pkg_name", None),
        text::NOT_PREPARED[0],
        text::NOT_PREPARED[1],
    ];
    for l in said {
        assert!(Surface::text_width(l, TextSize::Body) <= 720 - 2 * 36, "{l}");
    }
}

#[test]
fn the_page_lists_as_many_packages_as_there_can_be_apps() {
    let ids: Vec<&'static str> = (0..MAX_PACKAGES + 1).map(|i| &*format!("p{i:03}").leak()).collect();
    for (on_card, last) in [(17, "p016"), (MAX_PACKAGES + 1, "p127")] {
        let w = world(|w| w.packages = ids[..on_card].to_vec());
        let mut px = buf();
        let mut s = InstallScreen::new(w.clone());
        inst(&mut s, &mut px, None);
        for _ in 1..on_card.min(MAX_PACKAGES) {
            inst(&mut s, &mut px, Some(Key::Down));
        }
        inst(&mut s, &mut px, Some(Key::Enter));
        assert_eq!(w.0.borrow().started, [last], "the last row can be installed");
    }
}

#[test]
fn an_install_is_followed_to_its_end() {
    let w = world(|w| {
        w.packages = vec!["tetris"];
        w.script = vec![status(Phase::Reading, ""), status(Phase::Writing, ""), status(Phase::Done, "")];
    });
    let mut px = buf();
    let mut s = InstallScreen::new(w.clone());
    inst(&mut s, &mut px, None);
    inst(&mut s, &mut px, Some(Key::Enter));
    assert_eq!(w.0.borrow().started, ["tetris"]);
    assert!(s.busy());
    s.refresh();
    assert!(s.busy());
    s.refresh();
    assert!(!s.busy());
    assert_eq!(s.notice(), "Installed tetris.");
}

#[test]
fn an_install_over_an_installed_app_ends_as_an_update() {
    let w = world(|w| {
        w.packages = vec!["tetris"];
        w.installed = vec!["tetris"];
        w.script = vec![status(Phase::Writing, ""), status(Phase::Done, "")];
    });
    let mut px = buf();
    let mut s = InstallScreen::new(w);
    inst(&mut s, &mut px, None);
    inst(&mut s, &mut px, Some(Key::Enter));
    s.refresh();
    s.refresh();
    assert_eq!(s.notice(), "Updated tetris.");
}

#[test]
fn an_install_that_cannot_read_what_was_kept_says_so_and_what_helps() {
    for (installed, told) in [
        (vec!["tetris"], "Installed, but it cannot read what the old version kept: install it again."),
        (vec![], "Installed, but it cannot keep passwords: install it again."),
    ] {
        let w = world(|w| {
            w.packages = vec!["tetris"];
            w.installed = installed;
            w.script = vec![status(Phase::Writing, ""), status(Phase::Done, "secret_pin")];
        });
        let mut px = buf();
        let mut s = InstallScreen::new(w);
        inst(&mut s, &mut px, None);
        inst(&mut s, &mut px, Some(Key::Enter));
        s.refresh();
        s.refresh();
        assert_eq!(s.notice(), told);
    }
}

#[test]
fn the_question_is_shown_and_the_page_never_answers_it() {
    let w = world(|w| {
        w.packages = vec!["tetris"];
        w.script = vec![status(Phase::Asking, "")];
    });
    let mut px = buf();
    let mut s = InstallScreen::new(w.clone());
    inst(&mut s, &mut px, None);
    inst(&mut s, &mut px, Some(Key::Enter));
    let q = s.question().expect("the kernel is asking");
    assert_eq!(row_words(&q), ["network: internet and Wi-Fi"]);
    assert_eq!(rights::words(q.question)[0], "Trust this publisher?");
    // the memory the record will hold is named here too (#968)
    let big = rights_status(Question::Publisher, 0, 4 << 20, 1);
    assert_eq!(row_words(&big), ["memory: 4 MB", "graphics: 1 KB"]);
    // keys while it asks start nothing and leave the page where it is (the kernel decides from its own scan)
    for k in [Key::Enter, Key::Enter, Key::Down] {
        assert!(!inst(&mut s, &mut px, Some(k)));
        assert!(s.question().is_some());
    }
    assert_eq!(w.0.borrow().started.len(), 1, "no second install from a key at the question");
    // Back is the kernel's decline: the page does not leave, it shows what came of it
    w.0.borrow_mut().script = vec![status(Phase::Failed, "not_confirmed")];
    assert!(!inst(&mut s, &mut px, Some(Key::Back)));
    assert!(!s.busy());
    assert_eq!(s.notice(), "Not installed: the publisher was not trusted.");
}

#[test]
fn a_refusal_is_in_words() {
    for (reason, word) in [
        ("pkg_sig_bad", "The signature is not valid. The package was refused."),
        ("pkg_downgrade", "A newer version is installed already."),
        ("publishers_full", "Eight publishers are trusted already. Revoke one first."),
        ("something_new", "That did not work. Try again."),
        // #934: a package newer than the OS says so; the other ELF refusals are a damaged package
        ("pkg_unknown_cap", "This package asks for something this Lichen OS does not have. Update the OS first."),
        ("pkg_elf_manifest", "The package is damaged. Copy it to the card again."),
        ("pkg_elf", "The package is damaged. Copy it to the card again."),
        ("pkg_name", "The file is not named after the app in it. Give it that name."),
    ] {
        assert_eq!(text::install_failure(reason, None), word);
    }
    let w = world(|w| {
        w.packages = vec!["tetris"];
        w.start = Some(Error::BUSY);
        w.script = vec![status(Phase::Idle, "")];
    });
    let mut px = buf();
    let mut s = InstallScreen::new(w);
    inst(&mut s, &mut px, None);
    inst(&mut s, &mut px, Some(Key::Enter));
    assert!(!s.busy());
    assert_eq!(s.notice(), "Another install is running. Wait for it.");
}

#[test]
fn back_cannot_hide_an_install_that_may_still_ask() {
    let w = world(|w| {
        w.packages = vec!["tetris"];
        w.script = vec![status(Phase::Reading, ""), status(Phase::Asking, ""), status(Phase::Writing, "")];
    });
    let mut px = buf();
    let mut s = InstallScreen::new(w.clone());
    inst(&mut s, &mut px, None);
    inst(&mut s, &mut px, Some(Key::Enter));
    // Back while reading: the page stays, so the question that follows is seen
    assert!(!inst(&mut s, &mut px, Some(Key::Back)));
    assert!(s.busy());
    assert!(s.question().is_some(), "the key's refresh already shows what the kernel asks");
    // a key at the question is the kernel's: here it is Writing by then, and Back leaves the page
    w.0.borrow_mut().script = vec![status(Phase::Writing, "")];
    assert!(!inst(&mut s, &mut px, Some(Key::Back)));
    assert!(!s.busy(), "from a writing install Back returns to the list");
    assert!(inst(&mut s, &mut px, Some(Key::Back)), "from the list Back leaves");
}

#[test]
fn a_page_opened_over_a_running_install_follows_it() {
    let w = world(|w| {
        w.packages = vec!["tetris"];
        w.script = vec![status(Phase::Asking, "")];
        w.live = true;
    });
    let mut px = buf();
    let mut s = InstallScreen::new(w.clone());
    inst(&mut s, &mut px, None);
    assert!(s.question().is_some(), "opened while the kernel asks: shown at once");
    assert!(s.busy());
    // a start that meets EBUSY adopts the install that runs
    let w = world(|w| {
        w.packages = vec!["tetris"];
        w.script = vec![status(Phase::Reading, "")];
        w.start = Some(Error::BUSY);
    });
    let mut s = InstallScreen::new(w.clone());
    assert!(!s.busy());
    w.0.borrow_mut().live = true; // another start (the dev console's, or a second page) is under way
    inst(&mut s, &mut px, None);
    inst(&mut s, &mut px, Some(Key::Enter));
    assert!(s.busy());
}

#[test]
fn revoke_is_asked_twice_and_says_what_it_does() {
    let w = world(|w| w.trusted = vec![ID, [9; 8]]);
    let mut px = buf();
    let mut s = PublishersScreen::new(w.clone());
    pubs(&mut s, &mut px, None);
    assert_eq!(s.publishers().len(), 2);
    pubs(&mut s, &mut px, Some(Key::Enter));
    // on the details: the button is the only widget
    pubs(&mut s, &mut px, Some(Key::Enter));
    assert!(s.asking());
    assert!(w.0.borrow().revoked.is_empty());
    pubs(&mut s, &mut px, Some(Key::Enter));
    assert_eq!(w.0.borrow().revoked, [ID]);
    assert_eq!(s.publishers(), [[9; 8]]);
    assert_eq!(s.notice(), "Revoked. Its apps keep running.");
    assert_eq!(
        lichen_appmgr::publishers::EFFECT,
        ["Its installed apps keep running.", "Its next update asks you again."]
    );
}

#[test]
fn any_other_key_drops_the_revoke_question_and_a_failure_keeps_the_publisher() {
    let w = world(|w| {
        w.trusted = vec![ID];
        w.revoke_fail = Some(Error::IO);
    });
    let mut px = buf();
    let mut s = PublishersScreen::new(w.clone());
    pubs(&mut s, &mut px, None);
    pubs(&mut s, &mut px, Some(Key::Enter));
    pubs(&mut s, &mut px, Some(Key::Enter));
    assert!(s.asking());
    pubs(&mut s, &mut px, Some(Key::Down));
    assert!(!s.asking());
    pubs(&mut s, &mut px, Some(Key::Enter));
    pubs(&mut s, &mut px, Some(Key::Enter));
    assert_eq!(s.publishers().len(), 1, "a revoke that was not saved leaves it trusted");
    assert_eq!(s.notice(), "It could not be saved: still trusted.");
}

#[test]
fn an_empty_publishers_page_explains_and_back_leaves() {
    let mut px = buf();
    let mut s = PublishersScreen::new(world(|_| {}));
    pubs(&mut s, &mut px, None);
    assert!(s.publishers().is_empty());
    assert!(pubs(&mut s, &mut px, Some(Key::Back)));
}

#[test]
fn the_top_page_opens_the_three_pages_and_back_returns() {
    let w = world(|w| w.trusted = vec![ID]);
    let mut px = buf();
    let mut r = Root::new(w);
    let mut step = |r: &mut Root<Fake>, k| draw(&mut px, |s| r.frame(s, k));
    step(&mut r, None);
    assert_eq!(r.page(), 0);
    step(&mut r, Some(Key::Enter));
    assert_eq!(r.page(), 1);
    assert!(!step(&mut r, Some(Key::Back)));
    assert_eq!(r.page(), 0);
    step(&mut r, Some(Key::Down));
    step(&mut r, Some(Key::Enter));
    assert_eq!(r.page(), 2);
    step(&mut r, Some(Key::Back));
    // the top page remembers the row that was open
    step(&mut r, Some(Key::Down));
    step(&mut r, Some(Key::Enter));
    assert_eq!(r.page(), 3);
    step(&mut r, Some(Key::Back));
    assert!(step(&mut r, Some(Key::Back)), "Back on the top page leaves the app");
}

/// The question a trusted publisher's app puts (#968).
fn rights_status(question: Question, caps: u32, heap: u32, shm: u32) -> PkgStatus {
    PkgStatus { question, caps, heap, shm, ..status(Phase::Asking, "") }
}

fn row_words(st: &PkgStatus) -> Vec<String> {
    let (rows, n) = rights::rows(st);
    let what = |w: &str, bytes: u32| if bytes == 0 { w.to_string() } else { text::size(bytes).as_str().to_string() };
    rows[..n].iter().map(|&(name, w, bytes)| format!("{name}: {}", what(w, bytes))).collect()
}

#[test]
fn the_rights_question_has_a_row_for_each_right() {
    let new = rights_status(Question::NewApp, cap::NET | cap::BACKGROUND, 2 << 20, 4096);
    let all = ["network: internet and Wi-Fi", "background: run while closed", "memory: 2 MB", "graphics: 4 KB"];
    assert_eq!(row_words(&new), all);
    assert_eq!(row_words(&rights_status(Question::NewApp, 0, 0, 0)), ["nothing extra: its screen and own files"]);
    // an update shows only what is new, and never says "nothing extra"
    assert_eq!(row_words(&rights_status(Question::MoreRights, 0, 1 << 20, 0)), ["memory: 1 MB"]);
    let hears = PkgStatus { services: 1 << id::LORA | 1 << id::SENSOR, ..rights_status(Question::NewApp, 0, 0, 0) };
    assert_eq!(row_words(&hears), ["hear LoRa: receive what is sent", "sensors: read the sensors"]);
    assert_eq!(rights::rows(&everything(8 << 20)).1, rights::ROWS_MAX, "every row fits");
}

/// Every right and service a question could name, and both memories.
fn everything(heap: u32) -> PkgStatus {
    let services = told_services(u32::MAX, 0);
    PkgStatus { services, ..rights_status(Question::MoreRights, cap::SD_CEILING, heap, heap) }
}

#[test]
fn every_word_of_the_rights_page_fits_the_screen() {
    for q in [Question::Publisher, Question::NewApp, Question::MoreRights] {
        let [subject, head, enter, other] = rights::words(q);
        assert!(36 + Surface::text_width(subject, TextSize::Heading) <= 720 - 36, "{subject}");
        for (x, word) in [(36, head), (192, enter), (192, other)] {
            assert!(x + Surface::text_width(word, TextSize::Body) <= 720 - 36, "{word}");
        }
    }
    let (rows, n) = rights::rows(&everything(u32::MAX));
    for &(name, what, _) in &rows[..n] {
        assert!(68 + Surface::text_width(name, TextSize::Heading) < 372, "{name} runs into its meaning");
        assert!(372 + Surface::text_width(what, TextSize::Body) <= 720 - 36, "{what}");
    }
    let none = rights_status(Question::NewApp, 0, 0, 0);
    let (name, what, _) = rights::rows(&none).0[0];
    assert!(68 + Surface::text_width(name, TextSize::Heading) < 372);
    assert!(372 + Surface::text_width(what, TextSize::Body) <= 720 - 36);
}

#[test]
fn a_no_to_the_rights_question_says_what_stays() {
    for (question, word) in [
        (Question::NewApp, "Not installed: you did not allow it."),
        (Question::MoreRights, "Not updated: the installed version stays."),
    ] {
        let w = world(|w| {
            w.packages = vec!["tetris"];
            w.script = vec![rights_status(question, cap::NET, 0, 0)];
        });
        let mut px = buf();
        let mut s = InstallScreen::new(w.clone());
        inst(&mut s, &mut px, None);
        inst(&mut s, &mut px, Some(Key::Enter));
        assert_eq!(s.question().expect("the kernel is asking").question, question);
        let asked = px.clone();
        // the page is drawn once and no key of its own answers it
        inst(&mut s, &mut px, Some(Key::Down));
        s.refresh();
        inst(&mut s, &mut px, None);
        assert!(s.question().is_some() && px == asked);
        assert_eq!(w.0.borrow().started.len(), 1);
        w.0.borrow_mut().script = vec![status(Phase::Failed, "not_confirmed")];
        s.refresh();
        assert_eq!(s.notice(), word);
    }
}

#[test]
fn a_status_that_cannot_be_read_does_not_drop_the_question() {
    let w = world(|w| {
        w.packages = vec!["tetris"];
        w.script = vec![status(Phase::Asking, "")];
    });
    let mut px = buf();
    let mut s = InstallScreen::new(w.clone());
    inst(&mut s, &mut px, None);
    inst(&mut s, &mut px, Some(Key::Enter));
    w.0.borrow_mut().deaf = true;
    s.refresh();
    assert!(s.busy() && s.question().is_some(), "the kernel may still be asking: no list under the next Enter");
    inst(&mut s, &mut px, Some(Key::Enter));
    assert_eq!(w.0.borrow().started.len(), 1);
    // The press that says no is the kernel's and never comes here, but a Back comes when it is let go: this one may have
    // been pressed before the question came up. The next one was pressed with none open, so it may leave.
    inst(&mut s, &mut px, Some(Key::Back));
    assert!(s.busy() && s.question().is_some(), "an Enter meant for the list could answer it");
    inst(&mut s, &mut px, Some(Key::Back));
    assert!(!s.busy());
    assert_eq!(s.notice(), "The install could not be followed.");
    // The same when the page never read the question: the kernel may have put it, and the answer that said so was lost.
    // An install that writes has no question left, so the first Back leaves. None: no state was ever read.
    for (phase, stays) in [(Some(Phase::Reading), true), (None, true), (Some(Phase::Writing), false)] {
        let w = world(|w| {
            w.packages = vec!["tetris"];
            w.script = phase.map(|p| status(p, "")).into_iter().collect();
        });
        let mut s = InstallScreen::new(w.clone());
        inst(&mut s, &mut px, None);
        w.0.borrow_mut().deaf = phase.is_none();
        inst(&mut s, &mut px, Some(Key::Enter));
        w.0.borrow_mut().deaf = true;
        inst(&mut s, &mut px, Some(Key::Back));
        assert_eq!(s.busy(), stays);
        inst(&mut s, &mut px, Some(Key::Back));
        assert!(!s.busy());
    }
}

#[test]
fn the_longest_names_fit_and_memory_reads_as_people_say_it() {
    let st = PkgStatus { version: Label::new("123456.123456.1234567890"), ..status(Phase::Asking, "") };
    let line = rights::byline(&st);
    assert!(36 + Surface::text_width(line.as_str(), TextSize::Body) <= 720 - 36, "{}", line.as_str());
    assert!(36 + Surface::text_width(&"w".repeat(32), TextSize::Body) <= 720 - 36);
    for (bytes, said) in [(2 << 20, "2 MB"), (256 << 10, "256 KB"), (1536 << 10, "1536 KB"), (1, "1 KB"), (0, "0 KB")] {
        assert_eq!(text::size(bytes).as_str(), said);
    }
}

#[test]
fn a_yes_that_met_a_changed_card_says_the_publisher_stays_trusted() {
    let said = text::install_failure("package_changed", Some(Question::Publisher));
    assert!(said.contains("trusted now"), "{said}");
    assert!(Surface::text_width(said, TextSize::Body) <= 720 - 2 * 36);
    assert!(!text::install_failure("record_changed", Some(Question::NewApp)).contains("trusted"));
}
