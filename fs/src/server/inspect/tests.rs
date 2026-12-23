//! #960: who may ask for the check, what everybody gets while it runs, and that every other end keeps the mark.
extern crate std;

use super::*;
use crate::robust::disk::Disk;
use crate::server::{CardLayout, CardState, CoreRoles, SystemOnly, VolumeState};
use crate::{HybridBackend, HybridToken};
use lichen_abi::manifest::cap;
use lichen_abi::msg::encode;
use lichen_abi::svc::fs::{open, Volume};
use std::boxed::Box;
use std::vec;
use std::vec::Vec;

/// 40 MiB: a smaller bulk volume becomes FAT12, which has no mark.
const SECTORS: usize = 80 * 1024;
const LAY: CardLayout = CardLayout { sys_sectors: 8 * 1024, min_sectors: SECTORS as u64 };

struct Card {
    disk: Disk,
    present: bool,
    /// Another card is put in at the `attach` after this many.
    swap_after: Option<usize>,
}
impl Medium<'static> for Card {
    type Dev = Disk;
    type Token = HybridToken<Disk, 4>;
    fn card(&self) -> CardState {
        let generation = self.disk.stamp().map_or(0, |s| s.generation);
        let write_protected = !self.disk.writable();
        CardState { present: self.present, sectors: self.disk.sector_count(), write_protected, generation }
    }
    fn attach(&mut self) -> Option<(Disk, &'static mut Self::Token)> {
        match self.swap_after.as_mut() {
            Some(0) => self.disk.swap(),
            Some(n) => *n -= 1,
            None => {}
        }
        Some((self.disk.clone(), Box::leak(Box::new(HybridToken::new()))))
    }
    fn failed(&mut self) {}
    fn faults(&self) -> u32 {
        0
    }
}

type Srv<P = CoreRoles> = Server<'static, Card, P, 4, HybridBackend<'static, Disk, 4>>;

fn server<P: Policy>(disk: &Disk, policy: P) -> Srv<P> {
    Server::new(Card { disk: disk.clone(), present: true, swap_after: None }, policy)
}

fn peer(badge: u32, caps: u32) -> Peer {
    Peer { badge, pid: badge, caps, system: true }
}
const FILES: Peer = Peer { badge: 1, pid: 1, caps: cap::FILES, system: true };

/// The answer: an errno, or what INSPECT says (None for any other op).
type Got = Result<Option<Inspection>, isize>;

fn got(buf: &[u8]) -> Got {
    match decode::<Reply>(buf).unwrap().1 {
        Ok(Reply::Inspected(i)) => Ok(Some(i)),
        Ok(_) => Ok(None),
        Err(e) => Err(e as isize),
    }
}

fn ask<P: Policy>(s: &mut Srv<P>, who: &Peer, req: Request<'_>) -> Got {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&req, 7, &mut buf).unwrap();
    let n = s.serve(who, &mut buf, n);
    got(&buf[..n])
}

fn inspect(s: &mut Srv, act: Inspect) -> Result<Inspection, isize> {
    ask(s, &FILES, Request::Inspect { act }).map(|i| i.unwrap())
}

/// The same, asked of a check that runs.
fn during(c: &mut Checking, who: &Peer, req: Request<'_>, permille: u16) -> Got {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&req, 7, &mut buf).unwrap();
    let n = c.serve(who, &mut buf, n, permille);
    got(&buf[..n])
}

/// A card whose power went after a file was written on the bulk volume.
fn left_open() -> Disk {
    let d = Disk::blank(SECTORS);
    let mut s = server(&d, SystemOnly);
    s.provision(VolumeState::Blank, &LAY).unwrap();
    for (path, req) in [("dir", Request::MkDir { path: "/sd/music" }), ("sync", Request::Sync)] {
        ask(&mut s, &FILES, req).expect(path);
    }
    ask(&mut s, &FILES, Request::Open { path: "/sd/a.txt", flags: open::WRITE | open::CREATE | open::TRUNC }).unwrap();
    d.fork()
}

/// What a badge that starts with the card says about the mark.
fn marked(d: &Disk) -> bool {
    inspect(&mut server(&d.fork(), CoreRoles), Inspect::Status).unwrap().unclosed
}

struct Look<F>(F);
impl<F: FnMut(u16) -> bool> Watch for Look<F> {
    fn go_on(&mut self, permille: u16) -> bool {
        (self.0)(permille)
    }
}

fn start(s: &mut Srv) -> Checking {
    let i = inspect(s, Inspect::Start).unwrap();
    assert_eq!((i.state, i.unclosed), (InspectState::Running, true));
    s.start_inspection().unwrap()
}

#[test]
fn only_the_files_role_may_ask() {
    let d = left_open();
    let mut s = server(&d, CoreRoles);
    let app = Peer { system: false, caps: u32::MAX, ..peer(2, 0) };
    // an app from the card that claims every right, a system peer with none, and every other right alone and together
    let others = (0..32).map(|bit| 1 << bit).filter(|c| *c != cap::FILES).chain([0, !cap::FILES]);
    for who in [app, Peer { caps: cap::FILES, ..app }].into_iter().chain(others.map(|caps| peer(3, caps))) {
        for act in [Inspect::Status, Inspect::Start, Inspect::Stop] {
            assert_eq!(ask(&mut s, &who, Request::Inspect { act }), Err(err::EACCES), "{who:?}");
        }
        // the role that prepares cards may look and erase (#836); it may still not run this check
        if who.system && who.caps & cap::CARD_FORMAT != 0 {
            continue;
        }
        for req in [Request::Check { deep: false }, Request::Provision { expect: Volume::Ok, generation: 1 }] {
            assert_eq!(ask(&mut s, &who, req), Err(err::EACCES), "{who:?} {req:?}");
        }
    }
    assert!(s.start_inspection().is_none());
    // and it gives that role nothing else of the maintenance
    assert!(inspect(&mut s, Inspect::Status).is_ok());
    assert_eq!(ask(&mut s, &FILES, Request::Check { deep: false }), Err(err::EACCES));
    assert_eq!(ask(&mut s, &FILES, Request::Provision { expect: Volume::Ok, generation: 1 }), Err(err::EACCES));
}

#[test]
fn one_check_at_a_time_and_only_its_own_connection_has_a_say() {
    let d = left_open();
    let mut s = server(&d, CoreRoles);
    let (second, start) = (peer(9, cap::FILES), Request::Inspect { act: Inspect::Start });
    // between the order and the check
    inspect(&mut s, Inspect::Start).unwrap();
    assert_eq!(ask(&mut s, &FILES, start), Err(err::EBUSY));
    for act in [Inspect::Start, Inspect::Status, Inspect::Stop] {
        assert_eq!(ask(&mut s, &second, Request::Inspect { act }), Err(err::EBUSY), "{act:?}");
    }
    let mut c = s.start_inspection().unwrap();
    // and while it runs
    assert_eq!(during(&mut c, &FILES, start, 5), Err(err::EBUSY));
    for act in [Inspect::Start, Inspect::Status, Inspect::Stop] {
        assert_eq!(during(&mut c, &second, Request::Inspect { act }, 5), Err(err::EBUSY), "{act:?}");
    }
    assert!(!c.stopped());
    // an order that is taken back before it began is no check
    inspect(&mut s, Inspect::Start).unwrap();
    assert_eq!(inspect(&mut s, Inspect::Stop).unwrap().state, InspectState::None);
    assert!(s.start_inspection().is_none());
}

#[test]
fn everybody_else_gets_ebusy_and_the_check_goes_on_to_a_closed_card() {
    let d = left_open();
    let mut s = server(&d, CoreRoles);
    let other = peer(2, cap::UPDATE);
    ask(&mut s, &other, Request::Stat { path: "/sd/apps" }).unwrap();
    let mut c = start(&mut s);
    let mut seen = Vec::new();
    let mut watch = Look(|permille| {
        for req in [Request::Card, Request::Stat { path: "/sd/apps" }, Request::Sync] {
            assert_eq!(during(&mut c, &other, req, permille), Err(err::EBUSY), "{req:?}");
            assert_eq!(during(&mut c, &FILES, req, permille), Err(err::EBUSY), "{req:?}");
        }
        // another connection neither watches nor stops it, whatever its role
        let stop = Request::Inspect { act: Inspect::Stop };
        assert_eq!(during(&mut c, &peer(9, cap::FILES), stop, permille), Err(err::EBUSY));
        c.closed(2);
        let i = during(&mut c, &FILES, Request::Inspect { act: Inspect::Status }, permille).unwrap().unwrap();
        assert_eq!((i.state, i.unclosed), (InspectState::Running, true));
        seen.push(i.permille);
        !c.stopped()
    });
    assert_eq!(s.run_inspection(&mut vec![0; 4096], &mut watch).verdict, Verdict::Clean);
    assert!(seen.len() > 3 && seen.is_sorted() && seen.last() > seen.first(), "{seen:?}");
    let i = inspect(&mut s, Inspect::Status).unwrap();
    assert_eq!((i.state, i.unclosed, i.findings), (InspectState::Clean, false, 0));
    assert!(!marked(&d));
    // the volume serves again, the connections from before included
    ask(&mut s, &other, Request::Stat { path: "/sd/apps" }).unwrap();
    ask(&mut s, &FILES, Request::Stat { path: "/sd/a.txt" }).unwrap();
}

#[test]
fn a_stop_the_end_of_the_asking_app_and_a_power_off_all_keep_the_mark() {
    type End = fn(&mut Checking);
    let ends: [(&str, End); 3] = [
        ("stop", |c| {
            let i = during(c, &FILES, Request::Inspect { act: Inspect::Stop }, 5).unwrap().unwrap();
            assert_eq!(i.state, InspectState::Running, "until it has stopped");
        }),
        ("closed", |c| c.closed(FILES.badge)),
        ("power-off", Checking::stop),
    ];
    for (what, end) in ends {
        let d = left_open();
        let mut s = server(&d, CoreRoles);
        let mut c = start(&mut s);
        let mut watch = Look(|_| {
            end(&mut c);
            !c.stopped()
        });
        assert_eq!(s.run_inspection(&mut vec![0; 4096], &mut watch).verdict, Verdict::Stopped, "{what}");
        assert_eq!(d.writes(), 0, "{what}");
        let i = inspect(&mut s, Inspect::Status).unwrap();
        assert_eq!((i.state, i.unclosed), (InspectState::Stopped, true), "{what}");
    }
}

#[test]
fn a_file_or_folder_a_system_app_has_open_refuses_the_start() {
    let d = left_open();
    for flags in [open::READ, open::DIR] {
        let mut s = server(&d, CoreRoles);
        let path = if flags == open::DIR { "/sd/music" } else { "/sd/a.txt" };
        ask(&mut s, &peer(2, cap::FILES), Request::Open { path, flags }).unwrap();
        assert_eq!(inspect(&mut s, Inspect::Start), Err(err::EBUSY), "{path}");
        assert!(s.start_inspection().is_none());
        // its owner ends: now it goes
        s.closed(2);
        assert!(inspect(&mut s, Inspect::Start).is_ok() && s.start_inspection().is_some());
        assert!(s.start_inspection().is_none(), "one order, one check");
    }
}

#[test]
fn a_card_that_changed_and_no_memory_are_failed_checks_without_a_write() {
    // between the order and the check, and during it
    for early in [true, false] {
        let d = left_open();
        let mut s = server(&d, CoreRoles);
        start(&mut s);
        if early {
            d.swap();
        }
        let swap = d.clone();
        let mut watch = Look(|_| {
            swap.swap();
            true
        });
        let r = s.run_inspection(&mut vec![0; 4096], &mut watch);
        assert_eq!((r.verdict, d.writes(), marked(&d)), (Verdict::Failed, 0, true), "early {early}");
        // the card that is in now was not the one that was looked at
        assert_eq!(inspect(&mut s, Inspect::Status).unwrap().state, InspectState::None);
    }
    let d = left_open();
    let mut s = server(&d, CoreRoles);
    start(&mut s);
    assert_eq!(s.run_inspection(&mut [], &mut Look(|_| true)).verdict, Verdict::Failed);
    assert_eq!((d.writes(), marked(&d)), (0, true));
    ask(&mut s, &FILES, Request::Stat { path: "/sd/a.txt" }).unwrap();
}

#[test]
fn a_card_put_in_between_the_check_and_the_remount_gets_no_result_of_the_other() {
    let d = left_open();
    let mut s = server(&d, CoreRoles);
    start(&mut s);
    s.medium().swap_after = Some(1); // the check attaches, then the remount
    assert_eq!(s.run_inspection(&mut vec![0; 4096], &mut Look(|_| true)).verdict, Verdict::Clean);
    s.medium().swap_after = None;
    let i = inspect(&mut s, Inspect::Status).unwrap();
    assert_eq!((i.state, i.findings), (InspectState::None, 0));
}

#[test]
fn a_file_that_does_not_close_is_told() {
    let d = left_open();
    let mut s = server(&d, SystemOnly);
    // one client with bytes that wait for the close, and one without a file
    let mut buf = [0u8; MSG_MAX];
    let req = Request::Open { path: "/sd/b.txt", flags: open::WRITE | open::CREATE | open::TRUNC };
    let n = encode(&req, 7, &mut buf).unwrap();
    let n = s.serve(&peer(2, 0), &mut buf, n);
    let Ok(Reply::Opened { file }) = decode::<Reply>(&buf[..n]).unwrap().1 else { panic!("not opened") };
    ask(&mut s, &peer(2, 0), Request::Write { file, data: b"abc" }).unwrap();
    ask(&mut s, &peer(3, 0), Request::Stat { path: "/sd/b.txt" }).unwrap();
    d.cut_after(d.writes());
    assert_eq!(s.lost(), 1);
    assert_eq!(s.lost(), 0, "told once");
}

#[test]
fn a_volume_that_does_not_flush_first_is_not_judged() {
    let d = left_open();
    let mut s = server(&d, CoreRoles);
    start(&mut s);
    assert_eq!(s.run_inspection(&mut vec![0; 4096], &mut Look(|_| true)).verdict, Verdict::Clean);
    // closed until now: the removal marks it, and the unmount before the check has to take that off again
    ask(&mut s, &FILES, Request::Remove { path: "/sd/a.txt" }).unwrap();
    assert!(marked(&d));
    inspect(&mut s, Inspect::Start).unwrap();
    s.start_inspection().unwrap();
    d.cut_after(d.writes());
    assert_eq!(s.run_inspection(&mut vec![0; 4096], &mut Look(|_| panic!("judged"))).verdict, Verdict::Failed);
    assert!(marked(&d));
}

#[test]
fn a_protected_card_is_checked_and_keeps_its_mark_and_a_missing_one_is_enodev() {
    let d = left_open();
    d.protect();
    let mut s = server(&d, CoreRoles);
    start(&mut s);
    assert_eq!(s.run_inspection(&mut vec![0; 4096], &mut Look(|_| true)).verdict, Verdict::Kept);
    assert!(inspect(&mut s, Inspect::Status).unwrap().unclosed);
    s.medium().present = false;
    assert_eq!(inspect(&mut s, Inspect::Start), Err(err::ENODEV));
    let blank = Disk::blank(SECTORS);
    assert_eq!(inspect(&mut server(&blank, CoreRoles), Inspect::Start).err(), Some(err::EIO));
}

#[test]
fn a_malformed_request_during_the_check_is_answered_as_ever() {
    let mut c = Checking { owner: 1, unclosed: false, stop: false };
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&Request::Card, 7, &mut buf).unwrap();
    buf[4] = 99;
    let n = c.serve(&FILES, &mut buf, n, 0);
    assert_eq!(got(&buf[..n]), Err(err::ENOTSUP));
    assert!(!c.stopped());
}
