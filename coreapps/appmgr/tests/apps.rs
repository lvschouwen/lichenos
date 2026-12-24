//! The installed apps page over a scripted platform: the list and its states, an empty card, the details with what an app
//! may use, Remove asked twice, Back, and failures shown with their reason.
use lichen_appmgr::platform::{App, ByHand, Platform, Short, MAX_APPS};
use lichen_appmgr::{text, AppsScreen, SdkPlatform};
use lichen_home::present::render_with;
use lichen_sdk::abi::apprec::Health;
use lichen_sdk::abi::manifest::{cap, told_services};
use lichen_sdk::abi::svc::id;
use lichen_sdk::Error;
use lichen_ui::{Key, Surface, TextSize};
use std::cell::RefCell;
use std::rc::Rc;

const N: u16 = 720;

fn app(id: &str, health: Health) -> App {
    App {
        id: Short::new(id),
        title: Short::new(&id.to_uppercase()),
        health,
        version: Short::new("1.2"),
        publisher: matches!(health, Health::Ready).then_some([0xab, 0, 1, 2, 3, 4, 5, 0xff]),
        caps: cap::NET | cap::LORA,
        services: 0,
        heap: 1 << 20,
        shm: 256 << 10,
        by_hand: ByHand::Unread,
    }
}

fn listed_by(p: &mut impl Platform) -> Result<Vec<App>, Error> {
    let mut out = Vec::new();
    p.list(&mut out).map(|()| out)
}

#[derive(Default)]
struct Log {
    apps: Vec<App>,
    removed: Vec<String>,
    fail: Option<Error>,
    list_fail: Option<Error>,
    asked: Vec<String>,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<Log>>);

impl Platform for Fake {
    fn list(&mut self, out: &mut Vec<App>) -> Result<(), Error> {
        let l = self.0.borrow();
        l.list_fail.map_or(Ok(()), Err)?;
        out.extend(l.apps.iter().take(MAX_APPS + 1));
        Ok(())
    }
    fn ask(&mut self, a: &mut App) {
        self.0.borrow_mut().asked.push(a.id.as_str().into());
        a.by_hand = ByHand::Read;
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
    assert_eq!(d[4].as_str(), "Memory: 1 MB, graphics 256 KB");
    assert_eq!(text::may_use(0, 0)[0].as_str(), "May use: nothing extra");
    // what a service gives without a capability is named too (#968)
    assert_eq!(text::may_use(0, 1 << id::LORA)[0].as_str(), "May use: hear LoRa");
    // every right an SD app can hold is readable within the margins, and retuning the radio is named apart from using it
    // (#936)
    let ungated = told_services(u32::MAX, cap::SD_CEILING);
    let [first, second] = text::may_use(cap::SD_CEILING, ungated);
    assert_eq!(first.as_str(), "May use: network, LoRa radio, hear LoRa, radio settings,");
    assert_eq!(second.as_str(), "radio scan, sensors, stored secrets, background, other apps");
    let mut all = app("all", Health::Ready);
    (all.caps, all.services) = (cap::SD_CEILING, ungated);
    let d = text::details(&all);
    for l in &d {
        assert!(Surface::text_width(l.as_str(), TextSize::Body) <= 720 - 2 * 36, "{:?}", l.as_str());
    }
    assert_eq!((d[3].as_str(), d[4].as_str()), (first.as_str(), second.as_str()));
    assert_eq!(d[6].as_str(), "Saved data is kept when it is removed.");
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
    f.0.borrow_mut().fail = Some(Error::NOSPC);
    let mut s = AppsScreen::new(f.clone());
    press(&mut s, &mut px, None);
    press(&mut s, &mut px, Some(Key::Enter));
    press(&mut s, &mut px, Some(Key::Enter));
    press(&mut s, &mut px, Some(Key::Enter));
    assert!(s.notice().contains("full"), "{}", s.notice());
    assert!(!s.asking());
    // #892: the kernel leaves an app that runs alone; a card in use is for later
    for (e, says) in [
        (Error::BUSY, "It is running: stop it first."),
        // or an earlier removal does not get finished; and what fails is the card or the badge's own memory
        (Error::AGAIN, "Busy or an earlier removal is unfinished. Try again or restart."),
        (Error::IO, "The SD card or the badge's memory failed. Restart the badge."),
    ] {
        assert!(
            Surface::text_width(says, TextSize::Body) <= 720 - 2 * 36,
            "{says}: {}",
            Surface::text_width(says, TextSize::Body)
        );
        f.0.borrow_mut().fail = Some(e);
        press(&mut s, &mut px, Some(Key::Enter));
        press(&mut s, &mut px, Some(Key::Enter));
        assert_eq!(s.notice(), says);
        assert!(s.open().is_some(), "its details stay");
    }
    let g = Fake::default();
    g.0.borrow_mut().list_fail = Some(Error::NODEV);
    assert!(AppsScreen::new(g).notice().contains("SD card"));
}

/// #975: what does not fit is not listed, and the page says so.
#[test]
fn a_list_past_its_end_is_said_to_be_cut() {
    let page = |n: usize| {
        let mut px = buf();
        let mut s = AppsScreen::new(fake((0..n).map(|i| app(&format!("a{i:03}"), Health::Ready)).collect()));
        press(&mut s, &mut px, None);
        (s.apps().len(), px)
    };
    let ((all, whole), (cut, said)) = (page(128), page(129));
    assert_eq!((all, cut), (128, 128));
    assert!(whole != said, "the two pages list the same rows: only the note differs");
}

/// #968: only opening its details reads what an app copied by hand asks for.
#[test]
fn a_hand_copied_app_is_asked_about_when_its_details_open() {
    let f = fake(vec![app("tetris", Health::Ready), app("hand", Health::Unregistered)]);
    let mut s = AppsScreen::new(f.clone());
    let mut px = buf();
    press(&mut s, &mut px, None);
    press(&mut s, &mut px, Some(Key::Enter));
    press(&mut s, &mut px, Some(Key::Back));
    assert!(f.0.borrow().asked.is_empty());
    press(&mut s, &mut px, Some(Key::Down));
    press(&mut s, &mut px, Some(Key::Enter));
    assert_eq!(f.0.borrow().asked, ["hand"]);
}

/// #968: the list is read again after a Remove that failed, and what the page said about the app with it.
#[test]
fn a_failed_remove_still_says_what_a_hand_copied_app_gets() {
    let f = fake(vec![app("hand", Health::Unregistered)]);
    f.0.borrow_mut().fail = Some(Error::IO);
    let mut s = AppsScreen::new(f.clone());
    let mut px = buf();
    press(&mut s, &mut px, None);
    for _ in 0..3 {
        press(&mut s, &mut px, Some(Key::Enter));
    }
    assert!(!s.notice().is_empty());
    assert_eq!(s.open().map(|a| a.by_hand), Some(ByHand::Read));
}

/// #975: the list is one block, read into again; a second one beside it would not fit the app's heap.
#[test]
fn a_full_list_is_read_again_into_the_same_block() {
    let f = fake((0..MAX_APPS + 1).map(|i| app(&format!("a{i:03}"), Health::Ready)).collect());
    let mut s = AppsScreen::new(f.clone());
    let mut px = buf();
    press(&mut s, &mut px, None);
    let block = s.apps().as_ptr();
    for _ in 0..3 {
        press(&mut s, &mut px, Some(Key::Enter));
    }
    assert_eq!(f.0.borrow().removed, ["a000"]);
    assert_eq!((s.apps().len(), s.apps().as_ptr()), (MAX_APPS, block));
}

/// The real platform: a card without `/apps` has no apps, and no fs service is said as such.
#[test]
fn the_sdk_platform_reads_an_empty_card_as_no_apps() {
    use lichen_appmgr::SdkPlatform;
    use lichen_sdk::abi::svc::id;
    use lichen_sdk::mock::MockOs;
    let os = MockOs::new();
    os.serve(id::FS, |_, bytes| card_server(bytes, true, true));
    assert_eq!(listed_by(&mut SdkPlatform::connect(&os)).map(|a| a.len()), Ok(0));
    let none = MockOs::new();
    let mut p = SdkPlatform::connect(&none);
    assert_eq!(listed_by(&mut p).map(|a| a.len()), Err(Error::NOSYS));
    assert_eq!(p.remove("x"), Err(Error::NOSYS), "the same words as the list's");
}

/// A fs service that answers CARD as given and every other request ENOENT (an empty volume).
fn card_server(bytes: &[u8], present: bool, mounted: bool) -> lichen_sdk::mock::Answer {
    use lichen_sdk::abi::msg;
    use lichen_sdk::abi::svc::fs::{Card, FileKind, Reply, Request, Stat};
    let (h, req) = msg::decode::<Request>(bytes).unwrap();
    let mut out = [0u8; msg::MSG_MAX];
    let h = msg::Header { kind: msg::Kind::Request, ..h };
    let n = match req.unwrap() {
        Request::Card => {
            msg::encode(&Reply::Card(Card { present, mounted, read_only: false, capacity: 0 }), h.txn, &mut out)
        }
        // what preparing a card makes
        Request::Stat { path: "/sd/apps" } => {
            msg::encode(&Reply::Stat(Stat { kind: FileKind::Dir, size: 0, mtime: 0 }), h.txn, &mut out)
        }
        _ => msg::encode_error(&h, lichen_sdk::abi::err::ENOENT, &mut out),
    }
    .unwrap();
    lichen_sdk::mock::Answer::from(out[..n].to_vec())
}

/// No card, a card that cannot be mounted and a card that is fine are three different answers (R5, R11), on the Installed
/// apps list and the install page's package list alike.
#[test]
fn no_card_and_an_unreadable_card_are_told_apart_from_an_empty_one() {
    use lichen_appmgr::platform::Installer;
    use lichen_appmgr::platform::SdkSystem;
    use lichen_sdk::abi::svc::id;
    use lichen_sdk::mock::MockOs;
    for (present, mounted, want) in
        [(false, false, Err(Error::NODEV)), (true, false, Err(Error::IO)), (true, true, Ok(0))]
    {
        let os = MockOs::new();
        os.serve(id::FS, move |_, b| card_server(b, present, mounted));
        assert_eq!(listed_by(&mut SdkPlatform::connect(&os)).map(|a| a.len()), want);
        assert_eq!(SdkSystem::connect(&os).packages().map(|a| a.list.len()), want);
    }
    assert!(text::failure(Error::NODEV).contains("insert"));
    assert!(text::failure(Error::IO).contains("cannot be read"));
    assert!(text::install_start(Error::NODEV).contains("insert"));
}

mod card {
    //! A scripted fs service: files by path, for the real platform.
    use super::listed_by;
    use lichen_appmgr::packages::{Packages, MAX_ENTRIES, MAX_PACKAGES};
    use lichen_appmgr::platform::{ByHand, Installer, Platform, SdkSystem, MAX_APPS, UNPREPARED};
    use lichen_appmgr::text;
    use lichen_appmgr::SdkPlatform;
    use lichen_sdk::abi::apprec::{AppRecord, Grants, Health, Phase, MAX_LEN};
    use lichen_sdk::abi::manifest::{cap, Limits};
    use lichen_sdk::abi::msg::{self, Payload};
    use lichen_sdk::abi::svc::fs::{open, Card, DirEntry, FileKind, Reply, Request, Stat};
    use lichen_sdk::abi::svc::id;
    use lichen_sdk::mock::{Answer, MockOs};
    use lichen_sdk::Error;
    use lichen_ui::{Surface, TextSize};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    type Files = Rc<RefCell<BTreeMap<String, Vec<u8>>>>;

    thread_local!(static CLOSED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
    /// A key of `Files` for a card without a system volume.
    const PLAIN: &str = "plain";

    fn reply<'a, P: Payload<'a>>(h: &msg::Header, p: &P) -> Answer {
        let mut out = [0u8; msg::MSG_MAX];
        let n = msg::encode_at(p, h.version, h.txn, &mut out).unwrap();
        out[..n].to_vec().into()
    }

    fn error(h: &msg::Header, code: isize) -> Answer {
        let mut out = [0u8; msg::MSG_MAX];
        let h = msg::Header { kind: msg::Kind::Request, ..*h };
        let n = msg::encode_error(&h, code, &mut out).unwrap();
        out[..n].to_vec().into()
    }

    fn serve(os: &MockOs, files: Files) {
        let mut handles: Vec<(String, usize)> = Vec::new();
        os.serve(id::FS, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            let fs = files.borrow();
            match req.unwrap() {
                Request::Open { path, flags } => {
                    // the page changes nothing under /apps itself (#892): the fs service lets it read
                    if flags & !(open::READ | open::DIR) != 0 {
                        return error(&h, lichen_sdk::abi::err::EACCES);
                    }
                    let there = if flags & open::DIR == 0 {
                        fs.contains_key(path)
                    } else {
                        fs.keys().any(|k| k.strip_prefix(path).is_some_and(|rest| rest.starts_with('/')))
                    };
                    if !there {
                        return error(&h, lichen_sdk::abi::err::ENOENT);
                    }
                    handles.push((path.into(), 0));
                    reply(&h, &Reply::Opened { file: handles.len() as u32 })
                }
                Request::Read { file, len } => {
                    let (p, at) = &mut handles[file as usize - 1];
                    let d = &fs[p.as_str()];
                    let start = (*at).min(d.len());
                    let end = (start + len as usize).min(d.len());
                    let chunk = &d[start..end];
                    *at = end;
                    reply(&h, &Reply::Data { data: chunk })
                }
                Request::ReadDir { dir } => {
                    let (path, at) = &mut handles[dir as usize - 1];
                    let mut ids: Vec<(&str, FileKind)> = fs
                        .keys()
                        .filter_map(|k| {
                            let rest = k.strip_prefix(path.as_str())?.strip_prefix('/')?;
                            Some(rest.split_once('/').map_or((rest, FileKind::File), |(d, _)| (d, FileKind::Dir)))
                        })
                        .collect();
                    ids.dedup();
                    let e = ids.get(*at).map(|&(name, kind)| DirEntry { name, kind, size: 0, truncated: false });
                    *at += 1;
                    reply(&h, &Reply::Entry(e))
                }
                Request::Close { .. } => {
                    CLOSED.set(CLOSED.get() + 1);
                    reply(&h, &Reply::Closed)
                }
                Request::Seek { file, offset, .. } => {
                    handles[file as usize - 1].1 = offset as usize;
                    reply(&h, &Reply::Sought { pos: offset as u64 })
                }
                Request::Card => {
                    reply(&h, &Reply::Card(Card { present: true, mounted: true, read_only: false, capacity: 1 }))
                }
                Request::Stat { path: "/sd/apps" } if !fs.contains_key(PLAIN) => {
                    reply(&h, &Reply::Stat(Stat { kind: FileKind::Dir, size: 0, mtime: 0 }))
                }
                Request::Stat { path } if path.contains("/broken/") => error(&h, lichen_sdk::abi::err::EIO),
                Request::Stat { path } => match fs.get(path) {
                    Some(d) => reply(&h, &Reply::Stat(Stat { kind: FileKind::File, size: d.len() as u64, mtime: 0 })),
                    None => error(&h, lichen_sdk::abi::err::ENOENT),
                },
                _ => error(&h, lichen_sdk::abi::err::ENOSYS),
            }
        });
    }

    /// The kernel's side of a removal: `busy` answers before the end of each, as for one that takes a while.
    fn kernel(os: &MockOs, files: Files, mut busy: u32) {
        use lichen_sdk::abi::svc::system::{Reply, Request};
        os.serve(id::SYSTEM, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            let Request::AppRemove { id } = req.unwrap() else { panic!("the page asked for something else") };
            if id == "g-runs" {
                return error(&h, lichen_sdk::abi::err::EBUSY);
            }
            let rec = format!("/sd/apps/{id}/app.rec");
            let old = files.borrow().get(&rec).cloned();
            let tomb = old.filter(|r| AppRecord::decode(r).is_ok()).map(|_| record(Phase::Removed));
            if busy > 0 {
                busy -= 1;
                return error(&h, lichen_sdk::abi::err::EINPROGRESS);
            }
            files.borrow_mut().remove(&format!("/sd/apps/{id}/app.elf"));
            files.borrow_mut().remove(&rec);
            files.borrow_mut().extend(tomb.map(|t| (rec, t)));
            reply(&h, &Reply::AppRemoved)
        });
    }

    fn record(phase: Phase) -> Vec<u8> {
        let r = AppRecord {
            phase,
            publisher: [1; 8],
            elf_len: 10,
            elf_sha256: [2; 32],
            grants: Grants {
                caps: 0,
                services: 0,
                limits: Limits { heap_max: 1 << 20, shm_max: 1 << 18, handles: 16, cpu_permille: 500 },
                heap_block: 0,
            },
            floor: "1.0",
            version: "1.0",
            title: "Tetris",
        };
        let mut b = [0u8; MAX_LEN];
        let n = r.encode(&mut b).unwrap();
        b[..n].to_vec()
    }

    #[test]
    fn the_real_platform_lists_by_record_and_has_the_kernel_remove() {
        let files: Files = Rc::default();
        {
            let mut f = files.borrow_mut();
            for (id, rec) in [
                ("a-ok", Some(record(Phase::Installed))),
                ("b-cut", Some(record(Phase::Installing))),
                ("c-gone", Some(record(Phase::Removed))),
                ("d-bad", Some(vec![0xAB; 40])),
                ("e-hand", None),
            ] {
                f.insert(format!("/sd/apps/{id}/app.elf"), vec![0; 10]);
                if let Some(r) = rec {
                    f.insert(format!("/sd/apps/{id}/app.rec"), r);
                }
            }
            // a record whose ELF is gone
            f.insert("/sd/apps/f-lost/app.rec".into(), record(Phase::Installed));
        }
        let os = MockOs::new();
        serve(&os, files.clone());
        kernel(&os, files.clone(), 3);
        let mut p = SdkPlatform::connect(&os);
        let got: Vec<(String, Health)> =
            listed_by(&mut p).unwrap().iter().map(|a| (a.id.as_str().to_string(), a.health)).collect();
        let want = [
            ("a-ok", Health::Ready),
            ("b-cut", Health::Torn),
            ("d-bad", Health::BadRecord),
            ("e-hand", Health::Unregistered),
            ("f-lost", Health::Dangling),
        ];
        assert_eq!(got, want.map(|(i, h)| (i.to_string(), h)));
        assert_eq!(listed_by(&mut p).unwrap()[0].title.as_str(), "Tetris");

        p.remove("a-ok").unwrap();
        assert!(!files.borrow().contains_key("/sd/apps/a-ok/app.elf"), "waited for the end");
        assert_eq!(p.remove("g-runs"), Err(Error::BUSY));
        p.remove("d-bad").expect("a damaged record is no reason to keep the app");
        p.remove("e-hand").unwrap();
        assert!(!files.borrow().keys().any(|k| k.starts_with("/sd/apps/e-hand/")));
        assert_eq!(listed_by(&mut p).unwrap().len(), 2);
    }

    /// A card that stops answering in the middle must not leave the folder open: the handles are few.
    #[test]
    fn a_list_that_fails_closes_the_folder() {
        let files: Files = Rc::default();
        files.borrow_mut().insert("/sd/apps/broken/app.elf".into(), vec![0; 10]);
        let os = MockOs::new();
        serve(&os, files);
        let before = CLOSED.get();
        assert_eq!(listed_by(&mut SdkPlatform::connect(&os)).map(|a| a.len()), Err(Error::IO));
        assert_eq!(CLOSED.get(), before + 1);
    }

    /// #968: an app copied by hand says what its ELF asks for, as much of it as a card app gets.
    #[test]
    fn an_app_copied_by_hand_says_what_it_gets() {
        const HELLO: &[u8] = include_bytes!("../../../kcore/src/elf/hello-place8.elf");
        let at = HELLO.windows(4).position(|w| w == b"LMAN").expect("the manifest");
        let mut elf = HELLO.to_vec();
        for (off, v) in [(10, cap::NET | cap::UPDATE), (14, 1 << id::LORA), (18, 3 << 20), (22, u32::MAX)] {
            elf[at + off..at + off + 4].copy_from_slice(&u32::to_le_bytes(v));
        }
        let files: Files = Rc::default();
        files.borrow_mut().insert("/sd/apps/hand/app.elf".into(), elf.clone());
        files.borrow_mut().insert("/sd/apps/junk/app.elf".into(), vec![0x7f; 200]);
        // more sections than are read through: the file says nothing that can be shown
        elf[48..50].copy_from_slice(&97u16.to_le_bytes());
        files.borrow_mut().insert("/sd/apps/many/app.elf".into(), elf);
        let os = MockOs::new();
        serve(&os, files);
        let mut p = SdkPlatform::connect(&os);
        let mut apps = listed_by(&mut p).unwrap();
        assert!(apps.iter().all(|a| a.by_hand == ByHand::Unread), "the list reads no ELF");
        apps.iter_mut().for_each(|a| p.ask(a));
        let (hand, junk, many) = (&apps[0], &apps[1], &apps[2]);
        assert_eq!((hand.by_hand, hand.caps, hand.services), (ByHand::Read, cap::NET, 1 << id::LORA));
        assert_eq!((hand.heap, hand.shm), (4 << 20, 1 << 20));
        let d = text::details(hand);
        assert_eq!(d[1].as_str(), "You are not asked about it: it gets all of this.");
        assert_eq!(d[3].as_str(), "May use: network, hear LoRa");
        assert_eq!(d[4].as_str(), "Memory: 4 MB, graphics 1 MB");
        assert!(Surface::text_width(d[1].as_str(), TextSize::Body) <= 720 - 2 * 36);
        // a file that says nothing is not passed off as an app that asks for nothing
        for a in [junk, many] {
            let d = text::details(a);
            assert_eq!(
                (a.by_hand, d[1].as_str(), d[3].as_str()),
                (ByHand::Unreadable, "What it asks for could not be read.", "")
            );
        }
    }

    /// #975: far more than Home lists, and one past the page's end so it can tell. The packages on the card alike.
    #[test]
    fn the_real_platform_lists_more_apps_than_home_does() {
        for (on_card, listed) in [(40, 40), (MAX_APPS + 40, MAX_APPS + 1)] {
            let files: Files = Rc::default();
            for i in 0..on_card {
                files.borrow_mut().insert(format!("/sd/apps/a{i:03}/app.elf"), vec![0; 10]);
                files.borrow_mut().insert(format!("/sd/apps/a{i:03}/app.pkg"), vec![0; 10]);
            }
            let os = MockOs::new();
            serve(&os, files);
            assert_eq!(listed_by(&mut SdkPlatform::connect(&os)).map(|a| a.len()), Ok(listed));
            let found = SdkSystem::connect(&os).packages().unwrap();
            assert_eq!((found.list.len(), found.more), (on_card.min(MAX_PACKAGES), on_card > MAX_PACKAGES));
        }
    }

    fn card(paths: &[&str]) -> Files {
        Rc::new(RefCell::new(paths.iter().map(|p| (p.to_string(), vec![0; 10])).collect()))
    }

    fn found(files: &Files) -> Packages {
        let os = MockOs::new();
        serve(&os, files.clone());
        SdkSystem::connect(&os).packages().unwrap()
    }

    fn names(p: &Packages) -> Vec<(&str, bool)> {
        p.list.iter().map(|p| (p.name.as_str(), p.named)).collect()
    }

    /// #985: the folder a computer writes comes first, then what the console left; an app in both is there once.
    #[test]
    fn packages_are_found_in_both_places_and_each_app_once() {
        let files = card(&[
            "/sd/packages/calc.pkg",
            "/sd/packages/NOTES.PKG",
            "/sd/apps/calc/app.pkg",
            "/sd/apps/doom/app.pkg",
            "/sd/apps/bare/app.elf",
        ]);
        assert_eq!(names(&found(&files)), [("notes", true), ("calc", true), ("doom", true)]);
        assert_eq!(names(&found(&card(&["/sd/packages/calc.pkg"]))), [("calc", true)]);
        assert_eq!(names(&found(&card(&["/sd/apps/doom/app.pkg"]))), [("doom", true)]);
        assert!(found(&card(&[])).list.is_empty());
    }

    /// What else a computer leaves in the folder is passed over; a package under a name no app can have is not.
    #[test]
    fn only_packages_are_listed_and_a_name_no_app_can_have_is_shown() {
        let long = format!("{}.pkg", "x".repeat(60));
        let files = card(&[
            "/sd/packages/._calc.pkg",
            "/sd/packages/.pkg",
            "/sd/packages/calc (1).pkg",
            "/sd/packages/old.pkg/calc.pkg",
            "/sd/packages/pkg",
            "/sd/packages/readme.txt",
            "/sd/packages/r\u{e9}sum\u{e9}.pkg",
            &format!("/sd/packages/{long}"),
        ]);
        let cut = format!("{}...", "x".repeat(41));
        assert_eq!(names(&found(&files)), [("calc (1).pkg", false), ("r\u{e9}sum\u{e9}.pkg", false), (&*cut, false)]);
    }

    /// A full folder: every package up to the page's number, and an end to the reading.
    #[test]
    fn a_full_folder_is_read_to_a_bound() {
        let folder = |other: usize, pkgs: usize| {
            let other = (0..other).map(|i| format!("/sd/packages/a{i:04}.txt"));
            let paths: Vec<String> = other.chain((0..pkgs).map(|i| format!("/sd/packages/p{i:03}.pkg"))).collect();
            let p = found(&card(&paths.iter().map(String::as_str).collect::<Vec<_>>()));
            (p.list.len(), p.more)
        };
        assert_eq!(folder(0, MAX_PACKAGES), (MAX_PACKAGES, false));
        assert_eq!(folder(0, MAX_PACKAGES + 1), (MAX_PACKAGES, true));
        assert_eq!(folder(1000, 3), (3, false));
        assert_eq!(folder(MAX_ENTRIES + 5, 3), (0, true));
    }

    /// #985: a card with files only is not an empty one: neither page looks for apps on it.
    #[test]
    fn a_card_without_a_system_volume_is_told_apart_from_an_empty_one() {
        let files = card(&[PLAIN, "/sd/packages/calc.pkg"]);
        let os = MockOs::new();
        serve(&os, files);
        assert_eq!(SdkSystem::connect(&os).packages().map(|p| p.list.len()), Err(UNPREPARED));
        let mut p = SdkPlatform::connect(&os);
        assert_eq!(listed_by(&mut p).map(|a| a.len()), Err(UNPREPARED));
        assert_eq!(p.remove("calc"), Err(UNPREPARED));
        assert_eq!(text::failure(UNPREPARED), text::NOT_PREPARED[0]);
        let s = lichen_appmgr::AppsScreen::new(p);
        assert_eq!((s.empty(), s.notice()), (text::NOT_PREPARED, ""));
    }
}
