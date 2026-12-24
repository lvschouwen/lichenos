//! LittleFS backend behaviour the property suite does not pin: paging, free space, limits, a read-only medium, and an
//! unmount that hands the device back with everything on it.

use super::disk::Disk;
use super::suite::SECTORS;
use crate::{
    Backend, BlockDevice, BlockError, DirEntry, FileKind, FsError, LfsBackend, LfsToken, MountError, OpenMode, Place,
    SeekFrom,
};
use std::format;
use std::string::ToString;
use std::vec;
use std::vec::Vec;

type B<'m, D> = LfsBackend<'m, D, 4>;

fn volume() -> Disk {
    let d = Disk::blank(SECTORS);
    crate::format_lfs(d.clone()).expect("format");
    d.fork()
}

fn put(b: &mut B<'_, Disk>, path: &str, data: &[u8]) {
    let f = b.open(path, OpenMode::Create).unwrap();
    assert_eq!(b.write(&f, data).unwrap(), data.len());
    b.close(f).unwrap();
}

fn get(b: &mut B<'_, Disk>, path: &str) -> Vec<u8> {
    let f = b.open(path, OpenMode::Read).unwrap();
    let mut out = vec![0u8; 100_000];
    let n = b.read(&f, &mut out).unwrap();
    b.close(f).unwrap();
    out.truncate(n);
    out
}

#[test]
fn readdir_pages_with_a_cursor_and_skips_dot_entries() {
    let mut token = LfsToken::new();
    let mut b = B::mount(volume(), &mut token).unwrap();
    for i in 0..23 {
        put(&mut b, &format!("/f{i:02}"), &[i as u8; 10]);
    }
    b.mkdir("/dir").unwrap();
    let (mut names, mut cursor) = (Vec::new(), 0u64);
    loop {
        let mut out = [DirEntry::EMPTY; 5];
        let r = b.readdir("/", cursor, &mut out).unwrap();
        names.extend(out[..r.count].iter().map(|e| (e.name().to_string(), e.kind, e.size)));
        match r.next {
            Some(n) => cursor = n,
            None => break,
        }
    }
    assert_eq!(names.len(), 24, "{names:?}");
    assert!(names.iter().all(|(n, ..)| n != "." && n != ".."));
    assert!(names.contains(&("dir".into(), FileKind::Dir, 0)));
    assert!(names.contains(&("f07".into(), FileKind::File, 10)));
    let mut sorted: Vec<_> = names.iter().map(|n| n.0.clone()).collect();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), 24, "no entry twice");
}

#[test]
fn free_space_falls_with_data_and_returns_with_removal() {
    let mut token = LfsToken::new();
    let mut b = B::mount(volume(), &mut token).unwrap();
    let empty = b.free_space().unwrap();
    assert!(empty > 3 * 1024 * 1024 && empty <= (SECTORS * 512) as u64, "{empty}");
    put(&mut b, "/big", &vec![7u8; 1_200_000]);
    let used = b.free_space().unwrap();
    assert!(used + 1_200_000 <= empty, "{used} vs {empty}: at once, without an idle step");
    while b.idle_step().unwrap() {}
    assert!(b.free_space().unwrap() + 1_200_000 <= empty);
    b.remove("/big").unwrap();
    while b.idle_step().unwrap() {}
    assert!(b.free_space().unwrap() >= used + 1_200_000);
}

#[test]
fn files_seek_truncate_grow_and_limits_map_to_wire_errors() {
    let mut token = LfsToken::new();
    let mut b = B::mount(volume(), &mut token).unwrap();
    put(&mut b, "/a", b"0123456789");
    let f = b.open("/a", OpenMode::Update).unwrap();
    assert_eq!(b.seek(&f, SeekFrom::End(-4)).unwrap(), 6);
    b.truncate(&f, 12).unwrap();
    b.close(f).unwrap();
    assert_eq!(get(&mut b, "/a"), b"0123456789\0\0");
    assert_eq!(b.stat("/a").unwrap().size, 12);
    assert_eq!(b.stat("/").unwrap().kind, FileKind::Dir);
    assert_eq!(b.stat("/missing").err(), Some(FsError::NotFound));
    assert_eq!(b.mkdir("/a").err(), Some(FsError::Exists));
    assert_eq!(b.open("/a/x", OpenMode::Read).err(), Some(FsError::NotADirectory));
    let long = format!("/{}", "n".repeat(300));
    assert!(matches!(b.mkdir(&long), Err(FsError::NameTooLong | FsError::BadPath)));
    let held: Vec<_> = (0..4).map(|_| b.open("/a", OpenMode::Read).unwrap()).collect();
    assert_eq!(b.open("/a", OpenMode::Read).err(), Some(FsError::TooManyOpen));
    for f in held {
        b.close(f).unwrap();
    }
    assert!(b.open("/a", OpenMode::Read).is_ok(), "a closed file frees its slot");
}

#[test]
fn unmount_returns_the_device_with_the_data_on_it() {
    let mut token = LfsToken::new();
    let mut b = B::mount(volume(), &mut token).unwrap();
    put(&mut b, "/x", &[9u8; 5000]);
    let dev = b.unmount().unwrap();
    let mut token = LfsToken::new();
    let mut again = B::mount(dev, &mut token).unwrap();
    assert_eq!(get(&mut again, "/x"), vec![9u8; 5000]);
}

/// A write-protected card: reads work, every write is refused.
struct ReadOnly(Disk);
impl BlockDevice for ReadOnly {
    fn sector_count(&self) -> u64 {
        self.0.sector_count()
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.0.read_sectors(lba, buf)
    }
    fn write_sectors(&mut self, _: u64, _: &[u8]) -> Result<(), BlockError> {
        Err(BlockError::ReadOnly)
    }
    fn writable(&self) -> bool {
        false
    }
}

#[test]
fn a_write_protected_card_mounts_reads_and_refuses_writes_as_read_only() {
    let d = volume();
    {
        let mut token = LfsToken::new();
        let mut b = B::mount(d.clone(), &mut token).unwrap();
        put(&mut b, "/keep", b"data");
        b.sync().unwrap();
    }
    let before = d.image();
    let mut token = LfsToken::new();
    let mut b = LfsBackend::<ReadOnly, 4>::mount(ReadOnly(d.fork()), &mut token).unwrap();
    let f = b.open("/keep", OpenMode::Read).unwrap();
    let mut buf = [0u8; 8];
    assert_eq!(b.read(&f, &mut buf).unwrap(), 4);
    b.close(f).unwrap();
    assert_eq!(b.mkdir("/new").err(), Some(FsError::ReadOnly));
    assert_eq!(b.open("/new.txt", OpenMode::Create).err(), Some(FsError::ReadOnly));
    assert_eq!(d.image(), before);
}

#[test]
fn a_blank_medium_is_reported_not_mounted() {
    let mut token = LfsToken::new();
    let r = B::mount(Disk::blank(SECTORS), &mut token);
    assert_eq!(r.err(), Some(MountError::Blank));
}

#[test]
fn readdir_and_stat_work_with_every_file_slot_in_use_and_failed_opens_leak_nothing() {
    let mut token = LfsToken::new();
    let mut b = B::mount(volume(), &mut token).unwrap();
    put(&mut b, "/a", b"abc");
    b.mkdir("/dir").unwrap();
    // failed opens (missing path, wrong kind) hold no slot afterwards
    for _ in 0..10 {
        assert_eq!(b.open("/missing", OpenMode::Read).err(), Some(FsError::NotFound));
        assert_eq!(b.open("/dir", OpenMode::Read).err(), Some(FsError::IsADirectory));
        assert!(b.open("/missing/x", OpenMode::Create).is_err());
    }
    let held: Vec<_> = (0..4).map(|_| b.open("/a", OpenMode::Read).unwrap()).collect();
    assert_eq!(b.open("/a", OpenMode::Read).err(), Some(FsError::TooManyOpen));
    let mut out = [DirEntry::EMPTY; 8];
    assert_eq!(b.readdir("/", 0, &mut out).unwrap().count, 2);
    assert_eq!(b.stat("/a").unwrap().size, 3);
    for f in held {
        b.close(f).unwrap();
    }
    assert!(b.open("/a", OpenMode::Read).is_ok());
}

/// Before the first count is through, `free_space` counts: the directories, not the files' blocks (#981).
#[test]
fn free_space_costs_a_walk_of_the_directories() {
    let d = volume();
    let mut token = LfsToken::new();
    let mut b = B::mount(d.clone(), &mut token).unwrap();
    for i in 0..30 {
        put(&mut b, &format!("/f{i:02}"), &[i as u8; 6000]);
    }
    b.sync().unwrap();
    let before = d.reads();
    b.free_space().unwrap();
    let reads = d.reads() - before;
    assert!((1..60).contains(&reads), "{reads}");
    b.free_space().unwrap();
    assert_eq!(d.reads(), before + reads, "and then it is known");
}

/// One token serves every mount of the process: a mount that is dropped without an unmount (open files, unsynced
/// writes, a power cut) leaves nothing behind that the next mount, of another image, can see.
#[test]
fn one_token_serves_successive_mounts_of_different_images() {
    let (a, b_disk) = (volume(), volume());
    let mut token = crate::LfsToken::new();
    {
        let mut v = B::mount(a.clone(), &mut token).unwrap();
        put(&mut v, "/a-only", b"image a");
        let held: Vec<_> = (0..4).map(|_| v.open("/a-only", OpenMode::Update).unwrap()).collect();
        let _ = v.write(&held[0], &[9u8; 9000]); // unsynced, files open
        let _ = held;
    } // dropped: no unmount
    {
        let mut v = B::mount(b_disk.clone(), &mut token).unwrap();
        assert_eq!(v.stat("/a-only").err(), Some(FsError::NotFound));
        let mut out = [DirEntry::EMPTY; 4];
        assert_eq!(v.readdir("/", 0, &mut out).unwrap().count, 0);
        // every file slot is free again on the new mount
        let fresh: Vec<_> = (0..4).map(|i| v.open(&format!("/x{i}"), OpenMode::Create).unwrap()).collect();
        for f in fresh {
            v.close(f).unwrap();
        }
        put(&mut v, "/b-only", b"image b");
        assert_eq!(get(&mut v, "/b-only"), b"image b");
        v.unmount().unwrap();
    }
    // image A still mounts on the same token, and holds what was synced before the drop (the file exists)
    let mut v = B::mount(a, &mut token).unwrap();
    assert!(v.stat("/a-only").is_ok());
    assert_eq!(v.stat("/b-only").err(), Some(FsError::NotFound));
}

/// A write did not fit, then there was room again: the file is as its last sync left it, and the close says so.
#[test]
fn closing_a_file_that_lost_a_write_is_an_error() {
    let mut token = LfsToken::new();
    let mut b = B::mount(volume(), &mut token).unwrap();
    put(&mut b, "/room", &[1; 100_000]);
    put(&mut b, "/f", b"old");
    let h = b.open("/f", OpenMode::Update).unwrap();
    while b.write(&h, &[2; 4096]).is_ok() {}
    assert_eq!(b.seek(&h, SeekFrom::Current(-(1 << 30))), Err(FsError::Invalid), "refused, and nothing lost by it");
    b.remove("/room").unwrap();
    assert_eq!(b.close(h), Err(FsError::NoSpace), "what went wrong, once more");
    assert_eq!(b.stat("/f").unwrap().size, 3);
}

/// No room for one more name in a folder is a full volume, whatever the name is.
#[test]
fn a_new_file_on_a_full_volume_finds_no_space() {
    let mut token = LfsToken::new();
    let mut b = B::mount(volume(), &mut token).unwrap();
    let h = b.open("/all", OpenMode::Create).unwrap();
    while b.write(&h, &[2; 4096]).is_ok() {
        b.sync_file(&h).unwrap();
    }
    let _ = b.close(h);
    let first = (0..2000).find_map(|i| {
        let h = b.open(&format!("/{i:0100}"), OpenMode::Create);
        h.and_then(|h| b.close(h)).err()
    });
    assert_eq!(first, Some(FsError::NoSpace));
}

/// The badge's geometry: two listings of one folder, each with its place, while entries come, go and get other names.
/// Every answer is the one of a walk from the start. (Pairs that move: the engine's own test, with tiny blocks.)
#[test]
fn listings_that_go_on_say_what_a_walk_from_the_start_says() {
    for seed in 1..=4u64 {
        let mut token = LfsToken::new();
        let mut b = B::mount(volume(), &mut token).unwrap();
        b.mkdir("/d").unwrap();
        let mut names: Vec<_> = (0..300).map(|i| format!("/d/file-{:04}", i * 7 % 1000)).collect();
        names.iter().for_each(|n| put(&mut b, n, b"x"));
        let mut dice = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut roll = move |n: usize| {
            dice ^= dice << 13;
            dice ^= dice >> 7;
            dice ^= dice << 17;
            (dice >> 20) as usize % n
        };
        let mut lists = [(0, Place::none()); 2];
        for step in 1000..4000 {
            let (i, new) = (roll(names.len()), format!("/d/file-{step}"));
            match roll(30) {
                0 => b.remove(&names.swap_remove(i)).unwrap(),
                1 => {
                    b.rename(&names[i], &new).unwrap();
                    names[i] = new;
                }
                2 | 3 => {
                    put(&mut b, &new, b"xy");
                    names.push(new);
                }
                _ => {}
            }
            let (cursor, place) = &mut lists[roll(2)];
            let (mut walk, mut on) = ([DirEntry::EMPTY; 1], [DirEntry::EMPTY; 1]);
            let want = b.readdir("/d", *cursor, &mut walk).unwrap();
            let got = b.readdir_from("/d", *cursor, place, &mut on).unwrap();
            assert_eq!((got.count, got.next, on[0].name()), (want.count, want.next, walk[0].name()), "{seed} {step}");
            (*cursor, *place) = want.next.map_or((0, Place::none()), |n| (n, *place));
        }
    }
}

/// A rename whose last write lands but gets no answer: the engine takes the move for unfinished and hides the old entry,
/// until its next change reads the volume again. A place from before that is not the place any more, whatever that change
/// itself does.
#[test]
fn a_place_ends_when_the_volume_is_read_again_after_a_failed_change() {
    let whole = volume();
    let mut token = LfsToken::new();
    let mut b = B::mount(whole.clone(), &mut token).unwrap();
    ["/d", "/z"].iter().for_each(|d| b.mkdir(d).unwrap());
    (0..6).for_each(|i| put(&mut b, &format!("/d/f{i}"), b"x"));
    b.unmount().unwrap();
    let mut failed = 0;
    for (write, stop) in (0..12).flat_map(|w| (1..6).map(move |s| (w, s))) {
        let disk = whole.fork();
        let mut token = LfsToken::new();
        let mut b = B::mount(disk.clone(), &mut token).unwrap();
        disk.no_answer_at(disk.writes() + write);
        failed += u32::from(b.rename("/d/f1", "/z/f1").is_err());
        let (mut place, mut cursor, mut one) = (Place::none(), 0, [DirEntry::EMPTY; 1]);
        for _ in 0..stop {
            cursor = b.readdir_from("/d", cursor, &mut place, &mut one).unwrap().next.unwrap_or(cursor);
        }
        assert_eq!(b.mkdir("/d"), Err(FsError::Exists));
        let mut walk = [DirEntry::EMPTY; 1];
        let want = b.readdir("/d", cursor, &mut walk).unwrap();
        let got = b.readdir_from("/d", cursor, &mut place, &mut one).unwrap();
        let named = |n: usize, e: &DirEntry| (n > 0).then(|| e.name().to_string());
        assert_eq!(named(got.count, &one[0]), named(want.count, &walk[0]), "write {write}, after {stop} entries");
        assert_eq!(got.next, want.next, "write {write}, after {stop} entries");
    }
    assert!(failed > 5, "{failed}");
}
