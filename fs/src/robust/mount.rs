//! Mount never writes (#836): a blank, foreign or damaged card is reported and left byte-identical, the server stays
//! up and keeps answering, and the read-only Check finds damage without touching the volume.

use super::disk::Disk;
use super::fat::Fat;
use super::suite::{pat, session, SECTORS};
use crate::server::{CardState, Medium, Peer, Server, SystemOnly, VolumeState};
use crate::{BlockDevice, FsError, MountToken, SECTOR};
use lichen_abi::msg::{decode, encode, MSG_MAX};
use lichen_abi::svc::fs::{open, Reply, Request};
use std::boxed::Box;
use std::cell::Cell;
use std::rc::Rc;
use std::vec::Vec;

/// A card whose generation the test can bump (the driver probing it again).
struct Card {
    disk: Disk,
    generation: Rc<Cell<u32>>,
}

impl Medium<'static> for Card {
    type Dev = Disk;
    type Token = MountToken;
    fn card(&self) -> CardState {
        CardState {
            present: true,
            sectors: self.disk.sector_count(),
            write_protected: false,
            generation: self.generation.get(),
        }
    }
    fn attach(&mut self) -> Option<(Disk, &'static mut MountToken)> {
        Some((self.disk.clone(), Box::leak(Box::new(MountToken::new()))))
    }
    fn failed(&mut self) {}
    fn faults(&self) -> u32 {
        0
    }
}

type Srv = Server<'static, Card, SystemOnly, 4>;

fn serve(s: &mut Srv, r: Request) -> Result<Reply<'static>, isize> {
    let peer = Peer { badge: 1, pid: 1, caps: 0, system: true };
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&r, 1, &mut buf).unwrap();
    let len = s.serve(&peer, &mut buf, n);
    // Only the discriminating shape matters here; the borrowed payloads are not kept.
    match decode::<Reply>(&buf[..len]).unwrap().1 {
        Ok(Reply::Card(c)) => Ok(Reply::Card(c)),
        Ok(_) => Ok(Reply::Closed),
        Err(code) => Err(code as isize),
    }
}

fn populated() -> Disk {
    let d = Disk::blank(SECTORS);
    crate::format(d.clone()).unwrap();
    session::<Fat, _>(&d, |o| {
        let _ = o.mkdir("/sys");
        let _ = o.put("/sys/a.bin", &pat(1, 5000));
        let _ = o.put("/b.txt", &pat(2, 700));
        let _ = o.sync();
    })
    .unwrap();
    d.fork()
}

fn foreign() -> Disk {
    let d = Disk::blank(SECTORS);
    d.poke(0, |s| s.copy_from_slice(&pat(5, SECTOR)));
    d.poke(SECTOR * 3, |s| s.fill(0xC3));
    d
}

fn damaged_bpb() -> Disk {
    let d = populated();
    d.poke(0, |s| s[11..13].copy_from_slice(&[0, 0])); // bytes per sector 0
    d
}

fn mbr_past_the_end() -> Disk {
    let d = Disk::blank(SECTORS);
    d.poke(0, |s| {
        s[510] = 0x55;
        s[511] = 0xAA;
        s[446 + 4] = 0x0B;
        s[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        s[446 + 12..446 + 16].copy_from_slice(&u32::MAX.to_le_bytes());
    });
    d
}

#[test]
fn a_card_that_does_not_mount_is_reported_left_identical_and_the_server_stays_up() {
    let cases: [(&str, Disk, VolumeState); 4] = [
        ("blank", Disk::blank(SECTORS), VolumeState::Blank),
        ("foreign", foreign(), VolumeState::Foreign),
        ("bpb damaged", damaged_bpb(), VolumeState::Corrupt),
        ("mbr past the end", mbr_past_the_end(), VolumeState::Corrupt),
    ];
    for (name, disk, want) in cases {
        let before = disk.image();
        let generation = Rc::new(Cell::new(1));
        let mut s: Srv = Server::new(Card { disk: disk.clone(), generation: generation.clone() }, SystemOnly);
        assert_eq!(s.volume_state(), VolumeState::Unmounted, "{name}: nothing tried yet");
        assert_eq!(s.probe(), want, "{name}");
        for _ in 0..3 {
            assert_eq!(
                serve(&mut s, Request::Open { path: "/sd/x", flags: open::READ }),
                Err(lichen_abi::err::EIO),
                "{name}"
            );
            assert_eq!(serve(&mut s, Request::MkDir { path: "/sd/d" }), Err(lichen_abi::err::EIO), "{name}");
            assert!(matches!(serve(&mut s, Request::Card), Ok(Reply::Card(c)) if c.present && !c.mounted), "{name}");
        }
        assert_eq!(s.medium().disk.image(), before, "{name}: a failed mount and refused requests must not write");
        assert_eq!(s.medium().disk.writes(), 0, "{name}: no sector write at all");
        // The driver probes again: the server tries again, and still only reads.
        generation.set(2);
        assert_eq!(s.volume_state(), VolumeState::Unmounted, "{name}: a new generation is tried afresh");
        assert_eq!(s.probe(), want, "{name}");
        assert_eq!(disk.writes(), 0, "{name}");
    }
}

#[test]
fn a_good_card_reports_ok() {
    let disk = populated();
    let mut s: Srv = Server::new(Card { disk: disk.clone(), generation: Rc::new(Cell::new(1)) }, SystemOnly);
    assert_eq!(s.probe(), VolumeState::Ok);
}

#[test]
fn check_counts_a_healthy_tree_and_finds_damage_read_only() {
    let disk = populated();
    let mut token = MountToken::new();
    let mut fs = crate::FatService::<Disk>::mount(disk.fork(), &mut token).unwrap();
    let r = fs.check(true);
    assert_eq!((r.dirs, r.files, r.bytes, r.errors), (1, 2, 5700, 0), "{r:?}");
    assert!(r.clean() && fs.check(false).bytes == 5700);

    // Damage: every chain of the first FAT sector ends at once, so the files are shorter than their entries say. The
    // check reports it instead of panicking, and writes nothing.
    let bad = populated();
    bad.poke(SECTOR, |s| s.fill(0xFF));
    let before = bad.image();
    let probe = bad.fork();
    let mut token = MountToken::new();
    match crate::FatService::<Disk>::mount(probe.clone(), &mut token) {
        Err(_) => {}
        Ok(mut fs) => {
            let r = fs.check(true);
            assert!(!r.clean(), "a wiped FAT must show: {r:?}");
            assert!(matches!(
                r.first_error,
                Some(FsError::Corrupt | FsError::Io | FsError::NotFound | FsError::Invalid)
            ));
        }
    }
    assert_eq!(probe.writes(), 0, "mount plus check on a damaged volume wrote {} sectors", probe.writes());
    assert_eq!(probe.image(), before);
}

/// Every single-byte BPB damage of a good volume: whatever mounts, mounts; whatever does not leaves the bytes alone.
#[test]
fn a_failed_mount_after_any_boot_sector_damage_is_byte_identical() {
    let good = populated();
    let (mut failed, mut mounted) = (0, 0);
    let mut writes_on_failure: Vec<usize> = Vec::new();
    for at in 0..96usize {
        for v in [0x00u8, 0xFF, 0x01, 0x80] {
            let d = good.fork();
            d.poke(0, |s| s[at] = v);
            let before = d.image();
            let mut token = MountToken::new();
            match crate::FatService::<Disk>::mount(d.clone(), &mut token) {
                Err(_) => {
                    failed += 1;
                    if d.image() != before {
                        writes_on_failure.push(at);
                    }
                }
                Ok(_) => mounted += 1,
            }
        }
    }
    assert!(failed > 10 && mounted > 50, "the sweep should hit both outcomes ({failed} failed, {mounted} mounted)");
    assert!(writes_on_failure.is_empty(), "failed mounts wrote at boot-sector offsets {writes_on_failure:?}");
}
