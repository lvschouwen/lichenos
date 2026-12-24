//! The 1 GiB system partition (owner decision, #836): scope and allocation cost at the real size (#840).
//! The scope test is a normal test; the cost measurement is `#[ignore]`d (about a minute in release):
//! `cargo test -p lichen-fs --release -- --ignored --nocapture lfs_allocation_cost`.

use crate::{
    BlockDevice, BlockError, Capability, FsError, FsService, LfsBackend, LfsToken, MountToken, OpenMode, Rights, SECTOR,
};
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::vec;

/// A 1 GiB device that stores only the sectors that are not all zero (the fill is zeros: the allocator's cost depends
/// on the tree, not on the bytes), with read and write counters.
#[derive(Clone, Default)]
pub(super) struct Sparse {
    sectors: Rc<std::cell::RefCell<HashMap<u64, [u8; SECTOR]>>>,
    reads: Rc<Cell<u64>>,
    writes: Rc<Cell<u64>>,
    calls: Rc<Cell<u64>>,
    /// Sectors that it is smaller than 1 GiB.
    less: u64,
}

const GIB_SECTORS: u64 = (1 << 30) / SECTOR as u64;

impl Sparse {
    pub(super) fn small(sectors: u64) -> Self {
        Self { less: GIB_SECTORS - sectors, ..Self::default() }
    }

    /// Read calls so far, however many sectors each one took.
    pub(super) fn calls(&self) -> u64 {
        self.calls.get()
    }
}

impl BlockDevice for Sparse {
    fn sector_count(&self) -> u64 {
        GIB_SECTORS - self.less
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.calls.set(self.calls.get() + 1);
        let m = self.sectors.borrow();
        for (i, c) in buf.chunks_mut(SECTOR).enumerate() {
            self.reads.set(self.reads.get() + 1);
            match m.get(&(lba + i as u64)) {
                Some(s) => c.copy_from_slice(s),
                None => c.fill(0),
            }
        }
        Ok(())
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        let mut m = self.sectors.borrow_mut();
        for (i, c) in buf.chunks(SECTOR).enumerate() {
            self.writes.set(self.writes.get() + 1);
            let key = lba + i as u64;
            if c.iter().all(|b| *b == 0) {
                m.remove(&key);
            } else {
                m.insert(key, c.try_into().unwrap());
            }
        }
        Ok(())
    }
}

pub(super) type Svc<'m, D> = FsService<'m, LfsBackend<'m, D, 4>, 4>;

/// Capabilities gate on LittleFS names byte-exactly: a grant for /data/a is not a grant for /DATA/A, a different
/// directory there (FAT folds ASCII case, so on FAT the same spelling is the same directory).
#[test]
fn a_mixed_case_path_outside_the_grant_is_refused_on_littlefs_and_still_covered_on_fat() {
    let disk = super::disk::Disk::blank(super::suite::SECTORS);
    crate::format_lfs(disk.clone()).unwrap();
    let mut token = LfsToken::new();
    let mut fs = Svc::mount(disk.fork(), &mut token).unwrap();
    let root = fs.grant("/", Rights::READ_WRITE).unwrap();
    for d in ["/data", "/data/a", "/DATA", "/DATA/A"] {
        fs.mkdir(&root, d).unwrap();
    }
    let put = |fs: &mut Svc<'_, super::disk::Disk>, cap: &Capability, p: &str, v: &[u8]| {
        let h = fs.open(cap, p, OpenMode::Create)?;
        fs.write(cap, h, v)?;
        fs.close(cap, h)
    };
    put(&mut fs, &root, "/DATA/A/secret", b"other").unwrap();
    let cap = fs.grant("/data/a", Rights::READ_WRITE).unwrap();
    put(&mut fs, &cap, "/data/a/mine", b"mine").unwrap();
    for p in ["/DATA/A/secret", "/DATA/A", "/Data/a/mine", "/data/A/mine"] {
        assert_eq!(fs.open(&cap, p, OpenMode::Read).err(), Some(FsError::Denied), "{p}");
        assert_eq!(fs.stat(&cap, p).err(), Some(FsError::Denied), "{p}");
    }
    assert!(fs.open(&cap, "/data/a/mine", OpenMode::Read).is_ok());

    // FAT is unchanged: the same spellings are one directory there.
    let d = super::disk::Disk::blank(super::suite::SECTORS);
    crate::format(d.clone()).unwrap();
    let mut token = MountToken::new();
    let mut fat = crate::FatService::<super::disk::Disk, 4>::mount(d.fork(), &mut token).unwrap();
    let root = fat.grant("/", Rights::READ_WRITE).unwrap();
    fat.mkdir(&root, "/data").unwrap();
    let cap = fat.grant("/data", Rights::READ_WRITE).unwrap();
    assert!(fat.stat(&cap, "/DATA").is_ok());
}

fn fill(fs: &mut Svc<'_, Sparse>, root: &Capability, from: usize, to: usize) {
    let chunk = vec![0u8; 64 * 1024];
    for i in from..to {
        if i % 64 == 0 {
            fs.mkdir(root, &std::format!("/d{}", i / 64)).unwrap();
        }
        let h = fs.open(root, &std::format!("/d{}/f{i}", i / 64), OpenMode::Create).unwrap();
        for _ in 0..16 {
            fs.write(root, h, &chunk).unwrap();
        }
        fs.close(root, h).unwrap();
    }
}

#[test]
#[ignore = "measurement, about a minute: --ignored --nocapture"]
fn lfs_allocation_cost() {
    let dev = Sparse::default();
    crate::format_lfs(dev.clone()).unwrap();
    let mut filled = 0;
    for pct in [25usize, 50] {
        let target = 1024 * pct / 100;
        let mut token = LfsToken::new();
        let mut fs = Svc::mount(dev.clone(), &mut token).unwrap();
        let root = fs.grant("/", Rights::READ_WRITE).unwrap();
        fill(&mut fs, &root, filled, target); // each pass adds the missing MiB
        fs.sync().unwrap();
        filled = target;
        // A fresh mount, then the first small create: the allocator scans the whole tree once.
        let mut token = LfsToken::new();
        let (r0, w0) = (dev.reads.get(), dev.writes.get());
        let mut fs = Svc::mount(dev.clone(), &mut token).unwrap();
        let root = fs.grant("/", Rights::READ_WRITE).unwrap();
        let (rm, _) = (dev.reads.get() - r0, 0);
        let h = fs.open(&root, &std::format!("/probe{pct}"), OpenMode::Create).unwrap();
        fs.write(&root, h, &[1u8; 4096]).unwrap();
        fs.close(&root, h).unwrap();
        fs.sync().unwrap();
        let (r1, w1) = (dev.reads.get() - r0, dev.writes.get() - w0);
        let free = fs.free_space().unwrap();
        let r2 = dev.reads.get() - r0 - r1;
        std::println!(
            "{pct}% full: mount {rm} reads; first small create {} reads {w1} writes; free_space {r2} reads ({} MiB free)",
            r1 - rm,
            free >> 20
        );
    }
}

/// Reads per operation over a few thousand small creates and removes on a filled volume: does the allocator scan once
/// (prewarm bounds it) or does it recur?
#[test]
#[ignore = "measurement: --ignored --nocapture"]
fn lfs_allocation_recurrence() {
    let dev = Sparse::default();
    crate::format_lfs(dev.clone()).unwrap();
    let mut filled = 0;
    for pct in [25usize, 50] {
        let target = 1024 * pct / 100;
        let mut token = LfsToken::new();
        let mut fs = Svc::mount(dev.clone(), &mut token).unwrap();
        let root = fs.grant("/", Rights::READ_WRITE).unwrap();
        fill(&mut fs, &root, filled, target);
        fs.sync().unwrap();
        filled = target;
        let (mut worst, mut heavy, mut total) = (0u64, 0u32, 0u64);
        for i in 0..3000 {
            let r0 = dev.reads.get();
            let p = std::format!("/s{}", i % 40);
            if i % 2 == 0 {
                let h = fs.open(&root, &p, OpenMode::Create).unwrap();
                fs.write(&root, h, &[1u8; 4096]).unwrap();
                fs.close(&root, h).unwrap();
            } else {
                let _ = fs.remove(&root, &p);
            }
            let d = dev.reads.get() - r0;
            worst = worst.max(d);
            total += d;
            heavy += u32::from(d > 1000);
        }
        std::println!(
            "{pct}% full, 3000 small ops: worst {worst} reads, {heavy} ops over 1000 reads, mean {}",
            total / 3000
        );
    }
}

/// The idle step moves the allocator's whole-tree scan out of the first write: after a mount and one idle step the first
/// small create is cheap, without it that create pays the scan; the step itself reads only.
#[test]
fn an_idle_step_after_the_mount_takes_the_scan_off_the_first_write() {
    let dev = Sparse::default();
    crate::format_lfs(dev.clone()).unwrap();
    {
        let mut token = LfsToken::new();
        let mut fs = Svc::mount(dev.clone(), &mut token).unwrap();
        let root = fs.grant("/", Rights::READ_WRITE).unwrap();
        fill(&mut fs, &root, 0, 64);
        fs.sync().unwrap();
    }
    let first_create = |idle: bool| {
        let mut token = LfsToken::new();
        let mut fs = Svc::mount(dev.clone(), &mut token).unwrap();
        let root = fs.grant("/", Rights::READ_WRITE).unwrap();
        let w0 = dev.writes.get();
        if idle {
            let r0 = dev.reads.get();
            while fs.idle_step().unwrap() {}
            assert!(dev.reads.get() - r0 > 1000, "one of the steps walks the tree");
            assert_eq!(dev.writes.get(), w0, "an idle step never writes");
        }
        let r0 = dev.reads.get();
        let h = fs.open(&root, "/probe", OpenMode::Create).unwrap();
        fs.write(&root, h, &[1u8; 4096]).unwrap();
        fs.close(&root, h).unwrap();
        dev.reads.get() - r0
    };
    let cold = first_create(false);
    let warm = first_create(true);
    std::println!("first create after a mount on 64 MiB: {cold} reads without the idle step, {warm} with it");
    assert!(cold > 1000 && warm < cold / 5, "{cold} vs {warm}");
}
