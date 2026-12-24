//! #968: no installed app, and no two of them together, take the last file or folder slot.
extern crate std;

use super::*;
use crate::robust::disk::Disk;
use crate::server::{CardState, CoreRoles, Peer, SystemOnly};
use crate::{BlockDevice, HybridBackend, HybridToken};
use lichen_abi::manifest::cap;
use lichen_abi::msg::{decode, encode, MSG_MAX};
use lichen_abi::svc::blk::APP_MAX;
use lichen_abi::svc::fs::{Inspect, InspectState, Reply, Request};
use std::boxed::Box;
use std::vec::Vec;

/// As fs-svc has it.
const FILES: usize = 5;
const SECTORS: usize = 80 * 1024;
const NEW: u32 = open::WRITE | open::CREATE | open::TRUNC;
const FOLDER: u32 = open::READ | open::DIR;

struct Card(Disk);
impl Medium<'static> for Card {
    type Dev = Disk;
    type Token = HybridToken<Disk, FILES>;
    fn card(&self) -> CardState {
        let generation = self.0.stamp().map_or(0, |s| s.generation);
        CardState { present: true, sectors: self.0.sector_count(), write_protected: false, generation }
    }
    fn attach(&mut self) -> Option<(Disk, &'static mut Self::Token)> {
        Some((self.0.clone(), Box::leak(Box::new(HybridToken::new()))))
    }
    fn failed(&mut self) {}
    fn faults(&self) -> u32 {
        0
    }
    /// Pids 10 to 19 are one app, 20 to 29 the next.
    fn app_of(&mut self, pid: u32, out: &mut [u8; APP_MAX]) -> Result<usize, isize> {
        let id = match pid / 10 {
            1 => "one",
            2 => "two",
            3 => "six",
            9 => return Err(err::EAGAIN),
            _ => return Ok(0),
        };
        out[..3].copy_from_slice(id.as_bytes());
        Ok(3)
    }
}
type Srv<P = CoreRoles> = Server<'static, Card, P, FILES, HybridBackend<'static, Disk, FILES>>;

fn app(pid: u32) -> Peer {
    Peer { badge: pid, pid, caps: 0, system: false }
}
fn system(pid: u32, caps: u32) -> Peer {
    Peer { badge: pid, pid, caps, system: true }
}

/// The answer to `req`: the id of an OPEN, the state of an INSPECT, 0 for anything else.
fn ask<P: Policy>(s: &mut Srv<P>, who: &Peer, req: Request<'_>) -> Result<u32, isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&req, 7, &mut buf).unwrap();
    let n = s.serve(who, &mut buf, n);
    match decode::<Reply>(&buf[..n]).unwrap().1 {
        Ok(Reply::Opened { file }) => Ok(file),
        Ok(Reply::Inspected(i)) => Ok(i.state as u32),
        Ok(_) => Ok(0),
        Err(e) => Err(e as isize),
    }
}
fn open_as<P: Policy>(s: &mut Srv<P>, who: &Peer, path: &str, flags: u32) -> Result<u32, isize> {
    ask(s, who, Request::Open { path, flags })
}

/// A card with an asset and an image of app "one" and a file of the user.
fn server() -> Srv {
    let d = Disk::blank(SECTORS);
    crate::format_hybrid(d.clone(), 8 * 1024).unwrap();
    let mut s: Srv<SystemOnly> = Server::new(Card(d.clone()), SystemOnly);
    let all = system(1, 0);
    quiet(&mut s);
    for path in ["/sd/apps/one", "/sd/apps/one/assets"] {
        ask(&mut s, &all, Request::MkDir { path }).unwrap();
    }
    for path in ["/sd/apps/one/assets/a", "/sd/apps/one/app.elf", "/sd/u1"] {
        let file = open_as(&mut s, &all, path, NEW).unwrap();
        ask(&mut s, &all, Request::Write { file, data: b"abc" }).unwrap();
        ask(&mut s, &all, Request::Close { file }).unwrap();
    }
    assert!(s.sync_all());
    drop(s);
    let mut s = Server::new(Card(d), CoreRoles);
    quiet(&mut s);
    s
}

/// Mounts, and does all the work of the quiet moments: no request has to wait for it.
fn quiet<P: Policy>(s: &mut Srv<P>) {
    let _ = ask(s, &system(1, 0), Request::Stat { path: "/" }); // the first request mounts
    while s.idle() {}
}

struct GoOn;
impl crate::Watch for GoOn {
    fn go_on(&mut self, _: u16) -> bool {
        true
    }
}

/// `pids`' apps open files and folders until the server refuses; every id they got.
fn grab(s: &mut Srv, pids: &[u32]) -> Vec<(u32, u32)> {
    let mut got = Vec::new();
    for &pid in pids {
        for flags in [NEW, FOLDER] {
            // a file of its own each time: of two handles that empty one file the last to close decides what is in it
            let path = |i| if flags == NEW { std::format!("/sd/data/x{i}") } else { "/sd/data".into() };
            got.extend((0..10).map_while(|i| open_as(s, &app(pid), &path(i), flags).ok()).map(|id| (pid, id)));
            assert_eq!(open_as(s, &app(pid), &path(0), flags), Err(err::EMFILE), "{pid}");
        }
    }
    got
}

#[test]
fn an_app_has_two_files_and_two_folders_over_all_its_connections() {
    let mut s = server();
    let a = open_as(&mut s, &app(10), "/sd/data/x", NEW).unwrap();
    // its assets and a second process count too
    open_as(&mut s, &app(11), "/sd/assets/a", open::READ).unwrap();
    for (who, path, flags) in
        [(10, "/sd/data/y", NEW), (11, "/sd/assets/a", open::READ), (12, "/sd/data/x", open::READ)]
    {
        assert_eq!(open_as(&mut s, &app(who), path, flags), Err(err::EMFILE), "{who} {path}");
    }
    // folders are counted apart from files, and in the same way
    open_as(&mut s, &app(10), "/sd/data", FOLDER).unwrap();
    open_as(&mut s, &app(11), "/sd/assets", FOLDER).unwrap();
    assert_eq!(open_as(&mut s, &app(12), "/sd/data", FOLDER), Err(err::EMFILE));
    // a close gives the place back, and so does the end of a connection
    ask(&mut s, &app(10), Request::Close { file: a }).unwrap();
    open_as(&mut s, &app(12), "/sd/data/x", open::READ).unwrap();
    s.closed(11);
    open_as(&mut s, &app(12), "/sd/assets/a", open::READ).unwrap();
    open_as(&mut s, &app(12), "/sd/assets", FOLDER).unwrap();
}

#[test]
fn greedy_apps_leave_the_next_app_the_system_and_the_kernel_their_share() {
    let mut s = server();
    assert_eq!(grab(&mut s, &[10]).len(), 2 * APP_OPEN);
    assert_eq!(grab(&mut s, &[20]).len(), 2, "one of each for the next app");
    assert_eq!(grab(&mut s, &[30]).len(), 0, "the last is not for apps");
    // the Files app shows a file, Home lists the apps
    let files = system(2, cap::FILES);
    open_as(&mut s, &files, "/sd/u1", open::READ).unwrap();
    let home = system(3, cap::SPAWN);
    let dir = open_as(&mut s, &home, "/sd/apps", FOLDER).unwrap();
    ask(&mut s, &home, Request::ReadDir { dir }).unwrap();
    // the last file is the kernel's: an app launch reads its image while all of them hold theirs
    assert_eq!(open_as(&mut s, &files, "/sd/u1", open::READ), Err(err::EMFILE));
    let mut image = Vec::new();
    s.load("/apps/one/app.elf", &mut |_, b| {
        image.extend_from_slice(b);
        Ok(())
    })
    .unwrap();
    assert_eq!(image, b"abc");
}

#[test]
fn apps_with_all_their_slots_do_not_hold_up_the_card_check() {
    let mut s = server();
    let got = grab(&mut s, &[10, 20]);
    let (pid, file) = got[0];
    ask(&mut s, &app(pid), Request::Write { file, data: b"kept" }).unwrap();
    let files = system(2, cap::FILES);
    assert_eq!(ask(&mut s, &files, Request::Inspect { act: Inspect::Start }), Ok(InspectState::Running as u32));
    assert!(s.start_inspection().is_some());
    let r = s.run_inspection(&mut std::vec![0; 128 * 1024], &mut GoOn);
    assert_eq!(r.verdict, crate::Verdict::Clean, "{r:?}");
    // their ids are void, what they had written is on the card
    for (pid, file) in got {
        assert_eq!(ask(&mut s, &app(pid), Request::Close { file }), Err(err::EBADF));
    }
    let mut data = Vec::new();
    s.load("/data/one/x0", &mut |_, b| {
        data.extend_from_slice(b);
        Ok(())
    })
    .unwrap();
    assert_eq!(data, b"kept");
}

#[test]
fn a_close_that_fails_still_gives_the_app_s_other_files_back() {
    let mut s = server();
    let file = open_as(&mut s, &app(10), "/sd/data/x", NEW).unwrap();
    ask(&mut s, &app(10), Request::Write { file, data: b"abc" }).unwrap();
    open_as(&mut s, &app(10), "/sd/assets/a", open::READ).unwrap();
    // from here on nothing can be written: the data file, revoked first, does not close
    let disk = s.medium().0.clone();
    disk.cut_after(disk.writes());
    assert!(!s.closed(10));
    // every slot is free again: four for the system, and the kernel's
    for _ in 0..FILES - JOBS_KEEP {
        open_as(&mut s, &system(2, cap::FILES), "/sd/u1", open::READ).unwrap();
    }
    s.load("/u1", &mut |_, _| Ok(())).unwrap();
}

/// #968: a long copy after a write in the middle is EINPROGRESS part by part; another app is served in between, and an app
/// that ends in the middle of one leaves no slot taken.
#[test]
fn a_long_copy_gives_another_app_its_turn() {
    let mut s = server();
    let (one, two) = (app(10), app(20));
    let long = open_as(&mut s, &one, "/sd/data/long", NEW).unwrap();
    for _ in 0..1200 {
        ask(&mut s, &one, Request::Write { file: long, data: &[1; 200] }).unwrap();
    }
    ask(&mut s, &one, Request::Close { file: long }).unwrap();
    let mut parts = Vec::new();
    for ends in [Request::Sync, Request::Close { file: 0 }] {
        let long = open_as(&mut s, &one, "/sd/data/long", open::READ | open::WRITE).unwrap();
        ask(&mut s, &one, Request::Write { file: long, data: b"x" }).unwrap();
        let ends = if ends == Request::Sync { ends } else { Request::Close { file: long } };
        let mut n = 0;
        while let Err(e) = ask(&mut s, &one, ends) {
            assert_eq!(e, err::EINPROGRESS);
            n += 1;
            let mine = open_as(&mut s, &two, "/sd/data/mine", NEW).unwrap();
            ask(&mut s, &two, Request::Write { file: mine, data: b"abc" }).unwrap();
            assert_eq!(ask(&mut s, &two, Request::Sync), Ok(0), "its own is done, whatever the other left");
            ask(&mut s, &two, Request::Close { file: mine }).unwrap();
        }
        parts.push(n);
        if ends == Request::Sync {
            ask(&mut s, &one, Request::Close { file: long }).unwrap();
        }
    }
    assert_eq!(parts, [3, 3], "240,000 bytes: three parts and the rest");
    for _ in 0..FILES {
        let long = open_as(&mut s, &one, "/sd/data/long", open::READ | open::WRITE).unwrap();
        ask(&mut s, &one, Request::Write { file: long, data: b"x" }).unwrap();
        assert_eq!(ask(&mut s, &one, Request::Close { file: long }), Err(err::EINPROGRESS));
        assert!(!s.closed(one.badge), "its last write did not reach the card, and that is said");
    }
    open_as(&mut s, &one, "/sd/data/long", open::READ).unwrap();
}
