//! Life on a system volume whose changes wait for the search for free blocks (#982), as the server lets them wait: nearly
//! full, with quiet moments in between, and with writes that fail although they landed, in whole or in part.

use super::disk::Disk;
use super::lfs_count::{filled, STEP};
use crate::backend::Backend;
use crate::lfs::LfsFile;
use crate::{BlockDevice, FsError, LfsBackend, LfsToken, OpenMode, SeekFrom};
use std::string::{String, ToString};
use std::vec::Vec;
use std::{format, vec};

type B<'m, D> = LfsBackend<'m, D, 4>;
/// 2 MiB: less than one map covers.
const SECTORS: usize = 4096;

fn wait<D: BlockDevice + 'static>(b: &mut B<'_, D>) {
    let mut steps = 0;
    while b.must_wait("/", true) {
        let _ = b.search_step();
        steps += 1;
        assert!(steps < 100_000);
    }
}

fn quiet<D: BlockDevice + 'static>(b: &mut B<'_, D>) {
    while b.idle_step().unwrap_or(false) {}
}

/// Every write waits, as each is a request of its own.
fn save<D: BlockDevice + 'static>(b: &mut B<'_, D>, path: &str, data: &[u8]) -> Result<(), FsError> {
    wait(b);
    let f = b.open(path, OpenMode::Create)?;
    for part in data.chunks(4000) {
        wait(b);
        if let Err(e) = b.write(&f, part) {
            let _ = b.abandon(f);
            return Err(e);
        }
    }
    wait(b);
    b.close(f)
}

fn read(b: &mut B<'_, Disk>, path: &str) -> Result<Vec<u8>, FsError> {
    let f = b.open(path, OpenMode::Read)?;
    let mut out = vec![0u8; 200_000];
    let r = b.read(&f, &mut out);
    b.close(f)?;
    out.truncate(r?);
    Ok(out)
}

/// The content of file `i`: each byte follows from the first one.
fn body(i: usize, len: usize) -> Vec<u8> {
    (0..len).map(|k| (k * 31 + i * 7 + k / 251) as u8).collect()
}

fn volume() -> Disk {
    let d = Disk::blank(SECTORS);
    crate::format_lfs(d.clone()).unwrap();
    d
}

/// Files in `/s` until nothing fits any more, not even a small one.
fn fill<D: BlockDevice + 'static>(b: &mut B<'_, D>) {
    let mut n = 0;
    for len in [40_000, 3_500] {
        while save(b, &format!("/s/x{n}"), &body(3, len)).is_ok() {
            n += 1;
        }
        let _ = b.remove(&format!("/s/x{n}"));
        n += 1;
    }
}

/// The last write of a rename lands and answers an error: until the next change, memory hides an entry that the card has. A
/// search in the quiet moment after it must not take the blocks of that file for free ones.
#[test]
fn a_rename_that_failed_after_it_landed_costs_no_other_file() {
    let full = volume();
    let mut token = LfsToken::new();
    let mut b = B::mount(full.clone(), &mut token).unwrap();
    ["/d", "/z", "/s"].iter().for_each(|d| b.mkdir(d).unwrap());
    (0..6).for_each(|i| save(&mut b, &format!("/d/f{i}"), &body(i, 40_000)).unwrap());
    fill(&mut b);
    b.unmount().unwrap();
    let mut failed = 0;
    for w in 0..12 {
        // a card that searches after the error, and one that has a map from before it
        for searched in [false, true] {
            let disk = full.fork();
            let mut token = LfsToken::new();
            let mut b = B::mount(disk.clone(), &mut token).unwrap();
            if searched {
                quiet(&mut b);
            }
            disk.no_answer_at(disk.writes() + w);
            failed += u32::from(b.rename("/d/f1", "/z/f1").is_err());
            quiet(&mut b);
            (0..8).for_each(|k| _ = save(&mut b, &format!("/n{k}"), &body(77, 8_000)));
            let _ = b.unmount();
            let mut b = B::mount(disk.clone(), &mut token).unwrap();
            for i in 0..6 {
                let got = match read(&mut b, &format!("/d/f{i}")) {
                    Err(FsError::NotFound) if i == 1 => read(&mut b, "/z/f1"),
                    r => r,
                };
                assert!(got == Ok(body(i, 40_000)), "write {w}, {searched}: f{i} is {:?}", got.map(|g| g.len()));
            }
        }
    }
    assert!(failed >= 4, "{failed}");
}

/// The first part of the volume is full, so the search goes on to the next one: in steps too, whoever waits for it.
#[test]
fn the_next_part_of_the_volume_is_searched_in_steps() {
    let dev = filled(400);
    let mut token = LfsToken::new();
    let mut b = B::mount(dev.clone(), &mut token).unwrap();
    let mut worst = 0;
    for i in 0..400 {
        wait(&mut b);
        let f = b.open("/note", OpenMode::Create).unwrap();
        for part in vec![1u8; 512 * 1024].chunks(4096) {
            wait(&mut b);
            let r = dev.calls();
            b.write(&f, part).unwrap();
            worst = worst.max(dev.calls() - r);
        }
        b.close(f).unwrap();
        if i % 2 == 0 {
            quiet(&mut b);
        }
    }
    assert!(worst <= STEP, "{worst} reads in one write");
}

/// One request that needs more than the few blocks that the map has left: the copy behind a write in the middle of a file, and
/// a job of the kernel, which waits once and then writes all of it. The large file that went made room.
#[test]
fn a_request_gets_the_room_that_a_removal_made() {
    for spare in (1..60).step_by(4) {
        let disk = volume();
        let mut token = LfsToken::new();
        let mut b = B::mount(disk.clone(), &mut token).unwrap();
        b.mkdir("/s").unwrap();
        for (path, len) in [("/spare", spare * 4000), ("/between", 160_000), ("/big", 400_000), ("/old", 60_000)] {
            save(&mut b, path, &body(2, len)).unwrap();
        }
        fill(&mut b);
        b.remove("/spare").unwrap();
        b.unmount().unwrap();
        for job in [false, true] {
            let mut token = LfsToken::new();
            let mut b = B::mount(disk.fork(), &mut token).unwrap();
            quiet(&mut b);
            b.remove("/big").unwrap();
            quiet(&mut b);
            wait(&mut b);
            let r = if job {
                let f = b.open("/new", OpenMode::Create).unwrap();
                body(4, 300_000).chunks(4096).try_for_each(|p| b.write(&f, p).map(drop)).and_then(|()| b.close(f))
            } else {
                let f = b.open("/old", OpenMode::Update).unwrap();
                b.seek(&f, SeekFrom::Start(100)).unwrap();
                b.write(&f, b"new").and_then(|_| b.close(f))
            };
            assert_eq!(r, Ok(()), "job {job}, {spare} blocks to spare");
        }
    }
}

struct Dice(u64);
impl Dice {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }
}

/// Any change to `/d0` to `/d3`; the files `k0` to `k4` in them stay.
fn change(b: &mut B<'_, Disk>, id: usize, dice: &mut Dice, held: &mut Vec<LfsFile>) -> Result<(), FsError> {
    let name = |dice: &mut Dice| format!("/d{}/s{}", dice.next(4), dice.next(12));
    let path = name(dice);
    match dice.next(9) {
        0..=2 => save(b, &path, &body(id, [300, 5_000, 30_000, 60_000][dice.next(4)])),
        3 => b.remove(&path),
        4 | 5 => b.rename(&path, &name(dice)),
        6 => b.mkdir(&format!("/d{}/m{}", dice.next(4), dice.next(6))),
        7 if held.len() < 2 => {
            let f = b.open(&path, OpenMode::Create)?;
            let r = b.write(&f, &body(id, 9_000));
            held.push(f);
            r.map(drop)
        }
        7 => {
            let f = held.swap_remove(0);
            if dice.next(2) == 0 {
                b.abandon(f)
            } else {
                b.close(f)
            }
        }
        _ => b.remove(&format!("/d{}/m{}", dice.next(4), dice.next(6))),
    }
}

/// Every file is whole, and none of those that were never changed is gone.
fn whole(b: &mut B<'_, Disk>, what: &str) {
    for d in 0..4 {
        let (mut names, mut at) = (Vec::<String>::new(), Some(0));
        while let Some(from) = at {
            let mut out = [crate::DirEntry::EMPTY; 8];
            let r = b.readdir(&format!("/d{d}"), from, &mut out).unwrap();
            let files = out[..r.count].iter().filter(|e| e.kind == crate::FileKind::File);
            names.extend(files.map(|e| e.name().to_string()));
            at = r.next;
        }
        (0..5).for_each(|k| assert!(names.contains(&format!("k{k}")), "{what}: d{d}/k{k} is gone"));
        for name in names {
            let got = read(b, &format!("/d{d}/{name}")).unwrap_or_else(|e| panic!("{what}: d{d}/{name}: {e:?}"));
            let ok = match name.strip_prefix('k') {
                Some(k) => got == body(d * 10 + k.parse::<usize>().unwrap(), 30_000),
                None => got.iter().enumerate().all(|(k, v)| *v == got[0].wrapping_add((k * 31 + k / 251) as u8)),
            };
            assert!(ok, "{what}: d{d}/{name}, {} bytes", got.len());
        }
    }
}

/// Changes of every kind on a nearly full volume, some with a write that fails and lands in part, and any number of quiet
/// steps in between; each life ends with or without an unmount.
#[test]
fn no_file_is_lost_when_writes_fail_between_the_steps() {
    let base = volume();
    let mut token = LfsToken::new();
    let mut b = B::mount(base.clone(), &mut token).unwrap();
    for d in 0..4 {
        b.mkdir(&format!("/d{d}")).unwrap();
        (0..5).for_each(|k| save(&mut b, &format!("/d{d}/k{k}"), &body(d * 10 + k, 30_000)).unwrap());
    }
    b.unmount().unwrap();
    let (mut failed, mut full) = (0, 0);
    for seed in 1..40 {
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed));
        let mut disk = base.fork();
        for life in 0..5 {
            let mut token = LfsToken::new();
            let mut b = B::mount(disk.clone(), &mut token).unwrap();
            if life == 0 {
                save(&mut b, "/ballast", &body(5, 4000 * (100 + dice.next(140)))).unwrap();
            }
            let mut held = Vec::new();
            for n in 0..60 {
                if dice.next(6) == 0 {
                    disk.fail_in_part_at(disk.writes() + dice.next(12), dice.0);
                }
                match change(&mut b, seed as usize * 1000 + life * 100 + n, &mut dice, &mut held) {
                    Err(FsError::NoSpace) => full += 1,
                    Err(FsError::Io) => failed += 1,
                    Err(FsError::Corrupt) => panic!("seed {seed}, life {life}, change {n}: corrupt"),
                    _ => {}
                }
                match dice.next(4) {
                    0 => quiet(&mut b),
                    1 => (0..dice.next(6)).for_each(|_| _ = b.idle_step()),
                    _ => {}
                }
            }
            if dice.next(2) == 0 {
                held.into_iter().for_each(|f| _ = b.abandon(f));
                let _ = b.unmount();
            }
            disk = disk.fork();
            let mut token = LfsToken::new();
            whole(&mut B::mount(disk.clone(), &mut token).unwrap(), &format!("seed {seed}, life {life}"));
        }
    }
    assert!(failed > 100 && full > 100, "{failed} {full}");
}
