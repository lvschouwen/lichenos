//! #958: the count in slices on a volume that was not closed cleanly, against the engine's own full scan.

use super::SLICE;
use crate::backend::Backend;
use crate::dev::Adapter;
use crate::robust::disk::Disk;
use crate::{FatBackend, FsError, MountToken, OpenMode, SECTOR};
use hadris_fat::{FatKind, FatOptions};
use std::vec;

/// 40 MB, FAT32 with one sector a cluster: about 620 sectors a FAT.
const SECTORS: usize = 80_000;

type Fat<'m> = FatBackend<'m, Disk, 4>;

/// A FAT32 card with a few files, whose power went before the volume was closed.
fn left_open() -> Disk {
    let d = Disk::blank(SECTORS);
    hadris_fat::sync::format(&mut Adapter(d.clone()), &FatOptions::new().with_kind(FatKind::Fat32)).unwrap();
    let mut token = MountToken::new();
    let mut fat = Fat::mount(d.clone(), &mut token).unwrap();
    for i in 0..6 {
        write(&mut fat, &name(i), 40_000 * (i + 1)).unwrap();
    }
    fat.remove(&name(2)).unwrap();
    d.fork()
}

fn name(i: usize) -> std::string::String {
    std::format!("/file{i}.bin")
}

fn write(fat: &mut Fat<'_>, path: &str, len: usize) -> Result<(), FsError> {
    let f = fat.open(path, OpenMode::Create)?;
    let data = vec![0x5A; len];
    let mut done = 0;
    let mut result = Ok(());
    while done < len {
        match fat.write(&f, &data[done..]) {
            Ok(n) => done += n,
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    fat.close(f)?;
    result
}

/// What the medium holds, by the engine's own scan of a copy.
fn scanned(d: &Disk) -> u64 {
    let mut token = MountToken::new();
    let mut fat = Fat::mount(d.fork(), &mut token).unwrap();
    fat.free_space().unwrap()
}

fn free(fat: &mut Fat<'_>) -> Option<u64> {
    fat.known_space("/x").unwrap().map(|(free, _)| free)
}

/// Idle steps until the count is known.
fn count(fat: &mut Fat<'_>) -> usize {
    let mut steps = 0;
    while free(fat).is_none() {
        assert!(fat.idle_step().unwrap());
        steps += 1;
    }
    steps
}

#[test]
fn a_volume_that_was_not_closed_is_counted_in_slices_and_not_written() {
    let d = left_open();
    let mut token = MountToken::new();
    let mut fat = Fat::mount(d.clone(), &mut token).unwrap();
    let (writes, mut steps) = (d.writes(), 0);
    while free(&mut fat).is_none() {
        let before = d.reads();
        assert!(fat.idle_step().unwrap());
        assert!(d.reads() - before <= SLICE as usize, "step {steps} read {} sectors", d.reads() - before);
        steps += 1;
    }
    assert!(steps > 20, "{steps} steps");
    assert_eq!(free(&mut fat), Some(scanned(&d)));
    assert_eq!(d.writes(), writes);
    let reads = d.reads();
    assert!(!fat.idle_step().unwrap(), "nothing left to do");
    assert_eq!(d.reads(), reads);
    let total = fat.known_space("/x").unwrap().unwrap().1;
    assert!(total > SECTORS as u64 * SECTOR as u64 * 9 / 10 && total < (SECTORS * SECTOR) as u64);
}

#[test]
fn a_closed_volume_needs_one_step_and_no_scan() {
    let d = left_open();
    // a card that was closed: the check a computer does marks it clean, here a fresh format
    hadris_fat::sync::format(&mut Adapter(d.clone()), &FatOptions::new().with_kind(FatKind::Fat32)).unwrap();
    let mut token = MountToken::new();
    let mut fat = Fat::mount(d.clone(), &mut token).unwrap();
    let reads = d.reads();
    assert!(fat.idle_step().unwrap());
    assert_eq!(d.reads(), reads, "the stored count is good");
    assert_eq!(free(&mut fat), Some(scanned(&d)));
    assert!(!fat.idle_step().unwrap());
}

/// Files come, grow and go between the slices and after the last one; the count stays what a scan of the medium finds.
#[test]
fn the_count_follows_every_change_while_it_runs_and_afterwards() {
    for seed in 1..=8u32 {
        let d = left_open();
        let mut token = MountToken::new();
        let mut fat = Fat::mount(d.clone(), &mut token).unwrap();
        let mut x = seed.wrapping_mul(0x9E37_79B9);
        let mut next = move |n: u32| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x % n) as usize
        };
        for round in 0..60 {
            let path = name(next(8));
            match next(3) {
                0 => match fat.remove(&path) {
                    Ok(()) | Err(FsError::NotFound) => {}
                    Err(e) => panic!("{e:?}"),
                },
                _ => write(&mut fat, &path, next(300_000)).unwrap(),
            }
            fat.idle_step().unwrap();
            // a wrong count stays wrong, so a look every fourth round finds it
            if round % 4 == 0
                && let Some(free) = free(&mut fat)
            {
                assert_eq!(free, scanned(&d), "seed {seed}, round {round}");
            }
        }
        count(&mut fat);
        assert_eq!(free(&mut fat), Some(scanned(&d)), "seed {seed}");
        write(&mut fat, "/last.bin", 123_456).unwrap();
        assert_eq!(free(&mut fat), Some(scanned(&d)), "seed {seed}, after the count");
    }
}

#[test]
fn a_slice_that_fails_goes_on_where_it_stopped() {
    let d = left_open();
    let mut token = MountToken::new();
    let mut fat = Fat::mount(d.clone(), &mut token).unwrap();
    for _ in 0..3 {
        fat.idle_step().unwrap();
    }
    d.fail_read(d.reads() + 5);
    assert_eq!(fat.idle_step(), Err(FsError::Io));
    assert_eq!(free(&mut fat), None);
    let reads = d.reads();
    for _ in 0..crate::fat::SCAN_RETRY_IDLES {
        assert!(!fat.idle_step().unwrap());
    }
    assert_eq!(d.reads(), reads, "nothing is read while it waits");
    let first = d.reads();
    count(&mut fat);
    assert!(d.reads() - first < 620, "not from the start again: {} reads", d.reads() - first);
    assert_eq!(free(&mut fat), Some(scanned(&d)));
}

mod device {
    //! The count alone over a device whose reads and writes fail on demand.
    use crate::block::{BlockDevice, BlockError, SECTOR};
    use crate::freecount::{FreeCount, ENTRIES};
    use std::vec::Vec;

    const START: u64 = 3;

    struct Card {
        data: Vec<u8>,
        read_fails: bool,
        write_fails: bool,
    }

    impl BlockDevice for Card {
        fn sector_count(&self) -> u64 {
            (self.data.len() / SECTOR) as u64
        }
        fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            if self.read_fails {
                return Err(BlockError::Io);
            }
            let at = lba as usize * SECTOR;
            buf.copy_from_slice(&self.data[at..at + buf.len()]);
            Ok(())
        }
        fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
            let at = lba as usize * SECTOR;
            if self.write_fails {
                // half of it lands
                self.data[at..at + SECTOR / 2].copy_from_slice(&buf[..SECTOR / 2]);
                return Err(BlockError::Io);
            }
            self.data[at..at + buf.len()].copy_from_slice(buf);
            Ok(())
        }
    }

    /// Twenty sectors, a table of four and a half sectors at 3, all free.
    fn card() -> (Card, u32) {
        (Card { data: std::vec![0; 20 * SECTOR], read_fails: false, write_fails: false }, 4 * ENTRIES + 64)
    }

    fn step(count: &FreeCount, card: &mut Card, entries: u32) {
        count.arm(START * SECTOR as u64, entries);
        assert!(count.read(card, 0, &mut [0; SECTOR]).is_err(), "the engine's scan ends");
        count.disarm();
    }

    #[test]
    fn only_entries_that_name_a_cluster_count_and_the_upper_bits_do_not() {
        let (mut c, entries) = card();
        // reserved upper bits on a free entry, and a used one next to it
        let at = START as usize * SECTOR + 2 * 4;
        c.data[at..at + 8].copy_from_slice(&[0, 0, 0, 0xF0, 1, 0, 0, 0]);
        let count = FreeCount::new();
        assert_eq!(count.total(), None);
        step(&count, &mut c, entries);
        assert_eq!(count.total(), Some(entries - 2 - 1));
    }

    #[test]
    fn a_write_is_corrected_with_and_without_the_sector_at_hand() {
        let (mut c, entries) = card();
        let count = FreeCount::new();
        step(&count, &mut c, entries);
        let all = entries - 2;
        let used = [1u8; SECTOR];
        // not read before: the old sector is read for it
        count.write(&mut c, START + 1, &used).unwrap();
        assert_eq!(count.total(), Some(all - ENTRIES));
        // read before, then freed again
        count.read(&mut c, START + 1, &mut [0; SECTOR]).unwrap();
        c.read_fails = true;
        count.write(&mut c, START + 1, &[0; SECTOR]).unwrap();
        assert_eq!(count.total(), Some(all));
        c.read_fails = false;
        // a run over the start of the table, and one past its end
        count.write(&mut c, START - 1, &[1; 2 * SECTOR]).unwrap();
        assert_eq!(count.total(), Some(all - (ENTRIES - 2)));
        count.write(&mut c, START + 5, &[1; 2 * SECTOR]).unwrap();
        assert_eq!(count.total(), Some(all - (ENTRIES - 2)));
    }

    #[test]
    fn a_change_that_cannot_be_told_starts_the_count_over() {
        for write_fails in [false, true] {
            let (mut c, entries) = card();
            let count = FreeCount::new();
            step(&count, &mut c, entries);
            (c.read_fails, c.write_fails) = (true, write_fails);
            assert_eq!(count.write(&mut c, START + 2, &[1; SECTOR]).is_err(), write_fails);
            assert_eq!(count.total(), None);
            (c.read_fails, c.write_fails) = (false, false);
            step(&count, &mut c, entries);
            let lost = if write_fails { ENTRIES / 2 } else { ENTRIES };
            assert_eq!(count.total(), Some(entries - 2 - lost));
        }
    }
}
