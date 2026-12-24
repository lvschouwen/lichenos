//! #985: the owner's packages, through the real server over a card with both volumes: what a computer writes to the FAT
//! part is what Apps lists and what the kernel's install job reads. And a card from the shop, with a FAT part only.
use super::*;
use crate::robust::disk::Disk;
use crate::{HybridBackend, HybridToken};
use lichen_abi::manifest::cap;
use lichen_abi::svc::blk::JOB_PATH_MAX;
use lichen_abi::svc::id;
use lichen_appmgr::platform::{Installer, Platform as _, SdkSystem, UNPREPARED};
use lichen_home::platform::{Platform as _, Sd};
use lichen_kcore::instjob::InstallJob;
use lichen_sdk::fs::Fs;
use lichen_sdk::mock::{Answer, MockOs};
use lichen_sdk::Error;

const SECTORS: usize = 80 * 1024;
const APPS: u32 = cap::UPDATE | cap::SETTINGS_WRITE;

struct Card(Disk);
impl Medium<'static> for Card {
    type Dev = Disk;
    type Token = HybridToken<Disk, 5>;
    fn card(&self) -> CardState {
        CardState { present: true, sectors: self.0.sector_count(), write_protected: false, generation: 1 }
    }
    fn attach(&mut self) -> Option<(Disk, &'static mut Self::Token)> {
        Some((self.0.clone(), Box::leak(Box::new(HybridToken::new()))))
    }
    fn failed(&mut self) {}
    fn faults(&self) -> u32 {
        0
    }
}
type Badge = Rc<RefCell<Server<'static, Card, CoreRoles, 5, HybridBackend<'static, Disk, 5>>>>;

/// The badge with the card a computer had: `files` are on its FAT part.
fn badge(prepared: bool, files: &[(&str, &[u8])]) -> Badge {
    let d = Disk::blank(SECTORS);
    if prepared {
        crate::format_hybrid(d.clone(), 8 * 1024).unwrap();
    } else {
        crate::format(d.clone()).unwrap();
    }
    let s = Rc::new(RefCell::new(Server::new(Card(d), CoreRoles)));
    let os = os(&s, cap::FILES);
    let mut fs = Fs::connect(&os).unwrap();
    // the kernel's own put, which makes the folders; the Files role then sees each file
    for (path, data) in files {
        let mut source = |at: u64, buf: &mut [u8]| {
            let rest = &data[at as usize..];
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            Ok(n)
        };
        s.borrow_mut().put(path, data.len() as u64, &mut source).unwrap();
        assert_eq!(fs.stat(&std::format!("/sd{path}")).unwrap().size, data.len() as u64);
    }
    s
}

/// The mock kernel of a core app that holds `caps`, with `s` as its file service. The mount comes with the first request.
fn os(s: &Badge, caps: u32) -> MockOs {
    let (os, s) = (MockOs::new(), s.clone());
    let who = role(caps, caps.leading_zeros() as u8, caps);
    s.borrow_mut().probe();
    os.serve(id::FS, move |_, bytes| {
        let mut buf = [0u8; MSG_MAX];
        buf[..bytes.len()].copy_from_slice(bytes);
        let len = s.borrow_mut().serve(&who, &mut buf, bytes.len());
        Answer::from(buf[..len].to_vec())
    });
    os
}

/// The package the kernel's job finds for `app`, read by the storage job as on the badge.
fn installed_from(s: &Badge, app: &str) -> Result<Vec<u8>, isize> {
    let mut job = InstallJob::new();
    job.begin(app).unwrap();
    loop {
        let mut p = [0; JOB_PATH_MAX];
        let n = job.pkg_path(&mut p).unwrap();
        let mut got = Vec::new();
        let mut sink = |_: u32, data: &[u8]| {
            got.extend_from_slice(data);
            Ok(())
        };
        match s.borrow_mut().load(core::str::from_utf8(&p[..n]).unwrap(), &mut sink) {
            Ok(_) => return Ok(got),
            Err(e) if job.absent(e as i32) => {}
            Err(e) => return Err(e),
        }
    }
}

fn listed(s: &Badge) -> Result<Vec<(String, bool)>, Error> {
    let found = SdkSystem::connect(&os(s, APPS)).packages()?;
    assert!(!found.more);
    Ok(found.list.iter().map(|p| (p.name.as_str().into(), p.named)).collect())
}

#[test]
fn what_a_computer_puts_in_the_folder_is_listed_and_read_for_the_install() {
    let s = badge(
        true,
        &[
            ("/packages/calc.pkg", b"calc of the folder"),
            ("/packages/NOTES.PKG", b"notes"),
            ("/packages/calc (1).pkg", b"twice"),
            ("/packages/readme.txt", b"hello"),
            ("/apps/calc/app.pkg", b"calc of the console"),
            ("/apps/doom/app.pkg", b"doom"),
        ],
    );
    let mut got = listed(&s).unwrap();
    got.sort();
    let want = [("calc", true), ("calc (1).pkg", false), ("doom", true), ("notes", true)];
    assert_eq!(got, want.map(|(n, named)| (String::from(n), named)));
    assert_eq!(installed_from(&s, "calc").as_deref(), Ok(&b"calc of the folder"[..]));
    // the FAT part does not tell capitals from small letters
    assert_eq!(installed_from(&s, "notes").as_deref(), Ok(&b"notes"[..]));
    assert_eq!(installed_from(&s, "doom").as_deref(), Ok(&b"doom"[..]));
    assert_eq!(installed_from(&s, "none"), Err(err::ENOENT));
}

/// A prepared card on which nobody made the folder yet: nothing is wrong, and the console's place is still found.
#[test]
fn a_card_without_the_folder_has_what_the_console_left() {
    let s = badge(true, &[("/apps/doom/app.pkg", b"doom")]);
    assert_eq!(listed(&s), Ok(vec![("doom".into(), true)]));
    assert_eq!(installed_from(&s, "doom").as_deref(), Ok(&b"doom"[..]));
    assert_eq!(listed(&badge(true, &[])), Ok(vec![]));
}

/// The owner has a file named `packages` on the card.
#[test]
fn a_file_with_the_folders_name_hides_nothing() {
    let s = badge(true, &[("/packages", b"a list"), ("/apps/doom/app.pkg", b"doom")]);
    assert_eq!(listed(&s), Ok(vec![("doom".into(), true)]));
    assert_eq!(installed_from(&s, "doom").as_deref(), Ok(&b"doom"[..]));
}

/// 126 packages among 1,002 other files are all on the page.
#[test]
fn a_full_folder_lists_every_package() {
    let names: Vec<String> = (0..1128)
        .map(|i| if i % 9 == 0 { std::format!("/packages/p{i:04}.pkg") } else { std::format!("/packages/f{i:04}.txt") })
        .collect();
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
    assert_eq!(listed(&badge(true, &files)).unwrap().len(), 1128usize.div_ceil(9));
}

/// The three pages that say so each ask in the way their own role allows.
#[test]
fn a_card_from_the_shop_has_no_place_for_apps_and_every_page_can_tell() {
    // `Fs::space` is what the Storage page asks (coreapps/settings/src/storage.rs); EAGAIN is "still counting"
    let room = |s: &Badge| {
        let r = Fs::connect(&os(s, cap::SETTINGS_WRITE | cap::CARD_FORMAT)).unwrap().space("/sd/apps").map(|_| ());
        if r == Err(Error::AGAIN) {
            Ok(())
        } else {
            r
        }
    };
    let home = |s: &Badge| lichen_home::platform::SdkPlatform::connect(&os(s, cap::SHELL | cap::SPAWN)).status().sd;
    let apps = |s: &Badge| lichen_appmgr::SdkPlatform::connect(&os(s, APPS)).list(&mut Vec::new());
    let plain = badge(false, &[("/packages/calc.pkg", b"calc"), ("/photo.jpg", b"jpg")]);
    assert_eq!((listed(&plain), apps(&plain)), (Err(UNPREPARED), Err(UNPREPARED)));
    assert_eq!((home(&plain), room(&plain)), (Sd::Unprepared, Err(Error::NOENT)));
    let ready = badge(true, &[]);
    assert_eq!((listed(&ready), apps(&ready)), (Ok(vec![]), Ok(())));
    assert_eq!((home(&ready), room(&ready)), (Sd::Ready, Ok(())));
}
