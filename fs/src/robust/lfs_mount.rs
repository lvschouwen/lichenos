//! LittleFS mounts and reads without writing (#836, #840): on a blank, foreign, damaged or torn volume a mount, and
//! every read-only operation on what mounts, leave the medium byte-identical with zero sector writes. The engine's
//! lazy recovery (orphans, half-done moves, superblock repair) belongs to the first mutating operation: a test
//! shows that it exists and that it does not run earlier. The backend-generic version of the first half is #836's
//! (`never_writes.rs`); this one needs only what the suite already exposes.

use super::disk::Disk;
use super::lfs::Lfs;
use super::suite::{dump, guarded, pat, points, prepare, session, Kind, Ops, SCENARIOS, SECTORS};
use crate::{Backend, DirEntry, LfsBackend, LfsToken, MountError, SECTOR};
use std::format;
use std::string::String;
use std::vec::Vec;

/// Mounts `disk` and, when it mounts, lists and reads everything and syncs. No panic, no runaway, no sector written,
/// bytes identical.
fn untouched(disk: &Disk) -> Result<bool, String> {
    let before = disk.image();
    let mounted = guarded(|| {
        session::<Lfs, _>(disk, |o| {
            let _ = dump(o);
            let _ = o.sync();
        })
    })?;
    if disk.runaway() {
        return Err("runaway device traffic".into());
    }
    if disk.writes() != 0 {
        return Err(format!("{} sector write(s)", disk.writes()));
    }
    if disk.image() != before {
        return Err("the bytes changed".into());
    }
    Ok(mounted.is_ok())
}

/// The backend's own read-only calls (the facade has no `stat` or `free_space`): stat of every dump path, a paged
/// readdir of the root, and the block walk of `free_space`, on a mounted `disk`. No sector write.
fn direct_reads_write_nothing(disk: &Disk) -> Result<(), String> {
    let before = disk.image();
    let d = disk.clone();
    let r = guarded(|| {
        let mut token = LfsToken::new();
        if let Ok(mut b) = LfsBackend::<Disk, 4>::mount(d, &mut token) {
            let _ = b.stat("/");
            let _ = b.stat("/keep.txt");
            let _ = b.stat("/d/a.bin");
            let _ = b.stat("/not-there");
            let mut out = [DirEntry::EMPTY; 3];
            let mut cursor = 0;
            for _ in 0..50 {
                match b.readdir("/", cursor, &mut out) {
                    Ok(r) => match r.next {
                        Some(n) => cursor = n,
                        None => break,
                    },
                    Err(_) => break,
                }
            }
            let _ = b.readdir("/d", 0, &mut out);
            let _ = b.free_space();
            // the idle steps (free count and search for free blocks) reads only, on a damaged or torn volume too
            for _ in 0..3 {
                let _ = b.idle_step();
            }
            let _ = b.sync();
        }
    });
    r?;
    if disk.runaway() {
        return Err("runaway device traffic".into());
    }
    if disk.writes() != 0 {
        return Err(format!("{} sector write(s)", disk.writes()));
    }
    if disk.image() != before {
        return Err("the bytes changed".into());
    }
    Ok(())
}

fn formatted() -> Disk {
    let d = Disk::blank(SECTORS);
    Lfs::format(d.clone()).expect("format");
    d
}

fn populated() -> Disk {
    let d = formatted();
    session::<Lfs, _>(&d, |o| {
        let _ = o.mkdir("/d");
        let _ = o.put("/d/a.bin", &pat(3, 9000));
        let _ = o.put("/keep.txt", &pat(4, 300));
        let _ = o.sync();
    })
    .expect("mounts");
    d.fork()
}

#[test]
fn blank_and_foreign_media_are_reported_apart_and_untouched() {
    let d = Disk::blank(SECTORS);
    assert_eq!(session::<Lfs, _>(&d, |_| ()).err(), Some(MountError::Blank));
    assert_eq!(untouched(&d), Ok(false));

    // junk in the first sector
    let junk = Disk::blank(SECTORS);
    junk.poke(0, |s| s.copy_from_slice(&pat(5, SECTOR)));
    junk.poke(SECTOR * 9, |s| s.fill(0xC3));
    assert_eq!(session::<Lfs, _>(&junk, |_| ()).err(), Some(MountError::Foreign));
    assert_eq!(untouched(&junk), Ok(false));

    // an erased (all 0xFF) medium
    let erased = Disk::blank(SECTORS);
    for s in 0..SECTORS {
        erased.poke(s * SECTOR, |b| b.fill(0xFF));
    }
    assert_eq!(session::<Lfs, _>(&erased, |_| ()).err(), Some(MountError::Blank));
    assert_eq!(untouched(&erased), Ok(false));

    // a FAT volume is foreign to LittleFS
    let fat = Disk::blank(SECTORS);
    crate::format(fat.clone()).expect("fat format");
    let fat = fat.fork(); // fresh counters: the format's own writes are not the mount's
    assert_eq!(session::<Lfs, _>(&fat, |_| ()).err(), Some(MountError::Foreign));
    assert_eq!(untouched(&fat), Ok(false));
}

#[test]
fn a_clean_volume_reads_without_writing() {
    assert_eq!(untouched(&populated()), Ok(true));
}

#[test]
fn damaged_metadata_never_writes() {
    let base = populated();
    let mut bad: Vec<String> = Vec::new();
    for sector in points(64, 64) {
        for how in 0..4 {
            let d = base.fork();
            d.poke(sector * SECTOR, |s| match how {
                0 => s.fill(0),
                1 => s.fill(0xFF),
                2 => s.iter_mut().enumerate().for_each(|(i, b)| *b = (i as u8).wrapping_mul(97).wrapping_add(3)),
                _ => s[..SECTOR / 2].fill(0),
            });
            if let Err(e) = untouched(&d).map(|_| ()).and_then(|()| direct_reads_write_nothing(&d.fork())) {
                bad.push(format!("sector {sector} damage {how}: {e}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Every torn image of every scenario (a cut or a torn sector after each of a sample of writes) mounts and reads
/// without a single write; and the engine's recovery is real: some torn image makes the first mutating operation
/// write more than the same operation on a clean volume, while mount alone never wrote.
#[test]
fn torn_volumes_mount_without_writing_and_recover_on_the_first_mutation() {
    let mut bad: Vec<String> = Vec::new();
    let (mut torn_images, mut recovering) = (0, 0);
    for sc in SCENARIOS {
        let p = prepare::<Lfs>(sc);
        // The same mkdir on this scenario's own untorn volume (before and after the operation) is the baseline: a
        // torn image that writes more than both needed a recovery step first.
        let after_clean = {
            let run = p.image.fork();
            let _ = session::<Lfs, _>(&run, |o| {
                (sc.op)(o);
                let _ = o.sync();
            });
            run
        };
        let baseline = mkdir_writes(&p.image).max(mkdir_writes(&after_clean));
        for n in points(p.writes, 12) {
            for tear in [false, true] {
                let d = p.image.fork();
                if tear {
                    d.tear_at(n);
                } else {
                    d.cut_after(n);
                }
                let _ = guarded(|| {
                    let _ = session::<Lfs, _>(&d, |o| {
                        (sc.op)(o);
                        let _ = o.sync();
                    });
                });
                let after = d.fork();
                torn_images += 1;
                if let Err(e) =
                    untouched(&after.fork()).map(|_| ()).and_then(|()| direct_reads_write_nothing(&after.fork()))
                {
                    bad.push(format!("{}: n={n} tear={tear}: {e}", sc.name));
                }
                if mkdir_writes(&after) > baseline {
                    recovering += 1;
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    std::println!("{torn_images} torn images, {recovering} needed recovery on the first mutating operation");
    assert!(recovering > 0, "no torn image needed recovery: the test no longer shows the lazy fixup");
}

/// Sector writes of `mkdir` on a fresh mount of `disk` (the mount itself writes none).
fn mkdir_writes(disk: &Disk) -> usize {
    let d = disk.fork();
    let _ = guarded(|| {
        session::<Lfs, _>(&d, |o: &mut dyn Ops| {
            assert_eq!(d.writes(), 0, "mount wrote");
            let _ = o.mkdir("/zz-new");
            let _ = o.sync();
        })
    });
    d.writes()
}
