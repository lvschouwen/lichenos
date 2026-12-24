//! #968: no request copies more than `COPY_MAX` of a file, however long it is; what takes longer is done in parts.
//! Counted in sectors written and in read calls of the device, never in seconds.
use super::*;
use crate::{format_lfs, LfsBackend, LfsToken};
use std::vec::Vec;

type Lfs<'m> = FsService<'m, LfsBackend<'m, Disk, 4>, 4>;

/// The blocks of one part, and the one a write in the middle starts in.
const BLOCKS: usize = COPY_MAX as usize / 4096 + 1;
/// Each block once, and the metadata that a sync commits.
const MOST_WRITES: usize = 8 * BLOCKS + 16;
/// Each block once to copy it and once to verify it, and the pointers on the way to it.
const MOST_READS: usize = (2 * 8 + 16) * BLOCKS;

/// Runs one request and holds it to its share of the device.
fn short<T>(disk: &Disk, what: &str, f: impl FnOnce() -> Result<T, FsError>) -> Result<T, FsError> {
    let (w, r) = (disk.writes(), disk.reads());
    let out = f();
    let (w, r) = (disk.writes() - w, disk.reads() - r);
    assert!(w <= MOST_WRITES && r <= MOST_READS, "{what}: {w} sectors written, {r} reads in one request");
    out
}

/// Asks until it is done, each time within a request's share: how many parts it took before that.
fn all<T>(disk: &Disk, what: &str, mut f: impl FnMut() -> Result<T, FsError>) -> (Result<T, FsError>, usize) {
    for parts in 0..1000 {
        match short(disk, what, &mut f) {
            Err(FsError::InProgress) => {}
            done => return (done, parts),
        }
    }
    panic!("{what} never ends");
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 8) as u8 ^ (i >> 16) as u8).collect()
}

fn put(v: &mut Lfs<'_>, cap: &Capability, path: &str, data: &[u8]) {
    let h = v.open(cap, path, OpenMode::Create).unwrap();
    for part in data.chunks(1024) {
        assert_eq!(v.write(cap, h, part), Ok(part.len()));
    }
    v.close(cap, h).unwrap();
}

fn get(v: &mut Lfs<'_>, cap: &Capability, path: &str) -> Vec<u8> {
    let h = v.open(cap, path, OpenMode::Read).unwrap();
    let (mut out, mut buf) = (Vec::new(), [0; 1000]);
    loop {
        match v.read(cap, h, &mut buf).unwrap() {
            0 => break,
            n => out.extend_from_slice(&buf[..n]),
        }
    }
    v.close(cap, h).unwrap();
    out
}

fn volume(sectors: usize) -> Disk {
    let disk = Disk::blank(sectors);
    format_lfs(disk.clone()).unwrap();
    disk
}

fn with<T>(disk: &Disk, f: impl FnOnce(&mut Lfs<'_>, &Capability) -> T) -> T {
    let mut token = LfsToken::new();
    let mut v = Lfs::mount(disk.clone(), &mut token).unwrap();
    let cap = v.grant("/", Rights::READ_WRITE).unwrap();
    f(&mut v, &cap)
}

#[test]
fn whatever_ends_the_writing_is_done_in_parts() {
    const LEN: usize = 1 << 20;
    let parts = LEN / COPY_MAX as usize - 1;
    for what in ["sync", "close", "seek", "read", "write after a part"] {
        let disk = volume(16 * 1024);
        with(&disk, |v, cap| {
            let mut want = pattern(LEN, 1);
            put(v, cap, "/f", &want);
            let h = v.open(cap, "/f", OpenMode::Update).unwrap();
            short(&disk, "write", || v.write(cap, h, b"new")).unwrap();
            want[..3].copy_from_slice(b"new");
            let took = match what {
                "sync" => all(&disk, what, || v.sync_as(cap)).1,
                "close" => all(&disk, what, || v.close(cap, h)).1,
                "seek" => {
                    let (at, took) = all(&disk, what, || v.seek(cap, h, SeekFrom::End(-1)));
                    assert_eq!(at, Ok(LEN as u64 - 1));
                    took
                }
                "read" => {
                    let mut buf = [0; 8];
                    let (n, took) = all(&disk, what, || v.read(cap, h, &mut buf));
                    assert_eq!((n, &buf[..]), (Ok(8), &want[3..11]));
                    took
                }
                _ => {
                    assert_eq!(v.sync_as(cap), Err(FsError::InProgress));
                    let (n, took) = all(&disk, what, || v.write(cap, h, b"er"));
                    assert_eq!(n, Ok(2), "it lands behind the first one");
                    want[3..5].copy_from_slice(b"er");
                    took + 1
                }
            };
            assert_eq!(took, parts, "{what}");
            if what != "close" {
                all(&disk, what, || v.close(cap, h)).0.unwrap();
            }
            assert!(get(v, cap, "/f") == want, "{what}");
        });
    }
}

#[test]
fn short_files_and_plain_writing_are_done_at_once() {
    let disk = volume(16 * 1024);
    with(&disk, |v, cap| {
        // up to the limit nothing changes for the caller
        let mut want = pattern(COPY_MAX as usize + 1, 1);
        put(v, cap, "/f", &want);
        let h = v.open(cap, "/f", OpenMode::Update).unwrap();
        v.write(cap, h, b"x").unwrap();
        want[0] = b'x';
        assert_eq!(short(&disk, "close", || v.close(cap, h)), Ok(()));
        assert!(get(v, cap, "/f") == want);
        // a long file rewritten from its start to its end, asking where it is on the way: nothing to copy at any time
        let (old, new) = (pattern(1 << 20, 2), pattern(1 << 20, 3));
        put(v, cap, "/g", &old);
        let h = v.open(cap, "/g", OpenMode::Update).unwrap();
        for (i, part) in new.chunks(1024).enumerate() {
            let at = (i * 1024) as u64;
            assert_eq!(short(&disk, "seek", || v.seek(cap, h, SeekFrom::Current(0))), Ok(at));
            assert_eq!(short(&disk, "seek", || v.seek(cap, h, SeekFrom::Start(at))), Ok(at));
            assert_eq!(short(&disk, "write", || v.write(cap, h, part)), Ok(1024));
        }
        assert_eq!(short(&disk, "close", || v.close(cap, h)), Ok(()));
        assert!(get(v, cap, "/g") == new);
    });
}

/// Another file made in between does not make a writer in the middle of its own pay for a copy.
#[test]
fn a_write_goes_on_while_others_make_files() {
    let disk = volume(16 * 1024);
    with(&disk, |v, cap| {
        let mut want = pattern(1 << 20, 1);
        put(v, cap, "/f", &want);
        let h = v.open(cap, "/f", OpenMode::Update).unwrap();
        for i in 0..20 {
            assert_eq!(short(&disk, "write", || v.write(cap, h, &[i; 100])), Ok(100));
            want[usize::from(i) * 100..][..100].fill(i);
            put(v, cap, "/other", &[i; 300]);
        }
        all(&disk, "close", || v.close(cap, h)).0.unwrap();
        assert!(get(v, cap, "/f") == want);
    });
}

#[test]
fn nobody_waits_for_the_unfinished_file_of_another() {
    let disk = volume(16 * 1024);
    with(&disk, |v, cap| {
        put(v, cap, "/f", &pattern(1 << 20, 1));
        v.mkdir(cap, "/b").unwrap();
        let other = v.grant("/b", Rights::READ_WRITE).unwrap();
        let h = v.open(cap, "/f", OpenMode::Update).unwrap();
        v.write(cap, h, b"x").unwrap();
        assert_eq!(v.close(cap, h), Err(FsError::InProgress));
        // a small file from start to end, durable, between two parts of the long one
        let small = v.open(&other, "/b/s", OpenMode::Create).unwrap();
        v.write(&other, small, b"small").unwrap();
        assert_eq!(short(&disk, "sync", || v.sync_as(&other)), Ok(()));
        let after_cut = disk.fork();
        assert_eq!(with(&after_cut, |v, cap| get(v, cap, "/b/s")), b"small");
        v.close(&other, small).unwrap();
        all(&disk, "close", || v.close(cap, h)).0.unwrap();
    });
}

/// Two files of one app, each just short enough: a sync takes them one after the other.
#[test]
fn a_sync_adds_up_the_files_it_finishes() {
    let disk = volume(16 * 1024);
    with(&disk, |v, cap| {
        let len = COPY_MAX as usize - 5000;
        let files = ["/a", "/b", "/c"].map(|p| {
            put(v, cap, p, &pattern(len, 1));
            let h = v.open(cap, p, OpenMode::Update).unwrap();
            v.write(cap, h, b"x").unwrap();
            h
        });
        let (done, parts) = all(&disk, "sync", || v.sync_as(cap));
        assert_eq!((done, parts), (Ok(()), 2));
        for h in files {
            assert_eq!(short(&disk, "close", || v.close(cap, h)), Ok(()));
        }
    });
}

#[test]
fn an_app_that_ends_leaves_a_long_file_as_its_last_sync() {
    let disk = volume(16 * 1024);
    with(&disk, |v, cap| {
        let (long, short_one) = (pattern(1 << 20, 1), pattern(5000, 2));
        put(v, cap, "/long", &long);
        put(v, cap, "/short", &short_one);
        let app = v.grant("/", Rights::READ_WRITE).unwrap();
        for p in ["/long", "/short"] {
            let h = v.open(&app, p, OpenMode::Update).unwrap();
            v.write(&app, h, b"x").unwrap();
        }
        // it was in the middle of a sync, too
        assert_eq!(v.sync_as(&app), Err(FsError::InProgress));
        assert_eq!(short(&disk, "end", || v.revoke(app)), Err(FsError::InProgress), "said, not silent");
        assert!(get(v, cap, "/long") == long);
        assert_eq!(get(v, cap, "/short")[..2], [b'x', short_one[1]], "a short one is finished as before");
        // both slots are free again, and so are the blocks of the copy
        for i in 0..4 {
            v.open(cap, "/long", OpenMode::Read).unwrap_or_else(|e| panic!("slot {i}: {e:?}"));
        }
    });
}

/// A power-off waits a few seconds and no longer: a long copy does not take the short files with it.
#[test]
fn a_sync_of_everything_finishes_the_short_files_first() {
    let disk = volume(16 * 1024);
    with(&disk, |v, cap| {
        put(v, cap, "/long", &pattern(1 << 20, 1));
        put(v, cap, "/short", b"old");
        // the long one was opened first
        for p in ["/long", "/short"] {
            let h = v.open(cap, p, OpenMode::Update).unwrap();
            v.write(cap, h, b"new").unwrap();
        }
        // the power goes in the middle of the copy
        disk.cut_after(disk.writes() + 1000);
        assert!(v.sync().is_err());
        let after = disk.fork();
        with(&after, |v, cap| {
            assert_eq!(get(v, cap, "/short"), b"new");
            assert!(get(v, cap, "/long") == pattern(1 << 20, 1), "the long one as it was");
        });
    });
}

/// One file that cannot be written does not keep the next one from the card.
#[test]
fn a_sync_of_everything_goes_on_after_an_error() {
    let disk = volume(4096);
    with(&disk, |v, cap| {
        for p in ["/a", "/b"] {
            put(v, cap, p, &pattern(9000, 1));
        }
        for p in ["/a", "/b"] {
            let h = v.open(cap, p, OpenMode::Update).unwrap();
            v.write(cap, h, b"new").unwrap();
        }
        disk.fail_read(disk.reads() + 1);
        assert_eq!(v.sync(), Err(FsError::Io), "the answer is the first error");
        with(&disk.fork(), |v, cap| {
            assert_eq!(get(v, cap, "/a"), pattern(9000, 1));
            assert_eq!(get(v, cap, "/b")[..3], *b"new");
        });
    });
}

/// Nor does it when the volume is given back.
#[test]
fn an_unmount_goes_on_after_an_error() {
    let disk = volume(4096);
    let mut token = LfsToken::new();
    let mut v = Lfs::mount(disk.clone(), &mut token).unwrap();
    let cap = v.grant("/", Rights::READ_WRITE).unwrap();
    for p in ["/a", "/b"] {
        put(&mut v, &cap, p, &pattern(9000, 1));
        let h = v.open(&cap, p, OpenMode::Update).unwrap();
        v.write(&cap, h, b"new").unwrap();
    }
    disk.fail_read(disk.reads() + 1);
    let a = if v.unmount().is_ok() { *b"new" } else { pattern(3, 1).try_into().unwrap() };
    with(&disk.fork(), |v, cap| {
        assert_eq!(get(v, cap, "/b")[..3], *b"new", "the one that could be written");
        assert_eq!(get(v, cap, "/a")[..3], a, "as the unmount said");
    });
}

/// The power goes at any write of a copy in parts, or after any of its requests: the file is the old one or the new one.
#[test]
fn a_power_cut_between_or_inside_the_parts_leaves_the_old_file_or_the_new_one() {
    let base = volume(4096);
    let old = pattern(300_000, 1);
    let mut new = old.clone();
    new[70_000..70_700].fill(0x5A);
    with(&base, |v, cap| put(v, cap, "/f", &old));
    // the parts it took; stops at the first error (the cut) or after `stop` requests of the close
    let run = |disk: &Disk, stop: usize| {
        with(disk, |v, cap| {
            let h = v.open(cap, "/f", OpenMode::Update)?;
            v.seek(cap, h, SeekFrom::Start(70_000))?;
            v.write(cap, h, &[0x5A; 700])?;
            for parts in 0..stop {
                match v.close(cap, h) {
                    Err(FsError::InProgress) => {}
                    done => return done.map(|()| parts),
                }
            }
            Ok(stop)
        })
    };
    let look = |disk: &Disk, what: &str| {
        let got = with(&disk.fork(), |v, cap| get(v, cap, "/f"));
        assert!(got == old || got == new, "{what}: neither the old nor the new file");
        got == new
    };
    let clean = base.fork();
    let parts = run(&clean, usize::MAX).unwrap();
    assert_eq!(parts, 3);
    assert!(look(&clean, "no cut"));
    for stop in 0..=parts {
        let disk = base.fork();
        run(&disk, stop).unwrap();
        assert!(!look(&disk, "between requests"), "nothing is published before the last request");
    }
    let mut published = 0;
    for n in 0..clean.writes() {
        for torn in [false, true] {
            let disk = base.fork();
            if torn {
                disk.tear_at(n)
            } else {
                disk.cut_after(n)
            }
            let _ = run(&disk, usize::MAX);
            published += usize::from(look(&disk, &std::format!("write {n}, torn {torn}")));
        }
    }
    assert!(published < 10, "{published}: the new file shows only from the last writes on");
}

/// A read that fails once inside a part: the request says so, and the same request then ends with the right file.
#[test]
fn a_part_that_failed_is_gone_on_with() {
    let disk = volume(4096);
    with(&disk, |v, cap| {
        let mut want = pattern(300_000, 1);
        put(v, cap, "/f", &want);
        let h = v.open(cap, "/f", OpenMode::Update).unwrap();
        v.write(cap, h, b"x").unwrap();
        want[0] = b'x';
        disk.fail_read(disk.reads() + 20);
        assert_eq!(v.sync_as(cap), Err(FsError::Io));
        all(&disk, "sync", || v.sync_as(cap)).0.unwrap();
        v.close(cap, h).unwrap();
        assert!(get(v, cap, "/f") == want);
    });
}

/// Three handles on two files and a third file that comes and goes, in any order, with every answer checked against plain
/// arrays and every request against its share.
#[test]
fn any_mix_of_requests_keeps_every_byte() {
    for seed in 1..=6u64 {
        let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed);
        let mut next = move |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 20) as usize % n
        };
        // so large that the engine looks for free blocks once, at the start: that walk is not the subject here
        let disk = volume(256 * 1024);
        with(&disk, |v, cap| {
            assert_eq!(v.idle_step(), Ok(true));
            let paths = ["/a", "/b"];
            let mut want: [Vec<u8>; 2] = [pattern(400_000, 1), pattern(150_000, 2)];
            let mut open: [Option<(FileHandle, usize)>; 2] = [None; 2];
            (0..2).for_each(|i| put(v, cap, paths[i], &want[i]));
            let mut parts = 0;
            for _ in 0..250 {
                let i = next(2);
                let Some((h, at)) = open[i] else {
                    open[i] = Some((v.open(cap, paths[i], OpenMode::Update).unwrap(), 0));
                    continue;
                };
                let data = pattern(1 + next(3000), next(256) as u8);
                match next(10) {
                    0..=3 => {
                        // a part of something else may have been done on this handle: then the write waits, too
                        match short(&disk, "write", || v.write(cap, h, &data)) {
                            Err(FsError::InProgress) => parts += 1,
                            n => {
                                assert_eq!(n, Ok(data.len()));
                                let end = at + data.len();
                                let len = want[i].len().max(end);
                                want[i].resize(len, 0);
                                want[i][at..end].copy_from_slice(&data);
                                open[i] = Some((h, end));
                            }
                        }
                    }
                    4..=5 => {
                        let to = next(want[i].len() + 2000);
                        match short(&disk, "seek", || v.seek(cap, h, SeekFrom::Start(to as u64))) {
                            Err(FsError::InProgress) => parts += 1,
                            n => {
                                assert_eq!(n, Ok(to as u64));
                                open[i] = Some((h, to));
                            }
                        }
                    }
                    6 => {
                        let mut buf = [0; 500];
                        match short(&disk, "read", || v.read(cap, h, &mut buf)) {
                            Err(FsError::InProgress) => parts += 1,
                            n => {
                                let n = n.unwrap();
                                let left = want[i].get(at..).unwrap_or(&[]);
                                assert_eq!(n, left.len().min(500));
                                assert!(buf[..n] == left[..n], "seed {seed}");
                                open[i] = Some((h, at + n));
                            }
                        }
                    }
                    7 => parts += usize::from(short(&disk, "sync", || v.sync_as(cap)) == Err(FsError::InProgress)),
                    8 => match short(&disk, "close", || v.close(cap, h)) {
                        Err(FsError::InProgress) => parts += 1,
                        done => {
                            done.unwrap();
                            open[i] = None;
                            assert!(get(v, cap, paths[i]) == want[i], "seed {seed}: {}", paths[i]);
                        }
                    },
                    _ => {
                        put(v, cap, "/c", &data);
                        assert!(get(v, cap, "/c") == data);
                        v.remove(cap, "/c").unwrap();
                    }
                }
            }
            assert!(parts > 20, "seed {seed}: {parts} parts");
            for (h, _) in open.into_iter().flatten() {
                all(&disk, "close", || v.close(cap, h)).0.unwrap();
            }
            for i in 0..2 {
                assert!(get(v, cap, paths[i]) == want[i], "seed {seed}: {} at the end", paths[i]);
            }
        });
        let after = disk.fork();
        with(&after, |v, _| assert!(v.check(true).clean(), "seed {seed}"));
    }
}
