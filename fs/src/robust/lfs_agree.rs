//! The count of the blocks in use from the files' sizes (#981) against LittleFS's own walk through every block: a mistake
//! in either half of the free room shows here.

use super::disk::Disk;
use super::lfs_big::Sparse;
use crate::backend::Backend;
use crate::lfs::LfsFile;
use crate::room::{DRIFT, TELL};
use crate::{BlockDevice, FsError, LfsBackend, LfsToken, OpenMode, SeekFrom};
use std::format;
use std::string::String;
use std::vec;
use std::vec::Vec;

const BLOCK: u64 = 4096;
type Lfs<'m, D> = LfsBackend<'m, D, 4>;

fn put<D: BlockDevice + 'static>(b: &mut Lfs<'_, D>, path: &str, len: usize) -> Result<(), FsError> {
    let h = b.open(path, OpenMode::Create)?;
    let w = vec![7u8; len].chunks(16 * 1024).try_for_each(|part| b.write(&h, part).map(drop));
    w.and(b.close(h))
}

/// What a new count says, which is what LittleFS's walk says.
fn agreed<D: BlockDevice + 'static>(b: &mut Lfs<'_, D>, what: &str) -> u64 {
    let count = b.recount();
    assert_eq!(count, b.walked_twice(), "{what}");
    assert!(count <= b.walked(), "{what}");
    count
}

/// Bytes that fill `n` blocks to the last one: block `i` of a file starts with a pointer for every power of two in `i`.
fn full(n: u32) -> usize {
    (0..n).map(|i| 4096 - if i == 0 { 0 } else { 4 * (i.trailing_zeros() as usize + 1) }).sum()
}

/// A volume with every kind of thing on it that takes blocks, or looks as if it did.
fn everything(b: &mut Lfs<'_, Disk>) {
    for (name, len) in [("empty", 0), ("inline", 100), ("block", 4096), ("block_and_byte", 4097)] {
        put(b, &format!("/{name}"), len).unwrap();
    }
    b.mkdir("/sizes").unwrap();
    for n in 1..=40 {
        put(b, &format!("/sizes/full{n}"), full(n)).unwrap();
        put(b, &format!("/sizes/more{n}"), full(n) + 1).unwrap();
    }
    b.mkdir("/nothing").unwrap();
    b.mkdir("/long").unwrap();
    for i in 0..300 {
        put(b, &format!("/long/a_name_that_takes_some_room_{i}"), 20 * (i % 9)).unwrap();
    }
    put(b, "/grows", 50_000).unwrap();
    put(b, "/goes", 60_000).unwrap();
}

#[test]
fn the_sizes_and_the_walk_agree_on_a_volume_with_everything() {
    let disk = Disk::blank(32 * 1024);
    crate::format_lfs(disk.clone()).unwrap();
    let mut token = LfsToken::new();
    let mut b = Lfs::mount(disk.clone(), &mut token).unwrap();
    let empty = agreed(&mut b, "an empty volume");
    everything(&mut b);
    let all = agreed(&mut b, "everything");
    assert!(all + 6_000_000 < empty, "{all} of {empty}");
    let grows = b.open("/grows", OpenMode::Append).unwrap();
    b.write(&grows, &[1; 30_000]).unwrap();
    let grown = agreed(&mut b, "a file that has grown and is not synced");
    assert!(grown + 30_000 < all);
    let goes = b.open("/goes", OpenMode::Read).unwrap();
    b.remove("/goes").unwrap();
    assert_eq!(agreed(&mut b, "a removed file that is open"), grown);
    let old = b.open("/sizes/full40", OpenMode::Read).unwrap();
    put(&mut b, "/sizes/full40", 10_000).unwrap();
    assert!(agreed(&mut b, "a file with other data than its reader has") < grown);
    for h in [grows, goes, old] {
        b.close(h).unwrap();
    }
    assert!(agreed(&mut b, "all closed") > grown);
    assert_eq!(b.counted(), Some(b.walked()), "and nothing counts twice any more");
}

/// The power goes at every write of every kind of change: whatever that leaves (a folder nobody names yet, or any more, a
/// file at two places), the next mount counts it as the walk does, and so it does after its first change has repaired it.
#[test]
fn the_two_agree_on_what_a_power_cut_leaves() {
    type Change = fn(&mut Lfs<'_, Disk>) -> Result<(), FsError>;
    let changes: [(&str, Change); 7] = [
        ("move", |b| b.rename("/grows", "/long/grows")),
        ("move a folder", |b| b.rename("/nothing", "/long/nothing")),
        ("move over another", |b| b.rename("/grows", "/sizes/full30")),
        ("a new folder", |b| b.mkdir("/new")),
        ("a new folder in a long one", |b| b.mkdir("/long/new")),
        ("no folder", |b| b.remove("/nothing")),
        ("a new file", |b| put(b, "/sizes/new", 20_000)),
    ];
    let whole = Disk::blank(32 * 1024);
    crate::format_lfs(whole.clone()).unwrap();
    let mut token = LfsToken::new();
    let mut b = Lfs::mount(whole.clone(), &mut token).unwrap();
    everything(&mut b);
    b.unmount().unwrap();
    // what making a folder writes where nothing is to repair
    let usual = {
        let disk = whole.fork();
        let mut token = LfsToken::new();
        let mut b = Lfs::mount(disk.clone(), &mut token).unwrap();
        b.mkdir("/repairs").unwrap();
        disk.writes()
    };
    let mut torn = 0;
    for (what, change) in changes {
        for cut in 0.. {
            let disk = whole.fork();
            let mut token = LfsToken::new();
            let mut b = Lfs::mount(disk.clone(), &mut token).unwrap();
            disk.cut_after(disk.writes() + cut);
            let done = change(&mut b).and_then(|()| b.sync()).is_ok();
            let mut token = LfsToken::new();
            let disk = disk.fork();
            let mut b = Lfs::mount(disk.clone(), &mut token).unwrap();
            agreed(&mut b, &format!("{what}, cut after {cut} writes"));
            let writes = disk.writes();
            b.mkdir("/repairs").unwrap();
            torn += u32::from(disk.writes() - writes > usual);
            agreed(&mut b, &format!("{what}, cut after {cut} writes, repaired"));
            if done {
                break;
            }
        }
    }
    assert!(torn > 2, "{torn} volumes with something to repair");
}

fn dice(seed: u64) -> impl FnMut(usize) -> usize {
    let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed);
    move |n| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 20) as usize % n
    }
}

/// One change of any kind to a volume with folders `/d0` to `/d5`. Files stay open over other changes.
fn change<D: BlockDevice + 'static>(
    b: &mut Lfs<'_, D>,
    n: usize,
    next: &mut impl FnMut(usize) -> usize,
    files: &mut Vec<String>,
    open: &mut Vec<LfsFile>,
) -> Result<(), FsError> {
    let new = format!("/d{}/f{n}", next(6));
    let any = (!files.is_empty()).then(|| next(files.len().max(1)));
    match (next(12), any) {
        (0..=2, _) => {
            // short ones lie in the directory itself
            files.push(new.clone());
            put(b, &new, [100, 5000, 40_000, 300_000][next(4)])?;
        }
        (3, Some(i)) if files.len() > 40 => b.remove(&files.swap_remove(i))?,
        (4, Some(i)) => {
            b.rename(&files[i], &new)?;
            files[i] = new;
        }
        (5, Some(i)) => {
            let h = b.open(&files[i], OpenMode::Update)?;
            let w = b.seek(&h, SeekFrom::Start(next(20_000) as u64)).and_then(|_| b.write(&h, &vec![0; next(60_000)]));
            let step = b.idle_step().map(drop);
            w.map(drop).and(b.close(h)).and(step)?;
        }
        (6, Some(i)) if files.len() > 1 => {
            // one file takes the place of another
            let from = files.swap_remove(i);
            let j = next(files.len());
            b.rename(&from, &files[j])?;
        }
        (7, Some(i)) if open.len() < 2 => {
            let mode = [OpenMode::Read, OpenMode::Append][next(2)];
            let h = b.open(&files[i], mode)?;
            let w = if mode == OpenMode::Append { b.write(&h, &[1; 9000]).map(drop) } else { Ok(()) };
            open.push(h);
            w?;
        }
        (8, _) if !open.is_empty() => {
            let h = open.swap_remove(next(open.len()));
            if next(2) == 0 {
                b.sync_file(&h)?;
            }
            b.close(h)?;
        }
        (9, _) => {
            // a folder that takes several directory pairs, and gives them back
            let dir = format!("/e{}", next(3));
            b.mkdir(&dir)?;
            let mut made = 0;
            let filled = (0..next(150)).try_for_each(|i| {
                made = i + 1;
                b.idle_step().and(put(b, &format!("{dir}/a_name_that_takes_some_room_{i}"), 10))
            });
            for i in 0..made {
                match b.remove(&format!("{dir}/a_name_that_takes_some_room_{i}")) {
                    Err(FsError::NotFound) => {}
                    r => r?,
                }
                if i % 8 == 0 {
                    b.idle_step()?;
                }
            }
            filled.and(b.remove(&dir))?;
        }
        (10, Some(i)) => {
            // one handle empties the file, and another that has it open puts its own data back
            let h = b.open(&files[i], OpenMode::Append)?;
            (0..next(6)).try_for_each(|_| b.idle_step().map(drop))?;
            let emptied = put(b, &files[i], 10);
            let steps = (0..next(6)).try_for_each(|_| b.idle_step().map(drop));
            let w = b.write(&h, &[1; 10]).map(drop);
            emptied.and(w).and(b.close(h)).and(steps)?;
        }
        _ => (0..next(6)).try_for_each(|_| b.idle_step().map(drop))?,
    }
    Ok(())
}

/// Any mix of changes with steps of the count in between, on a volume with room and on one that is often full.
fn mix<D: BlockDevice + 'static>(dev: D, seed: u64, changes: usize) -> (u32, u32) {
    let mut next = dice(seed);
    let mut token = LfsToken::new();
    let mut b = Lfs::mount(dev, &mut token).unwrap();
    (0..6).for_each(|d| b.mkdir(&format!("/d{d}")).unwrap());
    let (mut files, mut open) = (Vec::new(), Vec::new());
    let (mut exact, mut refused) = (0, 0);
    for n in 0..changes {
        match change(&mut b, n, &mut next, &mut files, &mut open) {
            Ok(()) => {}
            Err(FsError::NoSpace) => {
                refused += 1;
                files.retain(|f| b.stat(f).is_ok());
                let gone = files.len() / 2;
                files.drain(gone..).for_each(|f| b.remove(&f).unwrap());
            }
            // a folder that a full volume left behind, or a file that it did not make
            Err(FsError::Exists | FsError::NotFound | FsError::NotEmpty | FsError::Io) if refused > 0 => {}
            Err(e) => panic!("seed {seed}, change {n}: {e:?}"),
        }
        let walked = b.walked();
        if let Some(room) = b.counted() {
            assert!(room <= walked, "seed {seed}, change {n}: {room} of {walked}");
        }
        if let Some((told, _)) = b.known_space("/").unwrap() {
            assert!(told >= u64::from(TELL) * BLOCK || told == walked, "seed {seed}, change {n}: {told} of {walked}");
        }
        if next(20) == 0 {
            while b.idle_step().unwrap() {}
            let room = b.counted().unwrap();
            // what is open and changed counts twice
            let twice = if open.is_empty() { 0 } else { 2 * 300_000 };
            assert!(
                room <= walked && walked - room <= 2 * u64::from(DRIFT) * BLOCK + twice,
                "seed {seed}, change {n}: {room} of {walked}"
            );
            exact += u32::from(room == walked);
        }
    }
    (exact, refused)
}

/// `mix` with 1000 changes for each seed. `full`: on the volume that is often full.
fn never_promises_too_much(full: bool, seeds: [u64; 2]) {
    for seed in seeds {
        let dev = if full { Sparse::small(12 * 1024) } else { Sparse::default() };
        crate::format_lfs(dev.clone()).unwrap();
        let (exact, refused) = mix(dev, seed, 1000);
        assert!(exact > 0 && (refused > 0) == full, "seed {seed}: {exact}, {refused}");
    }
}

/// A test for every two seeds, so that they run side by side: one takes seconds.
macro_rules! any_mix_of_changes_never_promises_too_much {
    ($($name:ident: $full:expr, $seeds:expr;)*) => {
        mod any_mix_of_changes_never_promises_too_much {
            $(#[test]
            fn $name() {
                super::never_promises_too_much($full, $seeds);
            })*
        }
    };
}

any_mix_of_changes_never_promises_too_much! {
    with_room_1: false, [1, 2];
    with_room_2: false, [3, 4];
    with_room_3: false, [5, 6];
    with_room_4: false, [7, 8];
    often_full_1: true, [1, 2];
    often_full_2: true, [3, 4];
    often_full_3: true, [5, 6];
    often_full_4: true, [7, 8];
}
