//! #836: provisioning is explicit and named, a mount still never writes, and a put never leaves a half file.
extern crate std;

use super::*;
use crate::robust::disk::Disk;
use crate::server::{Medium, SystemOnly};
use crate::{BlockDevice, HybridBackend, HybridToken, SECTOR};
use lichen_abi::msg::{decode, encode, MSG_MAX};
use std::boxed::Box;
use std::vec::Vec;

/// 16 MiB: a 4 MiB system partition, the rest FAT.
const SECTORS: usize = 32 * 1024;
const LAY: CardLayout = CardLayout { sys_sectors: 8 * 1024, min_sectors: SECTORS as u64 };

struct Card {
    disk: Disk,
    state: CardState,
    /// Something else uses the card: the kernel refuses the claim.
    in_use: bool,
    /// The answer to the claim is lost, and so is this many of the give-backs.
    lost: Option<usize>,
    /// The claims asked for, and how many writes the disk had seen at each.
    claims: Vec<(bool, usize)>,
}
impl Medium<'static> for Card {
    type Dev = Disk;
    type Token = HybridToken<Disk, 4>;
    fn card(&self) -> CardState {
        self.state
    }
    fn attach(&mut self) -> Option<(Disk, &'static mut Self::Token)> {
        Some((self.disk.clone(), Box::leak(Box::new(HybridToken::new()))))
    }
    fn failed(&mut self) {}
    fn erase_claim(&mut self, on: bool) -> Result<(), isize> {
        self.claims.push((on, self.disk.writes()));
        if on && self.in_use {
            return Err(err::EBUSY);
        }
        match &mut self.lost {
            Some(_) if on => Err(err::ETIMEDOUT),
            Some(n) if *n > 0 => {
                *n -= 1;
                Err(err::ETIMEDOUT)
            }
            _ => Ok(()),
        }
    }
    fn faults(&self) -> u32 {
        0
    }
}

type Srv = Server<'static, Card, SystemOnly, 4, HybridBackend<'static, Disk, 4>>;

fn server(disk: Disk) -> Srv {
    let state = CardState { present: true, sectors: disk.sector_count(), write_protected: false, generation: 1 };
    Server::new(Card { disk, state, in_use: false, lost: None, claims: Vec::new() }, SystemOnly)
}

fn foreign() -> Disk {
    let d = Disk::blank(SECTORS);
    d.poke(0, |s| s.fill(0xA7));
    d.poke(4096 * SECTOR, |s| s.fill(0x3C));
    d.fork()
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

fn source(bytes: &[u8]) -> impl FnMut(u64, &mut [u8]) -> Result<usize, isize> + '_ {
    |at, out| {
        let at = at as usize;
        let n = out.len().min(bytes.len().saturating_sub(at));
        out[..n].copy_from_slice(&bytes[at..at + n]);
        Ok(n)
    }
}

#[test]
fn crc_is_the_ieee_one() {
    assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(crc32(0, b"1234"), b"56789"), 0xCBF4_3926, "in pieces");
}

#[test]
fn only_the_named_state_is_formatted() {
    let d = foreign();
    let before = d.image();
    let mut s = server(d.clone());
    assert_eq!(s.probe(), VolumeState::Foreign);
    for wrong in [VolumeState::Blank, VolumeState::Corrupt, VolumeState::Ok, VolumeState::Failed] {
        assert_eq!(s.provision(wrong, &LAY), Err(err::EBUSY), "{wrong:?}");
    }
    assert_eq!((d.writes(), d.image() == before), (0, true), "a refusal writes nothing");
    assert_eq!(s.provision(VolumeState::Foreign, &LAY), Ok(()));
    assert_eq!(s.volume_state(), VolumeState::Ok);
    let (state, report) = s.check(true).unwrap();
    let report = report.unwrap();
    assert_eq!((state, report.errors), (VolumeState::Ok, 0));
    assert_eq!(report.dirs, 3, "/sys, /apps, /data");
}

#[test]
fn a_small_a_protected_or_an_absent_card_is_refused_untouched() {
    let d = Disk::blank(SECTORS / 2);
    assert_eq!(server(d.clone()).provision(VolumeState::Blank, &LAY), Err(err::ENOSPC));
    let mut s = server(Disk::blank(SECTORS));
    s.medium().state.write_protected = true;
    assert_eq!(s.provision(VolumeState::Blank, &LAY), Err(err::EROFS));
    s.medium().state = CardState::default();
    assert_eq!(s.provision(VolumeState::Blank, &LAY), Err(err::ENODEV));
    assert_eq!((d.writes(), s.medium().disk.writes()), (0, 0));
}

#[test]
fn a_cut_format_leaves_no_volume_or_the_finished_volumes_never_a_half_one() {
    // an old FAT volume over the whole card, then a format cut after each of its writes
    let old = Disk::blank(SECTORS);
    crate::format(old.clone()).unwrap();
    let (mut blank, mut finished, mut cut) = (0, 0, 1);
    loop {
        let d = old.fork();
        d.cut_after(cut);
        let done = server(d.clone()).provision(VolumeState::Ok, &LAY).is_ok();
        let mut after = server(d.fork());
        match after.probe() {
            // `Foreign` while the old volume's tables are still in the first 64 KiB
            VolumeState::Blank | VolumeState::Foreign => blank += 1,
            // the table is written last: with it both volumes are whole
            VolumeState::Ok => {
                finished += 1;
                assert_eq!(after.check(true).unwrap().1.unwrap().errors, 0, "cut {cut}");
            }
            other => panic!("cut {cut}: {other:?}"),
        }
        if done {
            break;
        }
        cut += 1;
        assert!(cut < 2000, "the format never completes");
    }
    assert!(blank > 0 && finished > 0, "{blank} {finished}");
}

#[test]
fn put_lands_whole_on_both_volumes_and_survives_a_remount() {
    let d = Disk::blank(SECTORS);
    let mut s = server(d.clone());
    s.provision(VolumeState::Blank, &LAY).unwrap();
    for path in ["/apps/hello/app.elf", "/bulk/x/blob.bin"] {
        let (one, two) = (data(5000, 1), data(700, 9));
        let got = s.put(path, 5000, &mut source(&one)).unwrap();
        assert_eq!(got, FileSum { len: 5000, crc: crc32(0, &one) }, "{path}");
        // over the old file
        s.put(path, 700, &mut source(&two)).unwrap();
        assert_eq!(server(d.fork()).sum(path), Ok(FileSum { len: 700, crc: crc32(0, &two) }), "{path}");
    }
}

#[test]
fn a_source_that_fails_keeps_the_old_file_and_no_part_file() {
    let d = Disk::blank(SECTORS);
    let mut s = server(d);
    s.provision(VolumeState::Blank, &LAY).unwrap();
    let old = data(900, 3);
    s.put("/data/x/f", 900, &mut source(&old)).unwrap();
    let short = data(100, 4);
    assert_eq!(s.put("/data/x/f", 900, &mut source(&short)), Err(err::EIO));
    assert_eq!(s.sum("/data/x/f"), Ok(FileSum { len: 900, crc: crc32(0, &old) }));
    assert_eq!(s.sum("/data/x/f.new"), Err(err::ENOENT));
    assert_eq!(s.put("relative", 1, &mut source(&short)), Err(err::EINVAL));
}

#[test]
fn a_power_cut_during_a_put_leaves_the_old_or_the_new_file_on_littlefs() {
    let d = Disk::blank(SECTORS);
    let mut s = server(d.clone());
    s.provision(VolumeState::Blank, &LAY).unwrap();
    let (old, new) = (data(6000, 5), data(9000, 7));
    s.put("/apps/a/app.elf", 6000, &mut source(&old)).unwrap();
    let base = d.fork();
    let mut cut = 0;
    loop {
        let d = base.fork();
        d.cut_after(cut);
        let done = server(d.clone()).put("/apps/a/app.elf", 9000, &mut source(&new)).is_ok();
        let got = server(d.fork()).sum("/apps/a/app.elf").expect("a file is there");
        let is = |b: &[u8]| got == FileSum { len: b.len() as u64, crc: crc32(0, b) };
        assert!(is(&old) || is(&new), "cut {cut}: {got:?}");
        if done {
            assert!(is(&new), "cut {cut}: reported done");
            break;
        }
        cut += 1;
        assert!(cut < 400, "the put never completes");
    }
}

/// An app is far from done with a long file: an install or a removal neither copies the rest of it nor publishes the half.
#[test]
fn a_job_leaves_the_unfinished_file_of_an_app_alone() {
    let d = Disk::blank(SECTORS);
    let mut s = server(d.clone());
    s.provision(VolumeState::Blank, &LAY).unwrap();
    let (long, small) = (data(1 << 20, 1), data(5000, 2));
    s.put("/data/app/long", 1 << 20, &mut source(&long)).unwrap();
    s.put("/data/app/gone", 5000, &mut source(&small)).unwrap();
    let v = s.vol.as_mut().unwrap();
    let cap = v.grant("/data/app", Rights::READ_WRITE).unwrap();
    let h = v.open(&cap, "/data/app/long", OpenMode::Update).unwrap();
    v.write(&cap, h, b"half of a change").unwrap();
    let writes = d.writes();
    s.put("/apps/hello/app.elf", 5000, &mut source(&small)).unwrap();
    s.append("/apps/hello/more", 5000, &mut source(&small)).unwrap();
    s.remove_path("/data/app/gone").unwrap();
    assert!(d.writes() - writes < 200, "{} sectors for three small files", d.writes() - writes);
    // and what the jobs did is on the card
    let mut after = server(d.fork());
    let whole = |b: &[u8]| Ok(FileSum { len: b.len() as u64, crc: crc32(0, b) });
    assert_eq!(after.sum("/data/app/long"), whole(&long));
    assert_eq!(after.sum("/apps/hello/app.elf"), whole(&small));
    assert_eq!(after.sum("/apps/hello/more"), whole(&small));
    assert_eq!(after.sum("/data/app/gone"), Err(err::ENOENT));
}

fn ask(s: &mut Srv, system: bool, req: Request<'_>) -> (isize, Option<Volume>) {
    let peer = Peer { badge: 1, pid: 1, caps: u32::MAX, system };
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&req, 7, &mut buf).unwrap();
    let n = s.serve(&peer, &mut buf, n);
    match decode::<Reply>(&buf[..n]).unwrap() {
        (_, Ok(Reply::Checked(c))) => (0, Some(c.state)),
        (_, Ok(_)) => (0, None),
        (_, Err(e)) => (e as isize, None),
    }
}

#[test]
fn only_a_system_peer_provisions_or_checks_over_the_protocol() {
    let d = foreign();
    let mut s = server(d.clone());
    let wipe = Request::Provision { expect: Volume::Foreign, generation: 1 };
    assert_eq!(ask(&mut s, false, wipe).0, err::EACCES);
    assert_eq!(ask(&mut s, false, Request::Check { deep: false }).0, err::EACCES);
    assert_eq!(d.writes(), 0);
    assert_eq!(ask(&mut s, true, Request::Check { deep: false }), (0, Some(Volume::Foreign)));
    // the card is under the owner's layout floor: the wire path uses CARD_LAYOUT, never a caller's sizes
    assert_eq!(ask(&mut s, true, wipe).0, err::ENOSPC);
    assert_eq!(d.writes(), 0);
}

/// The badge's policy (`CoreRoles`) and who asks: the Storage page of Settings is the one role that prepares a card.
mod settings_page {
    use super::*;
    use crate::server::CoreRoles;
    use lichen_abi::manifest::{cap, effective_caps, Origin};
    use lichen_abi::svc::fs::open;

    type Badge = Server<'static, Card, CoreRoles, 4, HybridBackend<'static, Disk, 4>>;

    /// What Settings' manifest gives it on the card: nothing but this.
    const SETTINGS: Peer = Peer { badge: 1, pid: 1, caps: cap::SETTINGS_WRITE | cap::CARD_FORMAT, system: true };

    fn badge(disk: Disk) -> Badge {
        let state = CardState { present: true, sectors: disk.sector_count(), write_protected: false, generation: 1 };
        Server::new(Card { disk, state, in_use: false, lost: None, claims: Vec::new() }, CoreRoles)
    }

    fn ask(s: &mut Badge, peer: Peer, req: Request<'_>) -> Result<Option<Volume>, isize> {
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&req, 7, &mut buf).unwrap();
        let n = s.serve(&peer, &mut buf, n);
        match decode::<Reply>(&buf[..n]).unwrap().1 {
            Ok(Reply::Checked(c)) => Ok(Some(c.state)),
            Ok(_) => Ok(None),
            Err(e) => Err(e as isize),
        }
    }

    const WIPE: Request<'static> = Request::Provision { expect: Volume::Foreign, generation: 1 };

    #[test]
    fn a_card_app_never_prepares_a_card_whatever_it_asks_for() {
        assert_eq!(effective_caps(cap::ALL, Origin::Sd) & cap::CARD_FORMAT, 0);
        let d = foreign();
        let mut s = badge(d.clone());
        // even a kernel that handed an app every bit: without the system flag it is nobody here
        let app = Peer { badge: 2, pid: 2, caps: u32::MAX, system: false };
        for req in [WIPE, Request::Check { deep: false }] {
            assert_eq!(ask(&mut s, app, req), Err(err::EACCES));
        }
        assert_eq!(d.writes(), 0);
    }

    #[test]
    fn no_other_core_app_prepares_a_card() {
        let d = foreign();
        let mut s = badge(d.clone());
        for (n, caps) in [cap::FILES, cap::UPDATE, cap::SPAWN, cap::SHELL, cap::SETTINGS_WRITE].into_iter().enumerate()
        {
            let who = Peer { badge: 3 + n as u32, pid: 3, caps, system: true };
            assert_eq!(ask(&mut s, who, WIPE), Err(err::EACCES), "{caps:#x}");
        }
        assert_eq!(d.writes(), 0);
    }

    #[test]
    fn a_mount_that_failed_never_formats_the_card() {
        let d = foreign();
        let before = d.image();
        let mut s = badge(d.clone());
        assert_eq!(ask(&mut s, SETTINGS, Request::StatFs { path: "/sd" }), Err(err::EIO));
        assert_eq!(ask(&mut s, SETTINGS, Request::Check { deep: false }), Ok(Some(Volume::Foreign)));
        assert_eq!((d.writes(), d.image() == before), (0, true));
    }

    #[test]
    fn the_role_asks_about_the_room_and_opens_no_path() {
        let d = Disk::blank(SECTORS);
        let mut s = badge(d.clone());
        s.provision(VolumeState::Blank, &LAY).unwrap();
        for req in [
            Request::Open { path: "/sd", flags: open::DIR },
            Request::Open { path: "/sd/apps/a/app.rec", flags: open::READ },
            Request::Stat { path: "/sd/data" },
            Request::Remove { path: "/sd/a" },
            Request::Rename { from: "/sd/a", to: "/sd/b" },
            Request::MkDir { path: "/sd/a" },
            Request::Sync,
        ] {
            assert_eq!(ask(&mut s, SETTINGS, req), Err(err::EACCES), "{req:?}");
        }
        // the count comes from an idle step: EAGAIN until then, never a refusal
        while s.idle() {}
        assert_eq!(ask(&mut s, SETTINGS, Request::StatFs { path: "/sd" }), Ok(None));
    }

    /// The kernel holds the card for an install: refused before the first write; else claimed first and given back.
    #[test]
    fn the_card_is_asked_for_before_the_first_write() {
        let d = foreign();
        let mut s = badge(d.clone());
        s.medium().in_use = true;
        assert_eq!(s.provision_seen(VolumeState::Foreign, 1, &LAY), Err(err::EBUSY));
        assert_eq!((d.writes(), s.medium().claims.clone()), (0, std::vec![(true, 0)]));
        s.medium().in_use = false;
        s.medium().claims.clear();
        assert_eq!(s.provision_seen(VolumeState::Foreign, 1, &LAY), Ok(()));
        let claims = s.medium().claims.clone();
        assert_eq!((claims[0], claims[1].0, claims.len()), ((true, 0), false, 2));
        assert!(claims[1].1 > 0, "given back after the format");
    }

    #[test]
    fn a_claim_whose_answer_is_lost_is_given_back() {
        let d = foreign();
        let mut s = badge(d.clone());
        // the first give-back is lost too: it is said again
        s.medium().lost = Some(1);
        assert_eq!(s.provision_seen(VolumeState::Foreign, 1, &LAY), Err(err::ETIMEDOUT));
        let asked: Vec<bool> = s.medium().claims.iter().map(|c| c.0).collect();
        assert_eq!((asked, d.writes()), (std::vec![true, false, false], 0));
    }

    #[test]
    fn another_card_of_the_same_state_is_not_erased() {
        let d = foreign();
        let mut s = badge(d.clone());
        assert_eq!(ask(&mut s, SETTINGS, Request::Generation), Ok(None));
        s.medium().state.generation = 2;
        assert_eq!(ask(&mut s, SETTINGS, WIPE), Err(err::EBUSY));
        assert_eq!((d.writes(), s.medium().claims.len()), (0, 0));
    }

    /// The card page's "Ready" is a mount: the card is read again all the same before it is erased.
    #[test]
    fn a_mounted_card_that_started_to_fail_is_not_erased() {
        let d = Disk::blank(SECTORS);
        let mut s = badge(d.clone());
        s.provision(VolumeState::Blank, &LAY).unwrap();
        assert!(s.mounted());
        let writes = d.writes();
        d.fail_read(d.reads());
        assert_eq!(s.provision(VolumeState::Ok, &LAY), Err(err::EBUSY));
        assert_eq!(d.writes(), writes);
    }

    // These two call `provision` with the test layout: over the wire a 16 MiB card is refused for its size first.
    #[test]
    fn a_card_that_is_something_else_by_now_is_not_erased() {
        let d = foreign();
        let mut s = badge(d.clone());
        assert_eq!(ask(&mut s, SETTINGS, Request::Check { deep: false }), Ok(Some(Volume::Foreign)));
        // it changed after the page was read
        d.poke(0, |s| s.fill(0));
        let before = d.image();
        assert_eq!(s.provision(VolumeState::Foreign, &LAY), Err(err::EBUSY));
        assert_eq!((d.writes(), d.image() == before), (0, true));
    }

    #[test]
    fn a_card_that_fails_when_it_is_read_again_is_not_erased() {
        let d = foreign();
        let mut s = badge(d.clone());
        assert_eq!(ask(&mut s, SETTINGS, Request::Check { deep: false }), Ok(Some(Volume::Foreign)));
        d.fail_read(d.reads());
        assert_eq!(s.provision(VolumeState::Foreign, &LAY), Err(err::EBUSY));
        assert_eq!(d.writes(), 0);
    }
}

#[test]
fn the_floor_apps_are_told_is_the_layouts() {
    assert_eq!(CARD_LAYOUT.min_sectors * SECTOR as u64, lichen_abi::svc::fs::CARD_MIN_BYTES);
}
