//! The installed apps page over a scripted platform: the list and its states, an empty card, the details with what an app
//! may use, Remove asked twice, Back, and failures shown with their reason.
use lichen_appmgr::platform::{App, Platform};
use lichen_appmgr::{text, AppsScreen};
use lichen_home::home::Line;
use lichen_home::present::render_with;
use lichen_sdk::abi::apprec::Health;
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::Error;
use lichen_ui::Key;
use std::cell::RefCell;
use std::fmt::Write;
use std::rc::Rc;

const N: u16 = 720;

fn line(s: &str) -> Line {
    let mut l = Line::new();
    l.write_str(s).unwrap();
    l
}

fn app(id: &str, health: Health) -> App {
    App {
        id: line(id),
        title: line(&id.to_uppercase()),
        health,
        version: line("1.2"),
        publisher: matches!(health, Health::Ready).then_some([0xab, 0, 1, 2, 3, 4, 5, 0xff]),
        caps: cap::NET | cap::LORA,
        heap: 1 << 20,
        shm: 256 << 10,
    }
}

#[derive(Default)]
struct Log {
    apps: Vec<App>,
    removed: Vec<String>,
    fail: Option<Error>,
    list_fail: Option<Error>,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<Log>>);

impl Platform for Fake {
    fn list(&mut self) -> Result<Vec<App>, Error> {
        let l = self.0.borrow();
        l.list_fail.map_or(Ok(l.apps.clone()), Err)
    }
    fn remove(&mut self, id: &str) -> Result<(), Error> {
        let mut l = self.0.borrow_mut();
        if let Some(e) = l.fail {
            return Err(e);
        }
        l.removed.push(id.into());
        l.apps.retain(|a| a.id.as_str() != id);
        Ok(())
    }
}

fn fake(apps: Vec<App>) -> Fake {
    let f = Fake::default();
    f.0.borrow_mut().apps = apps;
    f
}

fn buf() -> Vec<u16> {
    vec![0u16; N as usize * N as usize]
}

fn press(s: &mut AppsScreen<Fake>, px: &mut [u16], k: Option<Key>) -> bool {
    let mut exit = false;
    render_with(px, N, N, |surface| {
        let f = s.frame(surface, k);
        exit = f.exit;
        f.damage
    });
    exit
}

#[test]
fn rows_and_details_are_in_words() {
    let a = app("tetris", Health::Ready);
    assert_eq!(text::summary(&a).as_str(), "version 1.2");
    let d = text::details(&a);
    assert_eq!(d[0].as_str(), "Installed from a signed package.");
    assert_eq!(d[2].as_str(), "Publisher ab000102030405ff");
    assert_eq!(d[3].as_str(), "May use: network, LoRa radio");
    assert_eq!(d[4].as_str(), "Memory: 1024 KiB, graphics 256 KiB");
    assert_eq!(text::may_use(0).as_str(), "May use: nothing extra");
    for (h, word) in [
        (Health::Unregistered, "not signed"),
        (Health::Torn, "incomplete"),
        (Health::Dangling, "incomplete"),
        (Health::BadRecord, "damaged"),
    ] {
        assert_eq!(text::summary(&app("x", h)).as_str(), word);
    }
    // an app without a record shows no publisher or grants
    assert_eq!(text::details(&app("x", Health::Unregistered))[2].as_str(), "");
}

#[test]
fn enter_opens_details_and_remove_asks_first() {
    let f = fake(vec![app("tetris", Health::Ready), app("notes", Health::Ready)]);
    let mut s = AppsScreen::new(f.clone());
    let mut px = buf();
    press(&mut s, &mut px, None);
    press(&mut s, &mut px, Some(Key::Down));
    press(&mut s, &mut px, Some(Key::Enter));
    assert_eq!(s.open().map(|a| a.id.as_str()), Some("notes"));
    press(&mut s, &mut px, Some(Key::Enter));
    assert!(s.asking(), "the first Enter on Remove only asks (R3)");
    assert!(f.0.borrow().removed.is_empty());
    assert!(!press(&mut s, &mut px, Some(Key::Back)), "Back drops the question (R6)");
    assert!(!s.asking() && s.open().is_some());
    press(&mut s, &mut px, Some(Key::Enter));
    press(&mut s, &mut px, Some(Key::Enter));
    assert_eq!(f.0.borrow().removed, ["notes"]);
    assert!(s.open().is_none());
    assert_eq!(s.notice(), "Removed NOTES.");
    assert_eq!(s.apps().len(), 1);
}

#[test]
fn back_leaves_the_list_and_returns_from_details() {
    let mut s = AppsScreen::new(fake(vec![app("tetris", Health::Ready)]));
    let mut px = buf();
    press(&mut s, &mut px, None);
    press(&mut s, &mut px, Some(Key::Enter));
    assert!(s.open().is_some());
    assert!(!press(&mut s, &mut px, Some(Key::Back)));
    assert!(s.open().is_none());
    assert!(press(&mut s, &mut px, Some(Key::Back)));
}

#[test]
fn an_empty_card_and_a_refused_remove_say_why() {
    let mut empty = AppsScreen::new(Fake::default());
    let mut px = buf();
    press(&mut empty, &mut px, None);
    assert!(empty.apps().is_empty());
    let f = fake(vec![app("tetris", Health::Ready)]);
    f.0.borrow_mut().fail = Some(Error::INVAL);
    let mut s = AppsScreen::new(f.clone());
    press(&mut s, &mut px, None);
    press(&mut s, &mut px, Some(Key::Enter));
    press(&mut s, &mut px, Some(Key::Enter));
    press(&mut s, &mut px, Some(Key::Enter));
    assert!(s.notice().contains("damaged"), "{}", s.notice());
    assert!(!s.asking());
    let g = Fake::default();
    g.0.borrow_mut().list_fail = Some(Error::NODEV);
    assert!(AppsScreen::new(g).notice().contains("SD card"));
}

/// The real platform: a card without `/apps` has no apps, and no fs service is said as such.
#[test]
fn the_sdk_platform_reads_an_empty_card_as_no_apps() {
    use lichen_appmgr::SdkPlatform;
    use lichen_sdk::abi::msg;
    use lichen_sdk::abi::svc::{fs, id};
    use lichen_sdk::mock::{Answer, MockOs};
    let os = MockOs::new();
    os.serve(id::FS, |_, bytes| {
        let (h, _) = msg::decode::<fs::Request>(bytes).unwrap();
        let mut out = [0u8; msg::MSG_MAX];
        let h = msg::Header { kind: msg::Kind::Request, ..h };
        let n = msg::encode_error(&h, lichen_sdk::abi::err::ENOENT, &mut out).unwrap();
        Answer::from(out[..n].to_vec())
    });
    assert_eq!(SdkPlatform::connect(&os).list().map(|a| a.len()), Ok(0));
    let none = MockOs::new();
    let mut p = SdkPlatform::connect(&none);
    assert_eq!(p.list().map(|a| a.len()), Err(Error::NODEV));
    assert_eq!(p.remove("x"), Err(Error::NODEV));
}
