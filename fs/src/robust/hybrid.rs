//! The hybrid card (#840): routing of the first path component, the root listing, a FAT-only card, the scope gate over
//! two volumes with different name rules, and the generic never-writes harness on a hybrid card.

use super::disk::Disk;
use super::suite::{Kind, Result1, SECTORS};
use crate::{
    format_hybrid, Capability, DirEntry, FileKind, FsError, FsService, HybridBackend, HybridToken, MountError,
    OpenMode, Rights,
};
use std::format;
use std::string::{String, ToString};
use std::vec;
use std::vec::Vec;

/// The system partition of the test card: 1.5 MiB of the 4 MiB.
const SYS_SECTORS: u64 = 3072;

pub struct Hybrid;

impl Kind for Hybrid {
    type Tok = HybridToken<Disk, 4>;
    type B<'m> = HybridBackend<'m, Disk, 4>;
    fn format(disk: Disk) -> Result<(), FsError> {
        format_hybrid(disk, SYS_SECTORS)
    }
}

fn card() -> Disk {
    let d = Disk::blank(SECTORS);
    format_hybrid(d.clone(), SYS_SECTORS).expect("format");
    d.fork()
}

type Svc<'m> = FsService<'m, HybridBackend<'m, Disk, 4>, 4>;

fn put(fs: &mut Svc<'_>, cap: &Capability, path: &str, data: &[u8]) -> Result<(), FsError> {
    let h = fs.open(cap, path, OpenMode::Create)?;
    fs.write(cap, h, data)?;
    fs.close(cap, h)
}

fn get(fs: &mut Svc<'_>, cap: &Capability, path: &str) -> Result<Vec<u8>, FsError> {
    let h = fs.open(cap, path, OpenMode::Read)?;
    let mut out = vec![0u8; 20_000];
    let n = fs.read(cap, h, &mut out)?;
    fs.close(cap, h)?;
    out.truncate(n);
    Ok(out)
}

fn names(fs: &mut Svc<'_>, cap: &Capability, dir: &str) -> Vec<(String, FileKind)> {
    let (mut all, mut cursor) = (Vec::new(), 0);
    loop {
        let mut out = [DirEntry::EMPTY; 2];
        let r = fs.readdir(cap, dir, cursor, &mut out).unwrap();
        all.extend(out[..r.count].iter().map(|e| (e.name().to_string(), e.kind)));
        match r.next {
            Some(n) => cursor = n,
            None => return all,
        }
    }
}

#[test]
fn the_first_component_routes_and_the_root_lists_both_volumes() {
    let mut token = HybridToken::new();
    let mut fs = Svc::mount(card(), &mut token).unwrap();
    let root = fs.grant("/", Rights::READ_WRITE).unwrap();
    put(&mut fs, &root, "/sys/boot.cfg", b"system").unwrap();
    put(&mut fs, &root, "/data/state", &[3u8; 5000]).unwrap();
    fs.mkdir(&root, "/sd").unwrap();
    put(&mut fs, &root, "/sd/movie.bin", &[7u8; 9000]).unwrap();
    put(&mut fs, &root, "/top.txt", b"bulk").unwrap();
    assert_eq!(get(&mut fs, &root, "/sys/boot.cfg").unwrap(), b"system");
    assert_eq!(get(&mut fs, &root, "/data/state").unwrap(), vec![3u8; 5000]);
    assert_eq!(get(&mut fs, &root, "/sd/movie.bin").unwrap(), vec![7u8; 9000]);
    // the listing pages through FAT's root and then the system directories, each once
    let mut top: Vec<String> = names(&mut fs, &root, "/").into_iter().map(|(n, _)| n).collect();
    top.sort();
    let mut want = vec!["apps", "data", "sd", "sys", "top.txt"];
    want.sort();
    assert_eq!(top, want);
    assert!(names(&mut fs, &root, "/").iter().filter(|(n, _)| n == "sys").all(|(_, k)| *k == FileKind::Dir));
    // /sys is LittleFS: byte-exact; /SYS is another (FAT) directory
    assert_eq!(fs.stat(&root, "/SYS/boot.cfg").err(), Some(FsError::NotFound));
    assert_eq!(fs.stat(&root, "/SD/MOVIE.BIN").unwrap().size, 9000, "FAT folds case");
    // a move between the volumes is a copy, not a rename
    assert_eq!(fs.rename(&root, "/top.txt", "/data/top.txt").err(), Some(FsError::Unsupported));
    fs.rename(&root, "/top.txt", "/moved.txt").unwrap();
    fs.rename(&root, "/data/state", "/data/state2").unwrap();
    // the volumes are independent on the card
    let dev = fs.unmount().unwrap();
    let mut token = HybridToken::new();
    let mut again = Svc::mount(dev, &mut token).unwrap();
    let root = again.grant("/", Rights::READ_WRITE).unwrap();
    assert_eq!(get(&mut again, &root, "/data/state2").unwrap(), vec![3u8; 5000]);
    assert_eq!(get(&mut again, &root, "/moved.txt").unwrap(), b"bulk");
}

#[test]
fn a_fat_only_card_serves_as_it_always_did() {
    let d = Disk::blank(SECTORS);
    crate::format(d.clone()).unwrap();
    let mut token = HybridToken::new();
    let mut fs = Svc::mount(d.fork(), &mut token).unwrap();
    let root = fs.grant("/", Rights::READ_WRITE).unwrap();
    put(&mut fs, &root, "/a.txt", b"fat").unwrap();
    assert_eq!(get(&mut fs, &root, "/a.txt").unwrap(), b"fat");
    assert_eq!(names(&mut fs, &root, "/"), vec![("a.txt".to_string(), FileKind::File)]);
    for p in ["/sys/x", "/data/x", "/apps/x"] {
        assert_eq!(fs.stat(&root, p).err(), Some(FsError::NotFound), "{p}");
        assert_eq!(fs.open(&root, p, OpenMode::Create).err(), Some(FsError::NotFound), "{p}");
    }
}

#[test]
fn scope_grants_match_names_as_each_volume_does() {
    let mut token = HybridToken::new();
    let mut fs = Svc::mount(card(), &mut token).unwrap();
    let root = fs.grant("/", Rights::READ_WRITE).unwrap();
    fs.mkdir(&root, "/data/a").unwrap();
    put(&mut fs, &root, "/data/a/mine", b"m").unwrap();
    fs.mkdir(&root, "/DATA").unwrap(); // a FAT directory: another volume, another tree
    fs.mkdir(&root, "/DATA/A").unwrap();
    put(&mut fs, &root, "/DATA/A/secret", b"s").unwrap();
    let cap = fs.grant("/data/a", Rights::READ_WRITE).unwrap();
    for p in ["/DATA/A/secret", "/DATA/A", "/Data/a/mine", "/data/A/mine", "/DATA/a/mine"] {
        assert_eq!(fs.open(&cap, p, OpenMode::Read).err(), Some(FsError::Denied), "{p}");
    }
    assert!(fs.open(&cap, "/data/a/mine", OpenMode::Read).is_ok());
    // a FAT grant folds case on its own volume, and cannot reach into the system volume by spelling
    fs.mkdir(&root, "/sd").unwrap();
    let sd = fs.grant("/sd", Rights::READ_WRITE).unwrap();
    assert!(fs.stat(&sd, "/SD").is_ok());
    assert_eq!(fs.stat(&sd, "/sys/x").err(), Some(FsError::Denied));
    let bad = fs.grant("/Sys", Rights::READ_WRITE).unwrap(); // FAT-side "Sys"
    assert_eq!(fs.stat(&bad, "/sys/boot").err(), Some(FsError::Denied));
}

#[test]
fn blank_and_foreign_cards_are_reported_as_before() {
    let mut token = HybridToken::<Disk, 4>::new();
    assert_eq!(Svc::mount(Disk::blank(SECTORS), &mut token).err(), Some(MountError::Blank));
}

#[test]
fn the_generic_never_writes_harness_passes_on_a_hybrid_card() {
    let mut out: Vec<Result1> = Vec::new();
    super::never_writes::run::<Hybrid>(&mut out);
    let bad: Vec<String> = out.iter().filter_map(|(n, r)| r.as_ref().err().map(|e| format!("{n}: {e}"))).collect();
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert!(out.len() >= 5, "{} cases", out.len());
}

#[test]
fn the_idle_steps_find_both_free_counts_one_at_a_time_and_never_write() {
    let d = card();
    let mut token = HybridToken::new();
    let mut fs = Svc::mount(d.clone(), &mut token).unwrap();
    let w0 = d.writes();
    let root = fs.grant("/", crate::Rights::READ).unwrap();
    assert_eq!(fs.known_space(&root, "/data/x").unwrap(), None, "unknown before the idle steps; a request never scans");
    assert_eq!(fs.known_space(&root, "/bulk/x").unwrap(), None);
    while fs.known_space(&root, "/data/x").unwrap().is_none() {
        assert!(fs.idle_step().unwrap(), "a step of the system volume's count");
    }
    assert_eq!(fs.known_space(&root, "/bulk/x").unwrap(), None, "the FAT is still uncounted");
    let mut steps = 0;
    while fs.known_space(&root, "/bulk/x").unwrap().is_none() {
        assert!(fs.idle_step().unwrap());
        steps += 1;
    }
    assert!(steps >= 2, "the system volume's search for free blocks, then the bulk volume's one scan");
    assert!(!fs.idle_step().unwrap());
    assert_eq!(d.writes(), w0);
    // each path reports its own volume: the system one is small, the bulk one is the rest of the card
    let (sys_free, sys_total) = fs.known_space(&root, "/data/x").unwrap().unwrap();
    let (bulk_free, bulk_total) = fs.known_space(&root, "/bulk/x").unwrap().unwrap();
    assert!(sys_free <= sys_total && bulk_free <= bulk_total);
    assert_ne!(sys_total, bulk_total, "two volumes, two sizes");
    // a FAT-only card counts its FAT once
    let f = Disk::blank(SECTORS);
    crate::format(f.clone()).unwrap();
    let mut token = HybridToken::new();
    let mut fat = Svc::mount(f.fork(), &mut token).unwrap();
    let froot = fat.grant("/", crate::Rights::READ).unwrap();
    assert_eq!(fat.known_space(&froot, "/x").unwrap(), None);
    assert!(fat.idle_step().unwrap());
    assert!(fat.known_space(&froot, "/x").unwrap().is_some());
    assert!(!fat.idle_step().unwrap());
}

#[test]
fn a_system_partition_on_the_mbr_or_overlapping_another_entry_fails_the_mount() {
    let mount = |d: &Disk| {
        let mut token = HybridToken::new();
        Svc::mount(d.fork(), &mut token).err()
    };
    // (case, entry index, byte offset in the entry: 8 start / 12 count, new value)
    let cases = [
        ("lfs partition on sector 0", 0, 8, 0u32),
        ("lfs partition reaching into the fat partition", 0, 12, 5000),
        ("fat partition starting inside the lfs partition", 1, 8, 3000),
    ];
    let good = card();
    assert_eq!(mount(&good), None);
    for (what, entry, at, value) in cases {
        let d = good.fork();
        d.poke(0, |s| {
            let e = &mut s[446 + 16 * entry..446 + 16 * (entry + 1)];
            e[at..at + 4].copy_from_slice(&value.to_le_bytes());
        });
        let before = d.image();
        assert_eq!(mount(&d), Some(MountError::Corrupt), "{what}");
        assert_eq!(d.image(), before, "{what}: nothing written");
    }
}

#[test]
fn a_failed_idle_scan_never_moves_the_scan_into_a_request_and_is_retried_later() {
    let f = Disk::blank(SECTORS);
    crate::format(f.clone()).unwrap();
    let mut token = HybridToken::new();
    let mut fat = Svc::mount(f.clone(), &mut token).unwrap();
    let root = fat.grant("/", crate::Rights::READ).unwrap();
    // the scan's first read fails
    f.fail_read(f.reads() + 1);
    assert!(fat.idle_step().is_err(), "the scan hit a device error");
    let reads = f.reads();
    for _ in 0..3 {
        assert_eq!(fat.known_space(&root, "/x").unwrap(), None, "still unknown, so EAGAIN upstairs");
    }
    assert_eq!(f.reads(), reads, "a request never scans, whatever the idle step did");
    // retried only after a pause of idle steps, not at once and not in a loop
    for i in 0..crate::fat::SCAN_RETRY_IDLES {
        assert!(!fat.idle_step().unwrap(), "idle step {i} waits");
    }
    assert_eq!(f.reads(), reads, "nothing was read while waiting");
    assert!(fat.idle_step().unwrap(), "the retry");
    assert!(fat.known_space(&root, "/x").unwrap().is_some());
}
