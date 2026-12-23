//! #960: the mark goes only after a whole check of this very volume that found nothing. Every way to miss that has a test
//! here, and each asks the same: nothing was written, and the next mount still finds the mark.

use super::*;
use crate::fat::MountToken as Token;
use crate::robust::disk::Disk;
use crate::{Backend, FatBackend, OpenMode};
use std::boxed::Box;
use std::collections::HashMap;
use std::rc::Rc;
use std::string::String;
use std::vec;
use std::vec::Vec;

/// A card of any size that keeps only the sectors that are not zero.
#[derive(Clone)]
struct Sparse {
    sectors: u64,
    data: Rc<RefCell<HashMap<u64, [u8; SECTOR]>>>,
    reads: Rc<core::cell::Cell<u64>>,
}

impl BlockDevice for Sparse {
    fn sector_count(&self) -> u64 {
        self.sectors
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        for (at, s) in (lba..).zip(buf.as_chunks_mut::<SECTOR>().0) {
            *s = self.data.borrow().get(&at).copied().unwrap_or([0; SECTOR]);
            self.reads.set(self.reads.get() + 1);
        }
        Ok(())
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        for (at, s) in (lba..).zip(buf.as_chunks::<SECTOR>().0) {
            if s.iter().all(|b| *b == 0) {
                self.data.borrow_mut().remove(&at);
            } else {
                self.data.borrow_mut().insert(at, *s);
            }
        }
        Ok(())
    }
    fn stamp(&self) -> Option<Stamp> {
        Some(Stamp { generation: 1, writes: 0 })
    }
}

struct Go(u32);
impl Watch for Go {
    fn go_on(&mut self, _: u16) -> bool {
        self.0 += 1;
        true
    }
}

/// `cargo test -p lichen-fs --release -- --ignored --nocapture cost`: the figures of the issue.
#[test]
#[ignore = "a measurement"]
fn cost_on_a_31_gb_card() {
    let card = Sparse { sectors: 60_800_000, data: Rc::default(), reads: Rc::default() };
    let opts = hadris_fat::FatOptions::new().with_kind(FatKind::Fat32).with_cluster_size(32 * 1024);
    hadris_fat::sync::format(&mut crate::dev::Adapter(card.clone()), &opts).unwrap();
    for (files, size) in [(0usize, 0usize), (200, 100_000), (2000, 400_000)] {
        let mut token = Token::new();
        let mut fat = FatBackend::<_, 4>::mount(card.clone(), &mut token).unwrap();
        let data = vec![0u8; 32 * 1024];
        for i in 0..files {
            let dir = std::format!("/d{files}_{}", i % 40);
            if i < 40 {
                fat.mkdir(&dir).unwrap();
            }
            let f = fat.open(&std::format!("{dir}/a file with a long name {i}.bin"), OpenMode::Create).unwrap();
            let mut left = size;
            while left > 0 {
                left -= fat.write(&f, &data[..left.min(data.len())]).unwrap();
            }
            fat.close(f).unwrap();
        }
        fat.sync().unwrap();
        drop(fat);
        for scratch in [32 * 1024, 120 * 1024, SCRATCH] {
            // as after a power cut
            let mut token = Token::new();
            let mut fat = FatBackend::<_, 4>::mount(card.clone(), &mut token).unwrap();
            fat.mkdir("/mark").unwrap();
            fat.remove("/mark").unwrap();
            drop(fat);
            let mut memory = vec![0u8; scratch];
            let walks = hadris_fat::sync::check(&mut crate::dev::Adapter(card.clone()), &mut memory, |_| {}).unwrap();
            card.reads.set(0);
            let mut go = Go(0);
            let t = std::time::Instant::now();
            let r = inspect::<_, 4>(card.clone(), &mut Token::new(), &mut memory, &mut go);
            std::println!(
                "files so far +{files} scratch {:3} KiB: {} walks, {} reads, asked {} times, {:?}, {:?}",
                scratch / 1024,
                walks.passes(),
                card.reads.get(),
                go.0,
                t.elapsed(),
                r
            );
            assert_eq!(r.verdict, Verdict::Clean);
        }
    }
}

type Volume<'m> = FatBackend<'m, Disk, 4>;

fn with_volume<T>(d: &Disk, f: impl FnOnce(&mut Volume<'_>) -> T) -> T {
    let mut token = Token::new();
    let mut fat = Volume::mount(d.clone(), &mut token).unwrap();
    f(&mut fat)
}

fn write(fat: &mut Volume<'_>, path: &str, len: usize) {
    let f = fat.open(path, OpenMode::Create).unwrap();
    let data = vec![0x5A; len];
    let mut done = 0;
    while done < len {
        done += fat.write(&f, &data[done..]).unwrap();
    }
    fat.close(f).unwrap();
}

/// A card with folders and files whose power went while nothing was half done: the mark is there, nothing is damaged.
fn left_open(kind: FatKind) -> Disk {
    let (sectors, cluster) = if kind == FatKind::Fat32 { (70_000, 512) } else { (12_000, 1024) };
    let d = Disk::blank(sectors);
    let opts = hadris_fat::FatOptions::new().with_kind(kind).with_cluster_size(cluster);
    hadris_fat::sync::format(&mut crate::dev::Adapter(d.clone()), &opts).unwrap();
    with_volume(&d, |fat| {
        for dir in ["/music", "/music/a long folder name", "/notes"] {
            fat.mkdir(dir).unwrap();
        }
        for i in 0..5 {
            write(fat, &std::format!("/music/a long folder name/Song number {i}.mp3"), 3000 * i + 7);
            write(fat, &std::format!("/notes/N{i}.TXT"), 900);
        }
        fat.remove("/notes/N2.TXT").unwrap();
    });
    assert!(marked(&d), "the mount wrote and never synced");
    d.fork()
}

fn marked(d: &Disk) -> bool {
    with_volume(&d.fork(), |fat| fat.unclosed() == Some(true))
}

/// The free bytes by the engine's own scan of the table, whatever is stored.
fn scanned(d: &Disk) -> u64 {
    let d = d.fork();
    let geo = with_volume(&d, |fat| (fat.geometry().fs_info_sector(), fat.free_space().unwrap()));
    if let Some(at) = geo.0 {
        d.poke(usize::from(at) * SECTOR, |s| s[FREE_COUNT..FREE_COUNT + 4].fill(0xFF));
    }
    with_volume(&d, |fat| fat.free_space().unwrap())
}

/// Does `act` when it is asked for the `at`th time, and answers what `act` says.
struct At<F>(usize, F);
impl<F: FnMut() -> bool> Watch for At<F> {
    fn go_on(&mut self, permille: u16) -> bool {
        assert!(permille < 1000);
        let now = self.0 == 0;
        self.0 = self.0.wrapping_sub(1);
        !now || (self.1)()
    }
}

fn run(d: &Disk, watch: &mut dyn Watch) -> Inspected {
    inspect::<_, 4>(d.clone(), &mut Token::new(), &mut vec![0; 4096], watch)
}

/// Runs the check with something in the way: the verdict must be `want`, with nothing written and the mark still there.
fn kept(d: &Disk, watch: &mut dyn Watch, want: Verdict, what: &str) -> Inspected {
    let (writes, image) = (d.writes(), d.image());
    let r = run(d, watch);
    assert_eq!((r.verdict, d.writes()), (want, writes), "{what}");
    assert!(d.image() == image && marked(d), "{what}");
    r
}

#[test]
fn a_clean_check_takes_the_mark_off_and_the_next_mount_trusts_the_count() {
    for kind in [FatKind::Fat32, FatKind::Fat16] {
        let d = left_open(kind);
        let want = scanned(&d);
        // out of date, as a power cut leaves it: the engine must not come to trust this number
        if kind == FatKind::Fat32 {
            d.poke(SECTOR, |s| s[FREE_COUNT..FREE_COUNT + 4].copy_from_slice(&77u32.to_le_bytes()));
        }
        let before = d.image();
        assert_eq!(run(&d, &mut Go(0)), Inspected::of(Verdict::Clean), "{kind:?}");
        assert!(d.writes() > 0 && !marked(&d), "{kind:?}");
        // only the count and the mark: one sector of the reserved area, one of each table
        let changed = before.chunks(SECTOR).zip(d.image().chunks(SECTOR)).filter(|(a, b)| a != b).count();
        assert_eq!(changed, if kind == FatKind::Fat32 { 3 } else { 2 }, "{kind:?}");

        let after = d.fork();
        with_volume(&after, |fat| {
            let reads = after.reads();
            assert!(fat.idle_step().unwrap());
            if kind == FatKind::Fat32 {
                assert_eq!(after.reads(), reads, "the stored count is trusted");
            }
            assert_eq!(fat.known_space("/x").unwrap().unwrap().0, want, "{kind:?}");
        });
        // and again: nothing is left to write
        let writes = d.writes();
        assert_eq!(run(&d, &mut Go(0)).verdict, Verdict::Clean);
        assert_eq!(d.writes(), writes);
    }
}

#[test]
fn a_small_scratch_only_costs_more_walks() {
    let d = left_open(FatKind::Fat32);
    for scratch in [1536, 5000, SCRATCH] {
        let d = d.fork();
        let r = inspect::<_, 4>(d.clone(), &mut Token::new(), &mut vec![0; scratch], &mut Go(0));
        assert_eq!((r.verdict, marked(&d)), (Verdict::Clean, false), "{scratch}");
    }
    // too small to work with at all: not a clean volume
    let r = inspect::<_, 4>(d.clone(), &mut Token::new(), &mut vec![0; 1535], &mut Go(0));
    assert_eq!(r, Inspected::of(Verdict::Failed));
    assert!(marked(&d) && d.writes() == 0);
}

#[test]
fn a_read_that_fails_anywhere_keeps_the_mark() {
    for (kind, step) in [(FatKind::Fat16, 1), (FatKind::Fat32, 37)] {
        let mut d = left_open(kind);
        let all = {
            let whole = d.fork();
            run(&whole, &mut Go(0));
            whole.reads()
        };
        // the reads before the first write; those after it are the marking's own, tested with the cuts
        let checking = reads_before_the_first_write(&d);
        assert!(checking > 100 && checking < all, "{kind:?}: {checking} of {all}");
        for (i, n) in (0..checking).step_by(step).enumerate() {
            if i % 500 == 0 {
                d = d.fork(); // the disk counts its transfers and takes too many for a loop
            }
            d.fail_read(d.reads() + n);
            let writes = d.writes();
            // Kept: the check had ended and found nothing, the read was the marking's own
            let verdict = run(&d, &mut Go(0)).verdict;
            let marking = n + 8 > checking && verdict == Verdict::Kept;
            assert!(verdict == Verdict::Failed || marking, "{kind:?} read {n}: {verdict:?}");
            assert_eq!(d.writes(), writes, "{kind:?} read {n}");
        }
        assert!(marked(&d));
    }
}

/// A disk that stops the clock at its first write.
fn reads_before_the_first_write(d: &Disk) -> usize {
    let d = d.fork();
    d.cut_after(0);
    let _ = run(&d, &mut Go(0));
    d.reads()
}

#[test]
fn a_stop_at_any_moment_keeps_the_mark() {
    for kind in [FatKind::Fat16, FatKind::Fat32] {
        let d = left_open(kind);
        let mut asked = Go(0);
        run(&d.fork(), &mut asked);
        for at in 0..asked.0 as usize {
            kept_quick(&d, &mut At(at, || false), Verdict::Stopped, at);
        }
        assert!(asked.0 > 5 && marked(&d), "{kind:?}: asked {}", asked.0);
    }
}

/// `kept` without comparing the images, for a sweep.
fn kept_quick(d: &Disk, watch: &mut dyn Watch, want: Verdict, at: usize) {
    let writes = d.writes();
    assert_eq!((run(d, watch).verdict, d.writes()), (want, writes), "at {at}");
}

#[test]
fn a_card_that_changes_at_any_moment_keeps_the_mark() {
    let d = left_open(FatKind::Fat16);
    let mut asked = Go(0);
    run(&d.fork(), &mut asked);
    for at in 0..asked.0 as usize {
        let swap = d.clone();
        let mut watch = At(at, move || {
            swap.swap();
            true
        });
        kept_quick(&d, &mut watch, Verdict::Failed, at);
    }
    assert!(marked(&d));
}

#[test]
fn a_write_by_anyone_since_the_check_began_keeps_the_mark() {
    let first = left_open(FatKind::Fat16);
    let mut asked = Go(0);
    run(&first.fork(), &mut asked);
    for at in 0..asked.0 as usize {
        let d = first.fork();
        let mut other = d.clone();
        // the last sector: no structure of the volume, so the check itself has nothing to say about it
        let mut watch = At(at, move || {
            let last = other.sector_count() - 1;
            other.write_sectors(last, &[0xEE; SECTOR]).unwrap();
            true
        });
        assert_eq!(run(&d, &mut watch).verdict, Verdict::Failed, "at {at}");
        assert_eq!(d.writes(), 1, "at {at}: the other's");
        assert!(marked(&d), "at {at}");
    }
}

#[test]
fn a_device_that_cannot_tell_or_takes_no_writes_keeps_the_mark() {
    let d = left_open(FatKind::Fat32);
    d.mute();
    kept(&d, &mut Go(0), Verdict::Kept, "a device that cannot tell which card it is on");
    let d = left_open(FatKind::Fat32);
    d.protect();
    kept(&d, &mut Go(0), Verdict::Kept, "a protected card");
}

#[test]
fn a_mount_that_fails_after_the_check_keeps_the_mark() {
    let d = left_open(FatKind::Fat32);
    // the last reads before the first write are that mount's: boot sector, mark, stored count
    let last = reads_before_the_first_write(&d);
    for n in last - 4..last {
        let d = d.fork();
        d.fail_read(n);
        kept(&d, &mut Go(0), Verdict::Failed, "read");
    }
}

/// The power goes between any two sectors of the marking: the mark is there, or it is gone and the count is right.
#[test]
fn a_cut_while_the_mark_is_taken_off_never_leaves_a_wrong_count_trusted() {
    let first = left_open(FatKind::Fat32);
    first.poke(SECTOR, |s| s[FREE_COUNT..FREE_COUNT + 4].copy_from_slice(&5u32.to_le_bytes()));
    let first = first.fork();
    let want = scanned(&first);
    let mut seen = Vec::new();
    for cut in 0..4 {
        let d = first.fork();
        d.cut_after(cut);
        let verdict = run(&d, &mut Go(0)).verdict;
        let after = d.fork();
        let mark = marked(&after);
        seen.push((verdict, mark));
        let told = with_volume(&after, |fat| fat.free_space().unwrap());
        assert_eq!(told, want, "cut {cut}: {verdict:?}, mark {mark}");
    }
    // the count, the table in use, its copy
    assert_eq!(seen, [(Verdict::Kept, true), (Verdict::Kept, true), (Verdict::Kept, false), (Verdict::Clean, false)]);
}

/// Every kind the engine has, by its number, and one it does not have.
#[test]
fn every_finding_blocks_but_the_mark_and_the_stored_count() {
    for code in 0..=64u16 {
        let detail = Detail::from_code(hadris_fs::DetailCode::new("hadris-fat", code));
        assert_eq!(
            detail.is_some(),
            (1..=20).contains(&code),
            "{code}: a new kind? decide about it in the module docs"
        );
        for severity in [Severity::Notice, Severity::Warning, Severity::Error] {
            let harmless = matches!(code, 5 | 17) && severity == Severity::Notice;
            assert_eq!(blocks(detail, severity), !harmless, "{code} {severity:?}");
        }
    }
}

type Damage = Box<dyn Fn(&Disk, &Geometry)>;

/// One entry of the table in use, or of its copy.
fn entry(copy: u8, cluster: u32, value: u32) -> Damage {
    Box::new(move |d, g| {
        let at = g.fat_copy(copy) as usize + cluster as usize * 4;
        d.poke(at / SECTOR * SECTOR, |s| {
            s[at % SECTOR..at % SECTOR + 4].copy_from_slice(&value.to_le_bytes());
        });
    })
}

fn both(cluster: u32, value: u32) -> Damage {
    Box::new(move |d, g| (0..2).for_each(|c| entry(c, cluster, value)(d, g)))
}

/// Changes the short entry `name` of the root or of a folder, wherever it is.
fn dirent(name: &'static [u8; 11], f: fn(&mut [u8])) -> Damage {
    Box::new(move |d, g| {
        let image = d.image();
        let from = g.data_start() as usize;
        let at = from + image[from..].chunks(32).position(|e| e[..11] == *name).expect("the entry") * 32;
        d.poke(at / SECTOR * SECTOR, |s| f(&mut s[at % SECTOR..at % SECTOR + 32]));
    })
}

fn sector(at: usize, f: fn(&mut [u8])) -> Damage {
    Box::new(move |d, _| d.poke(at * SECTOR, f))
}

#[test]
fn damage_keeps_the_mark_and_is_named() {
    const N0: &[u8; 11] = b"N0      TXT";
    let cases: Vec<(&str, u16, Damage)> = vec![
        ("the copy of the boot sector", 2, sector(6, |s| s[3] ^= 1)),
        ("the stored count's sector", 4, sector(1, |s| s[0] ^= 1)),
        ("the tables differ", 6, entry(1, 60_000, 0x0FFF_FFFF)),
        ("a chain that starts nowhere", 7, dirent(N0, |e| e[20..22].copy_from_slice(&[0xFF, 0x0F]))),
        ("a chain into a free cluster", 8, dirent(N0, |e| e[26..28].copy_from_slice(&50_000u16.to_le_bytes()))),
        ("a file longer than its chain", 10, dirent(N0, |e| e[28..32].copy_from_slice(&9000u32.to_le_bytes()))),
        ("clusters nobody owns", 12, both(60_000, 0x0FFF_FFFF)),
        ("a name that is not allowed", 14, dirent(N0, |e| e[1] = b'*')),
        ("a folder with a size", 19, dirent(b"NOTES      ", |e| e[28] = 1)),
        ("a label in a folder", 20, dirent(N0, |e| e[11] = 0x08)),
        ("the first entries", 3, both(0, 0)),
    ];
    let good = left_open(FatKind::Fat32);
    let geo = with_volume(&good.fork(), |fat| *fat.geometry());
    let mut wrong: Vec<String> = Vec::new();
    for (what, code, damage) in cases {
        let d = good.fork();
        damage(&d, &geo);
        let d = d.fork();
        let r = kept(&d, &mut Go(0), Verdict::Found, what);
        assert!(r.findings > 0, "{what}");
        if r.first != code {
            wrong.push(std::format!("{what}: {} instead of {code}", r.first));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("; "));
}

#[test]
fn an_undamaged_volume_that_was_closed_is_left_alone() {
    let d = left_open(FatKind::Fat32);
    run(&d, &mut Go(0));
    let d = d.fork();
    assert_eq!(run(&d, &mut Go(0)), Inspected::of(Verdict::Clean));
    assert_eq!(d.writes(), 0);
    // damage on it is found all the same
    both(60_000, 0x0FFF_FFFF)(&d, &with_volume(&d.fork(), |fat| *fat.geometry()));
    let r = run(&d, &mut Go(0));
    assert_eq!((r.verdict, r.findings, r.first, d.writes()), (Verdict::Found, 1, 12, 0));
}
