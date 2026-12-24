use super::*;
use crate::dir::{Attr, Src};
use crate::tag::{Tag, DIRSTRUCT};
use crate::{ram::RamStorage, FileId, Filesystem, OpenFlags, Volume};
use std::{format, string::String, vec::Vec};

/// The geometry of the badge in small: a cache without room for the map, and a map that covers a quarter of the volume.
type Ram<'a> = RamStorage<'a, 512, 64, 64, 64, 64, 0>;
type Vol<'a> = Volume<'a, Ram<'a>, 3>;
const BLOCKS: usize = 2048;

fn volume(image: &mut [u8]) -> Vol<'_> {
    let mut ram = Ram::new(image);
    Filesystem::<_>::format(&mut ram).unwrap();
    Vol::mount(ram).unwrap()
}

fn used(v: &mut Vol<'_>) -> Vec<bool> {
    let mut used = std::vec![false; v.fs.dev.block_count as usize];
    v.visit_blocks(&mut |block| used[block as usize] = true).unwrap();
    used
}

/// What must hold between any two calls: no block that the map or the allocator calls free is in use.
fn free_is_free(v: &mut Vol<'_>) -> Vec<bool> {
    let used = used(v);
    let (s, la) = (&v.fs.search, &v.fs.la);
    if s.stage == Stage::Ready {
        let is_used = |from: u32, i: u32| used[(from + i) as usize % used.len()];
        let free = (s.at..s.size).filter(|&i| s.word(i) & 1 == 0);
        assert_eq!(free.clone().count() as u32, s.left);
        free.for_each(|i| assert!(!is_used(s.start, i), "free in the map: {}", s.start + i));
        let free = (0..la.size).filter(|&i| la.next.rotate_right(i) & 1 == 0);
        free.for_each(|i| assert!(!is_used(la.start, i), "free in the window: {}", la.start + i));
    }
    used
}

/// A step; when it was the last one the map is what one look at everything finds.
fn step(v: &mut Vol<'_>, reads: u32) -> bool {
    let walked = matches!(v.fs.search.stage, Stage::Walking(_));
    let through = v.search_step(reads).unwrap();
    if walked && through {
        let used = free_is_free(v);
        let s = &v.fs.search;
        (0..s.size).for_each(|i| assert_eq!(s.word(i) & 1 != 0, used[(s.start + i) as usize % BLOCKS], "{i}"));
    }
    through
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

/// The files as they must be, and the ones that are open: their name, their content when they close, blocks they hold.
#[derive(Default)]
struct Model {
    files: Vec<(String, Vec<u8>)>,
    open: Vec<(FileId, String, Vec<u8>)>,
}

impl Model {
    fn drop_file(&mut self, name: &str) {
        self.files.retain(|f| f.0 != name);
    }

    /// Any change. What a volume without room refuses leaves the file as it was.
    fn change(&mut self, v: &mut Vol<'_>, n: usize, dice: &mut Dice) {
        let bytes = |len: usize| (0..len).map(|i| (i * 7 + n) as u8).collect::<Vec<u8>>();
        match dice.next(8) {
            0 if !self.files.is_empty() => {
                let i = dice.next(self.files.len());
                if self.open.iter().any(|o| o.1 == self.files[i].0) { return; }
                match v.remove(self.files[i].0.as_bytes()) {
                    Err(Error::NoSpace) => {}
                    r => r.map(|()| drop(self.files.swap_remove(i))).unwrap(),
                }
            }
            2 if !self.files.is_empty() => {
                let i = dice.next(self.files.len());
                if self.open.iter().any(|o| o.1 == self.files[i].0) { return; }
                let new = format!("/d{}/r{n}", dice.next(3));
                match v.rename(self.files[i].0.as_bytes(), new.as_bytes()) {
                    Err(Error::NoSpace) => {}
                    r => r.map(|()| self.files[i].0 = new).unwrap(),
                }
            }
            3 if self.open.len() < 2 => {
                let name = format!("/d{}/w{n}", dice.next(3));
                let Ok(f) = v.open(name.as_bytes(), OpenFlags::WRITE | OpenFlags::CREATE) else { return };
                self.files.push((name.clone(), Vec::new()));
                self.open.push((f, name, Vec::new()));
            }
            4 | 5 if !self.open.is_empty() => {
                let i = dice.next(self.open.len());
                let data = bytes([30, 700, 20_000][dice.next(3)]);
                if v.write(self.open[i].0, &data).is_ok() { return self.open[i].2.extend(data); }
                let (f, name, _) = self.open.swap_remove(i);
                v.abandon(f).unwrap();
                self.drop_file(&name);
            }
            6 if !self.open.is_empty() => {
                let (f, name, data) = self.open.swap_remove(dice.next(self.open.len()));
                let kept = dice.next(3) > 0 && v.sync_file(f).is_ok();
                v.abandon(f).unwrap();
                self.drop_file(&name);
                if kept { self.files.push((name, data)); }
            }
            _ => {
                let (name, data) = (format!("/d{}/f{n}", dice.next(3)), bytes(dice.next(30_000)));
                let Ok(f) = v.open(name.as_bytes(), OpenFlags::WRITE | OpenFlags::CREATE) else { return };
                let wrote = v.write(f, &data).is_ok();
                if v.close(f).is_ok() && wrote { self.files.push((name, data)); }
            }
        }
    }

    fn check(&self, v: &mut Vol<'_>) {
        for (name, data) in self.files.iter().filter(|f| !self.open.iter().any(|o| o.1 == f.0)) {
            let f = v.open(name.as_bytes(), OpenFlags::READ).unwrap();
            let mut got = std::vec![0; data.len() + 1];
            assert_eq!(v.read(f, &mut got), Ok(data.len()), "{name}");
            v.close(f).unwrap();
            assert!(got[..data.len()] == data[..], "{name}");
        }
    }
}

/// Steps of any length between changes of every kind, with files open over them: blocks come from a map, from a walk that
/// was given up and from one in one go, on volumes that get full, and no block in use is among them.
#[test]
fn no_block_in_use_is_ever_handed_out() {
    let (mut through, mut given_up, mut full) = (0, 0, 0);
    for seed in 1..=4 {
        let mut image = std::vec![0u8; 512 * BLOCKS];
        let mut v = volume(&mut image);
        let mut dice = Dice(0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed));
        (0..3).for_each(|d| v.mkdir(format!("/d{d}").as_bytes()).unwrap());
        let mut m = Model::default();
        // how often a step comes, by seed: from one for each change to a whole search between two
        let steps = [2, 8, 40, 200][seed as usize % 4];
        for n in 0..600 {
            m.change(&mut v, n, &mut dice);
            let used = free_is_free(&mut v);
            full += u32::from(used.iter().filter(|u| !**u).count() < 32);
            // as a change does that waits
            if dice.next(10) == 0 {
                while !step(&mut v, 16) {}
                through += 1;
            }
            for _ in 0..dice.next(steps + 1) {
                let stamp = v.fs.search.stamp;
                let walks = matches!(v.fs.search.stage, Stage::Walking(_));
                let reads = 1 + dice.next(20) as u32;
                step(&mut v, reads);
                given_up += u32::from(walks && v.fs.search.stamp != stamp);
            }
            if n % 200 == 0 { m.check(&mut v); }
            if dice.next(300) == 0 && m.open.is_empty() {
                v.remount().unwrap();
                assert_eq!(v.free_map(), FreeMap::Missing, "a mount begins without a map");
            }
        }
        m.check(&mut v);
    }
    std::println!("{through} walks through, {given_up} begun again, {full} changes with the volume full");
    assert!(through > 100 && given_up > 100 && full > 100, "{through} {given_up} {full}");
}

fn put(v: &mut Vol<'_>, name: &str, len: usize) -> Result<()> {
    let f = v.open(name.as_bytes(), OpenFlags::WRITE | OpenFlags::CREATE)?;
    let r = v.write(f, &std::vec![5; len]);
    r.map(drop).and(v.close(f))
}

/// With holes all over the volume, the map says where they are for as long as there are any in it: no change looks at the
/// whole volume.
#[test]
fn a_search_serves_until_its_blocks_are_used_up() {
    let mut image = std::vec![0u8; 512 * BLOCKS];
    let mut v = volume(&mut image);
    (0..35).for_each(|d| v.mkdir(format!("/d{d}").as_bytes()).unwrap());
    (0..350).for_each(|i| put(&mut v, &format!("/d{}/f{i}", i % 35), 1500).unwrap());
    (0..350).step_by(2).for_each(|i| v.remove(format!("/d{}/f{i}", i % 35).as_bytes()).unwrap());
    let mut waits = 0;
    for i in 0..400 {
        while v.free_map() == FreeMap::Missing {
            v.search_step(8).unwrap();
            waits += 1;
        }
        let map = |v: &Vol<'_>| (v.fs.search.start, v.fs.search.found);
        let before = map(&v);
        put(&mut v, "/new", 1500 + i % 7).unwrap();
        v.rename(b"/new", b"/saved").unwrap();
        assert_eq!(map(&v), before, "save {i}: a search in one go");
    }
    assert!(waits > 0);
}

/// The walk looks at the open files last, one after another. What a file takes after it was looked at makes the walk begin
/// again, although no directory changes.
#[test]
fn a_write_behind_the_walk_makes_it_begin_again() {
    let mut image = std::vec![0u8; 512 * BLOCKS];
    let mut v = volume(&mut image);
    let f = v.open(b"/f", OpenFlags::WRITE | OpenFlags::CREATE).unwrap();
    v.write(f, &[1; 20_000]).unwrap();
    v.fs.search.forget();
    while v.fs.search.walk.slot == 0 || v.fs.search.walk.chains[1].left == 0 {
        assert!(!v.search_step(1).unwrap());
    }
    let changes = v.fs.changes;
    v.write(f, &[2; 5000]).unwrap();
    assert_eq!(v.fs.changes, changes);
    while !v.search_step(1).unwrap() {}
    free_is_free(&mut v);
}

/// The steps go past a part of the volume with hardly a free block in it, so that the next changes need no search.
#[test]
fn a_search_goes_on_to_where_there_is_room() {
    let mut image = std::vec![0u8; 512 * BLOCKS];
    let mut v = volume(&mut image);
    v.mkdir(b"/d").unwrap();
    (0..13).for_each(|i| put(&mut v, &format!("/d/f{i}"), 50_000).unwrap());
    (0..10).for_each(|i| put(&mut v, &format!("/d/g{i}"), 300).unwrap());
    let used = used(&mut v);
    let at = (0..BLOCKS - 512).find(|&i| (1..LOW as usize).contains(&used[i..i + 512].iter().filter(|u| !**u).count()));
    v.fs.la.start = at.unwrap() as u32;
    v.fs.alloc_drop();
    while !v.search_step(8).unwrap() {}
    assert!(v.fs.search.found >= LOW, "{}", v.fs.search.found);
}

/// A full volume: the search ends, what needs a block hears that there is none without another one, and what comes free is
/// found.
#[test]
fn a_full_volume_is_searched_once() {
    let mut image = std::vec![0u8; 512 * BLOCKS];
    let mut v = volume(&mut image);
    v.mkdir(b"/d").unwrap();
    put(&mut v, "/first", 20_000).unwrap();
    let mut n = 0;
    while put(&mut v, &format!("/d/f{n}"), 30_000).is_ok() { n += 1; }
    while put(&mut v, &format!("/d/g{n}"), 300).is_ok() { n += 1; }
    while !v.search_step(8).unwrap() {}
    assert_eq!((v.free_map(), v.fs.search.left), (FreeMap::Known, 0));
    let f = v.open(b"/first", OpenFlags::WRITE).unwrap();
    let reads = v.storage_mut().stats.reads;
    assert_eq!(v.write(f, &[1; 9000]), Err(Error::NoSpace));
    assert!(v.storage_mut().stats.reads - reads < 10, "no search for what is known");
    v.abandon(f).unwrap();
    v.remove(b"/d/f0").unwrap();
    assert_eq!(v.free_map(), FreeMap::Stale);
    while !v.search_step(8).unwrap() {}
    assert!(v.fs.search.left >= 58, "{}", v.fs.search.left);
    put(&mut v, "/d/f0", 25_000).unwrap();
}

/// Blocks that only an open file held come free without a word in any directory: "none" is not believed then.
#[test]
fn what_an_open_file_held_is_found_on_a_full_volume() {
    let mut image = std::vec![0u8; 512 * BLOCKS];
    let mut v = volume(&mut image);
    put(&mut v, "/old", 300).unwrap();
    let f = v.open(b"/big", OpenFlags::WRITE | OpenFlags::CREATE).unwrap();
    while v.write(f, &[1; 512]).is_ok() {}
    while !v.search_step(8).unwrap() {}
    let stamp = v.fs.stamp();
    v.abandon(f).unwrap();
    assert_eq!(v.fs.stamp(), stamp);
    let old = v.open(b"/old", OpenFlags::WRITE).unwrap();
    assert_eq!(v.write(old, &[2; 9000]), Ok(9000));
    v.close(old).unwrap();
}

/// A volume of `blocks` without room but for `spare` bytes, a map of it that begins at `start`, and then a large file that
/// goes. What the map says of that one's blocks is not true any more.
fn with_an_old_map(image: &mut [u8], spare: usize, start: u32) -> Vol<'_> {
    let mut v = volume(image);
    v.mkdir(b"/d").unwrap();
    [("/spare", spare), ("/between", 25_000), ("/big", 60_000)].iter().for_each(|f| put(&mut v, f.0, f.1).unwrap());
    let mut n = 0;
    for len in [30_000, 300] {
        while put(&mut v, &format!("/d/f{n}"), len).is_ok() { n += 1; }
        v.remove(format!("/d/f{n}").as_bytes()).unwrap();
        n += 1;
    }
    v.remove(b"/spare").unwrap();
    v.fs.la.start = start;
    v.fs.alloc_drop();
    while !v.search_step(8).unwrap() {}
    v.remove(b"/big").unwrap();
    v
}

/// "No space" is said only when there is none: a file that needs more than the few blocks that the map has left gets the
/// ones that came free since, wherever they lie.
#[test]
fn what_came_free_behind_the_map_is_room() {
    let mut old = 0;
    for start in (0..500).step_by(20) {
        let mut image = std::vec![0u8; 512 * 500];
        let mut v = with_an_old_map(&mut image, 7_000, start);
        if v.free_map() != FreeMap::Known { continue; }
        old += 1;
        assert_eq!(put(&mut v, "/new", 30_000), Ok(()), "from {start}");
    }
    assert!(old > 5, "{old}");
}

/// From one checkpoint to the next every free block comes once: none twice, although nothing refers to those that came
/// already, and none is left out when the map had few.
#[test]
fn an_operation_gets_every_free_block_once() {
    for (blocks, spare) in [(500, 400), (500, 1500), (500, 9000), (BLOCKS, 1500)] {
        for start in (0..blocks).step_by(blocks / 20) {
            let mut image = std::vec![0u8; 512 * blocks];
            let mut v = with_an_old_map(&mut image, spare, start as u32);
            let known = v.fs.search.left + v.fs.la.free();
            let used = used(&mut v);
            let free = used.iter().filter(|u| !**u).count();
            v.fs.alloc_ckpoint();
            let mut got = std::vec![false; blocks];
            let mut n = 0;
            while let Ok(block) = v.fs.alloc() {
                assert!(!used[block as usize], "in use: {block}");
                assert!(!core::mem::replace(&mut got[block as usize], true), "{blocks}, {spare}, {start}: {block} twice");
                n += 1;
            }
            assert!(n == free || known as usize > TAKEN && n >= known as usize, "{blocks}, {spare}, {start}: {n} of {free}");
        }
    }
}

/// The only free block of the volume, taken for a pair that needs two, is there for whatever comes instead.
#[test]
fn a_block_that_was_given_back_is_handed_out_again() {
    let mut image = std::vec![0u8; 512 * 500];
    let mut v = with_an_old_map(&mut image, 400, 0);
    v.fs.alloc_ckpoint();
    let free = used(&mut v).iter().filter(|u| !**u).count();
    // all but one have an owner that is no file
    let f = v.open(b"/d/last", OpenFlags::WRITE | OpenFlags::CREATE).unwrap();
    for _ in 1..free { v.write(f, &[1; 504]).unwrap(); }
    while used(&mut v).iter().filter(|u| !**u).count() > 1 { v.write(f, &[1; 100]).unwrap(); }
    let only = used(&mut v).iter().position(|u| !*u).unwrap() as u32;
    v.fs.alloc_ckpoint();
    assert_eq!(v.fs.dir_alloc(&mut MDir::NULL.clone()), Err(Error::NoSpace));
    assert_eq!(v.fs.alloc(), Ok(only));
}

/// A power cut while a folder moves to another pair can leave a pair that only the folder's entry names. It is in use.
#[test]
fn a_pair_that_only_an_entry_names_is_in_use() {
    let mut image = std::vec![0u8; 512 * BLOCKS];
    let mut v = volume(&mut image);
    v.mkdir(b"/d").unwrap();
    let from_the_start = |v: &mut Vol<'_>| {
        v.fs.la.start = 0;
        v.fs.alloc_drop();
    };
    from_the_start(&mut v);
    let mut moved = MDir::NULL;
    v.fs.dir_alloc(&mut moved).unwrap();
    v.fs.commit(&mut moved, &[]).unwrap();
    let (mut root, at) = (MDir::NULL, v.fs.root);
    v.fs.fetch(&mut root, at).unwrap();
    // entry 0 is the superblock's
    v.fs.commit(&mut root, &[Attr::new(Tag::new(DIRSTRUCT, 1, 8), Src::Pair(moved.pair))]).unwrap();
    // a map of the part that the pair lies in
    from_the_start(&mut v);
    while !step(&mut v, 8) {}
    let map = &v.fs.search;
    assert!(moved.pair.iter().all(|&block| block < map.size && map.word(block) & 1 != 0));
}

/// A search inside an operation may look before that operation gives blocks back: it is no proof that there are none after it.
#[test]
fn a_search_inside_an_operation_does_not_settle_that_there_is_no_room() {
    let mut image = std::vec![0u8; 512 * 500];
    let mut v = with_an_old_map(&mut image, 400, 0);
    let f = v.open(b"/d/last", OpenFlags::WRITE | OpenFlags::CREATE).unwrap();
    while v.write(f, &[1; 504]).is_ok() {}
    v.fs.alloc_drop();
    assert_eq!(v.fs.alloc(), Err(Error::NoSpace));
    assert_eq!((v.free_map(), v.fs.none_free()), (FreeMap::Stale, 0));
}
