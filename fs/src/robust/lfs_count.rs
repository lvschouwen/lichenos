//! The free room of the system volume (#981) at its real size: how much of the card the count reads, and that it never
//! promises room that is not there. Counted in read calls of the device, never in seconds: each is one sector, about
//! 1.25 ms on the badge (#958).

use super::lfs_big::Sparse;
use crate::backend::Backend;
use crate::{LfsBackend, LfsToken, OpenMode};
use std::format;
use std::vec;

pub(super) type B<'m> = LfsBackend<'m, Sparse, 4>;
const BLOCK: u64 = 4096;
/// What one idle step may read: 40 ms.
pub(super) const STEP: u64 = 32;
/// Blocks that change hands before the count is taken again.
const DRIFT: u64 = crate::room::DRIFT as u64;

pub(super) fn put(b: &mut B<'_>, path: &str, len: usize) {
    let h = b.open(path, OpenMode::Create).unwrap();
    for part in vec![0u8; len].chunks(16 * 1024) {
        assert_eq!(b.write(&h, part), Ok(part.len()));
    }
    b.close(h).unwrap();
}

/// A new volume with `mb` in use: one half in files of 1 MiB, the other in files of 20 KB, 64 in a folder.
pub(super) fn filled(mb: usize) -> Sparse {
    let dev = Sparse::default();
    crate::format_lfs(dev.clone()).unwrap();
    let mut token = LfsToken::new();
    let mut b = B::mount(dev.clone(), &mut token).unwrap();
    (0..mb / 2).for_each(|i| put(&mut b, &format!("/big{i}"), 1 << 20));
    for i in 0..mb * 25 {
        if i % 64 == 0 {
            b.mkdir(&format!("/d{}", i / 64)).unwrap();
        }
        put(&mut b, &format!("/d{}/f{i}", i / 64), 20_000);
    }
    b.unmount().unwrap();
    dev
}

/// Every step of a count until there is no more to do: (steps, reads).
fn quiet(dev: &Sparse, b: &mut B<'_>) -> (u64, u64) {
    let (mut steps, start) = (0, dev.calls());
    loop {
        let r = dev.calls();
        if !b.idle_step().unwrap() {
            return (steps, dev.calls() - start);
        }
        assert!(dev.calls() - r <= STEP, "{} reads in one step", dev.calls() - r);
        steps += 1;
    }
}

/// The first count and the search for free blocks (`lfs_search`).
fn settle(b: &mut B<'_>) {
    while b.idle_step().unwrap() {}
}

#[test]
fn small_saves_do_not_count_the_volume_again_and_again() {
    // (MB in use, reads that one whole count may take)
    for (mb, whole) in [(10, 100), (100, 600)] {
        let dev = filled(mb);
        let mut token = LfsToken::new();
        let mut b = B::mount(dev.clone(), &mut token).unwrap();
        let r = dev.calls();
        while b.known_space("/").unwrap().is_none() {
            let r = dev.calls();
            assert!(b.idle_step().unwrap());
            assert!(dev.calls() - r <= STEP, "{} reads in one step", dev.calls() - r);
        }
        let first = dev.calls() - r;
        assert!(first <= whole, "{mb} MB: {first} reads for a whole count");
        assert_eq!(b.free_space(), Ok(b.walked()), "{mb} MB");
        settle(&mut b);
        let (mut counts, mut reads) = (0, 0);
        for i in 0..100 {
            // as `save_atomic` does it
            put(&mut b, "/note.tmp", 2000 + 10 * i);
            b.rename("/note.tmp", "/note").unwrap();
            let (steps, r) = quiet(&dev, &mut b);
            counts += u32::from(steps > 0);
            reads += r;
            let (room, walked) = (b.free_space().unwrap(), b.walked());
            assert!(room <= walked && walked - room <= DRIFT * BLOCK, "{mb} MB, save {i}: {room} of {walked}");
        }
        std::println!("{mb} MB: a count takes {first} reads; 100 saves: {counts} counts, {reads} reads");
        assert!((1..=4).contains(&counts), "{mb} MB: {counts} counts for 100 saves");
        assert!(reads <= u64::from(counts) * whole);
    }
}

#[test]
fn a_large_file_that_goes_or_is_emptied_shows_at_the_next_quiet_moment() {
    let dev = filled(10);
    let mut token = LfsToken::new();
    let mut b = B::mount(dev.clone(), &mut token).unwrap();
    settle(&mut b);
    let before = b.free_space().unwrap();
    b.remove("/big0").unwrap();
    assert!(b.free_space().unwrap() <= before, "not promised before it is counted");
    quiet(&dev, &mut b);
    assert!(b.free_space().unwrap() >= before + (1 << 20));
    put(&mut b, "/big1", 10);
    quiet(&dev, &mut b);
    assert!(b.free_space().unwrap() >= before + (2 << 20));
}

/// What was written is off the room at once, before anything is counted.
#[test]
fn what_is_written_is_taken_off_at_once() {
    let dev = filled(10);
    let mut token = LfsToken::new();
    let mut b = B::mount(dev.clone(), &mut token).unwrap();
    settle(&mut b);
    let before = b.free_space().unwrap();
    put(&mut b, "/new", 500_000);
    assert!(b.free_space().unwrap() + 500_000 <= before);
    assert!(b.free_space().unwrap() <= b.walked());
}

/// A large file moves from a folder the count has not reached to one it has passed.
#[test]
fn an_entry_that_moves_during_a_count_is_counted() {
    let dev = filled(10);
    for steps in 1..12 {
        let mut token = LfsToken::new();
        let mut b = B::mount(dev.clone(), &mut token).unwrap();
        b.mkdir("/z").ok();
        for (from, to) in [("/big3", "/z/big3"), ("/z/big3", "/big3")] {
            settle(&mut b);
            let h = b.open("/big4", OpenMode::Append).unwrap();
            // enough for a new count
            for _ in 0..70 {
                b.write(&h, &[0; 16 * 1024]).unwrap();
            }
            b.close(h).unwrap();
            for _ in 0..steps {
                b.idle_step().unwrap();
            }
            b.rename(from, to).unwrap();
            settle(&mut b);
            assert!(b.free_space().unwrap() <= b.walked(), "{steps} steps, {from} to {to}");
            // as it was
            put(&mut b, "/big4", 1 << 20);
        }
    }
}

/// The same with a file so long that the pointers in its blocks take blocks of their own: the number is right as soon as
/// the count is through, before another one.
#[test]
fn a_very_long_file_that_moves_during_a_count_is_counted_whole() {
    let dev = Sparse::default();
    crate::format_lfs(dev.clone()).unwrap();
    let mut token = LfsToken::new();
    let mut b = B::mount(dev.clone(), &mut token).unwrap();
    // the count takes the newest folder first
    for d in ["/late", "/between", "/early"] {
        b.mkdir(d).unwrap();
    }
    put(&mut b, "/late/f", 64 << 20);
    for steps in 1..5 {
        b.recount();
        // enough for a new count
        put(&mut b, "/early/other", 2 << 20);
        (0..steps).for_each(|_| assert!(b.idle_step().unwrap()));
        b.rename("/late/f", "/early/f").unwrap();
        while b.idle_step().unwrap() {
            assert!(
                b.counted().unwrap() <= b.walked(),
                "{steps} steps: {} too much",
                b.counted().unwrap() - b.walked()
            );
        }
        b.rename("/early/f", "/late/f").unwrap();
    }
}

/// A file that was written before a count began and is published while it runs: neither place of the count sees it.
#[test]
fn a_file_that_is_published_during_a_count_is_counted() {
    let dev = filled(10);
    for steps in 1..8 {
        let mut token = LfsToken::new();
        let mut b = B::mount(dev.clone(), &mut token).unwrap();
        let h = b.open("/fresh", OpenMode::Create).unwrap();
        for _ in 0..70 {
            b.write(&h, &[0; 16 * 1024]).unwrap();
        }
        for _ in 0..steps {
            b.idle_step().unwrap();
        }
        b.sync_file(&h).unwrap();
        while b.known_space("/").unwrap().is_none() {
            b.idle_step().unwrap();
        }
        let room = b.free_space().unwrap();
        assert!(room <= b.walked(), "{steps} steps: {room} of {}", b.walked());
        b.close(h).unwrap();
        settle(&mut b);
        assert_eq!(b.free_space(), Ok(b.walked()), "counted again once it is closed");
        b.remove("/fresh").unwrap();
    }
}

/// A long file that is open and changed counts twice, as it was and as it will be: that ends when it is closed.
#[test]
fn a_changed_file_is_counted_once_when_it_is_closed() {
    let dev = filled(10);
    let mut token = LfsToken::new();
    let mut b = B::mount(dev.clone(), &mut token).unwrap();
    let h = b.open("/big0", OpenMode::Append).unwrap();
    b.write(&h, b"more").unwrap();
    settle(&mut b);
    let open = b.free_space().unwrap();
    b.close(h).unwrap();
    quiet(&dev, &mut b);
    assert_eq!(b.free_space(), Ok(b.walked()));
    assert!(b.free_space().unwrap() >= open + (1 << 20));
}

/// A count that hits a bad read ends, leaves the last answer, and waits for a change instead of trying again and again.
#[test]
fn a_count_that_fails_waits_for_a_change() {
    let disk = super::disk::Disk::blank(8 * 1024);
    crate::format_lfs(disk.clone()).unwrap();
    let mut token = LfsToken::new();
    let mut b = LfsBackend::<super::disk::Disk, 4>::mount(disk.clone(), &mut token).unwrap();
    disk.fail_read(disk.reads());
    assert!(b.idle_step().is_err());
    while b.idle_step().unwrap() {}
    let reads = disk.reads();
    assert!(!b.idle_step().unwrap());
    assert_eq!((b.known_space("/"), disk.reads()), (Ok(None), reads), "unknown, and nobody waits for it");
    b.mkdir("/d").unwrap();
    while b.idle_step().unwrap() {}
    assert_eq!(b.known_space("/").unwrap().map(|(free, _)| free), Some(b.walked()));
}

/// An open file and its new end can count for more than the whole volume: then there is no room, and that is an answer.
#[test]
fn a_changed_file_of_most_of_the_volume_leaves_no_room() {
    let disk = super::disk::Disk::blank(8 * 1024);
    crate::format_lfs(disk.clone()).unwrap();
    let mut token = LfsToken::new();
    let mut b = LfsBackend::<super::disk::Disk, 4>::mount(disk.clone(), &mut token).unwrap();
    let h = b.open("/most", OpenMode::Create).unwrap();
    for _ in 0..160 {
        b.write(&h, &[1; 16 * 1024]).unwrap();
    }
    b.close(h).unwrap();
    let h = b.open("/most", OpenMode::Append).unwrap();
    b.write(&h, b"more").unwrap();
    while b.idle_step().unwrap() {}
    assert_eq!(b.free_space(), Ok(0));
    b.close(h).unwrap();
    while b.idle_step().unwrap() {}
    assert_eq!(b.free_space(), Ok(b.walked()));
}

/// A nearly full volume: the room is known to a few blocks, and a write that fits by it does fit.
#[test]
fn a_nearly_full_volume_is_counted_more_often() {
    let disk = super::disk::Disk::blank(8 * 1024);
    crate::format_lfs(disk.clone()).unwrap();
    let mut token = LfsToken::new();
    let mut b = LfsBackend::<super::disk::Disk, 4>::mount(disk.clone(), &mut token).unwrap();
    while b.idle_step().unwrap() {}
    for n in 0.. {
        let room = b.free_space().unwrap();
        // the margin of `save_atomic` is one block; a name can take a new directory pair, too
        if room < 5 * BLOCK {
            assert!(n > 100, "{n} files of three blocks fit in 1,000");
            break;
        }
        let h = b.open(&format!("/f{n}"), OpenMode::Create).unwrap();
        b.write(&h, &[1; 9000]).unwrap_or_else(|e| panic!("file {n} with {room} free: {e:?}"));
        b.close(h).unwrap_or_else(|e| panic!("file {n} with {room} free: {e:?}"));
        while b.idle_step().unwrap() {}
        let (room, walked) = (b.free_space().unwrap(), b.walked());
        assert!(room <= walked && walked - room <= (walked / 3).max(8 * BLOCK), "file {n}: {room} of {walked}");
    }
}

/// Something is renamed after every step, for ever: the count still ends, and with an answer that is not too much.
#[test]
fn a_count_ends_however_often_names_change() {
    let dev = filled(10);
    let mut token = LfsToken::new();
    let mut b = B::mount(dev.clone(), &mut token).unwrap();
    let mut steps = 0;
    while b.known_space("/").unwrap().is_none() {
        b.idle_step().unwrap();
        let (from, to) = if steps % 2 == 0 { ("/big0", "/d0/big0") } else { ("/d0/big0", "/big0") };
        b.rename(from, to).unwrap();
        steps += 1;
        assert!(steps < 20, "10 MB lie in a handful of directory pairs");
    }
    let (room, walked) = (b.free_space().unwrap(), b.walked());
    assert!(room <= walked && walked - room <= steps * (BLOCK * 300), "{room} of {walked}");
    // and when it is quiet again the number is right again
    settle(&mut b);
    assert_eq!(b.free_space(), Ok(b.walked()));
}

/// With little room the number may refuse somebody: it is told only when nothing has changed since it was counted.
#[test]
fn a_low_number_is_told_only_when_it_is_certain() {
    let disk = super::disk::Disk::blank(8 * 1024);
    crate::format_lfs(disk.clone()).unwrap();
    let mut token = LfsToken::new();
    let mut b = LfsBackend::<super::disk::Disk, 4>::mount(disk.clone(), &mut token).unwrap();
    while b.idle_step().unwrap() {}
    let told = |b: &mut LfsBackend<'_, super::disk::Disk, 4>| b.known_space("/").unwrap().map(|(free, _)| free);
    assert_eq!(told(&mut b), Some(b.walked()));
    for i in 0..5 {
        let h = b.open("/note", OpenMode::Create).unwrap();
        b.write(&h, &[i; 9000]).unwrap();
        b.close(h).unwrap();
        // one block may have come free again, and nobody has counted
        assert_eq!(told(&mut b), None, "save {i}");
        let reads = disk.reads();
        assert_eq!((told(&mut b), disk.reads()), (None, reads), "asking reads nothing");
        while b.idle_step().unwrap() {}
        assert_eq!(told(&mut b), Some(b.walked()), "asking had it counted");
    }
    // nobody asks: nothing is counted for one small change
    let h = b.open("/note", OpenMode::Create).unwrap();
    b.close(h).unwrap();
    assert!(!b.idle_step().unwrap());
}

/// Another handle gives a file new data, or removes it, during a count: its reader keeps the old data, which no entry
/// names any more.
#[test]
fn what_only_a_reader_holds_is_counted() {
    let dev = filled(10);
    for steps in 1..6 {
        let mut token = LfsToken::new();
        let mut b = B::mount(dev.clone(), &mut token).unwrap();
        for _ in 0..steps {
            b.idle_step().unwrap();
        }
        let readers = ["/d3/f200", "/d3/f201"].map(|p| b.open(p, OpenMode::Read).unwrap());
        put(&mut b, "/d3/f200", 10);
        b.remove("/d3/f201").unwrap();
        while b.counted().is_none() {
            b.idle_step().unwrap();
        }
        assert!(b.counted().unwrap() <= b.walked(), "{steps} steps");
        for h in readers {
            b.close(h).unwrap();
        }
        (200..202).for_each(|i| put(&mut b, &format!("/d3/f{i}"), 20_000));
    }
}

/// The folder that the count comes to next goes, and its blocks become a file's data.
#[test]
fn a_count_does_not_lose_its_place() {
    let folders = 8;
    for steps in 1..=folders {
        let dev = Sparse::small(1024);
        crate::format_lfs(dev.clone()).unwrap();
        let mut token = LfsToken::new();
        let mut b = B::mount(dev.clone(), &mut token).unwrap();
        for i in 0..folders {
            b.mkdir(&format!("/d{i}")).unwrap();
            put(&mut b, &format!("/f{i}"), 9000);
        }
        settle(&mut b);
        b.mkdir("/more").unwrap();
        assert_eq!(b.known_space("/"), Ok(None), "asked for");
        for _ in 0..steps {
            assert_eq!(b.idle_step(), Ok(true));
        }
        (0..folders).for_each(|i| b.remove(&format!("/d{i}")).unwrap());
        // every block that is free
        let h = b.open("/all", OpenMode::Create).unwrap();
        while b.write(&h, &[0xA5; 4096]).is_ok() {}
        b.close(h).unwrap_err();
        for i in 0..200 {
            assert!(i < 100, "{steps} steps: no end");
            if !b.idle_step().unwrap_or_else(|e| panic!("{steps} steps: {e:?}")) {
                break;
            }
        }
        assert!(b.counted().unwrap() <= b.walked());
    }
}

/// Two handles on one file. One was opened to append and has changed nothing yet; the other gives the file ten bytes, and
/// the first then puts its own long data back. No block of that is handed out, and a count may have seen the ten bytes.
#[test]
fn data_that_another_handle_brings_back_is_counted() {
    let mut told = std::vec::Vec::new();
    for (before, between) in (0..6).flat_map(|b| (0..6).map(move |n| (b, n))) {
        let dev = Sparse::default();
        crate::format_lfs(dev.clone()).unwrap();
        let mut token = LfsToken::new();
        let mut b = B::mount(dev.clone(), &mut token).unwrap();
        (0..3).for_each(|i| b.mkdir(&format!("/d{i}")).unwrap());
        put(&mut b, "/d1/long", 8 << 20);
        let long = b.open("/d1/long", OpenMode::Append).unwrap();
        (0..before).for_each(|_| _ = b.idle_step().unwrap());
        put(&mut b, "/d1/long", 10);
        (0..between).for_each(|_| _ = b.idle_step().unwrap());
        b.write(&long, &[1; 10]).unwrap();
        b.sync_file(&long).unwrap();
        while b.counted().is_none() {
            b.idle_step().unwrap();
        }
        if b.counted().unwrap() > b.walked() {
            told.push((before, between, b.counted().unwrap() - b.walked()));
        }
    }
    assert!(told.is_empty(), "(steps before, steps between, too much): {told:?}");
}
