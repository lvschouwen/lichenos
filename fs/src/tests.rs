//! Host tests: a RAM block device carrying FAT images the engine itself formatted.

use crate::dev::Adapter;
use crate::*;
use hadris_fat::sync::format;
use hadris_fat::FatKind;
use hadris_fat::FatOptions;
use std::borrow::ToOwned;
use std::vec;
use std::vec::Vec;

/// A RAM disk. `budget` is the number of sector writes left before every write fails (a power cut).
#[derive(Clone)]
struct Ram {
    data: Vec<u8>,
    budget: Option<usize>,
    protected: bool,
}

impl Ram {
    fn new(sectors: usize) -> Self {
        Self { data: vec![0; sectors * SECTOR], budget: None, protected: false }
    }
}

impl BlockDevice for Ram {
    fn sector_count(&self) -> u64 {
        (self.data.len() / SECTOR) as u64
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let at = usize::try_from(lba).map_err(|_| BlockError::OutOfRange)? * SECTOR;
        let src = self.data.get(at..at + buf.len()).ok_or(BlockError::OutOfRange)?;
        buf.copy_from_slice(src);
        Ok(())
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        if self.protected {
            return Err(BlockError::ReadOnly);
        }
        let at = usize::try_from(lba).map_err(|_| BlockError::OutOfRange)? * SECTOR;
        for (i, chunk) in buf.chunks(SECTOR).enumerate() {
            if let Some(b) = self.budget.as_mut() {
                if *b == 0 {
                    return Err(BlockError::Io);
                }
                *b -= 1;
            }
            let dst = self.data.get_mut(at + i * SECTOR..at + (i + 1) * SECTOR).ok_or(BlockError::OutOfRange)?;
            dst.copy_from_slice(chunk);
        }
        Ok(())
    }
    fn writable(&self) -> bool {
        !self.protected
    }
}

fn formatted(sectors: usize, kind: Option<FatKind>) -> Ram {
    let mut ram = Ram::new(sectors);
    let mut opts = FatOptions::new();
    if let Some(k) = kind {
        opts = opts.with_kind(k);
    }
    format(&mut Adapter(&mut ram), &opts).expect("format");
    ram
}

impl BlockDevice for &mut Ram {
    fn sector_count(&self) -> u64 {
        (**self).sector_count()
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        (**self).read_sectors(lba, buf)
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        (**self).write_sectors(lba, buf)
    }
}

fn rw(id: u32, prefix: &str) -> Capability {
    Capability::new(id, prefix, Rights::READ_WRITE).unwrap()
}

fn put<D: BlockDevice, const N: usize>(
    fs: &mut FatService<'_, D, N>,
    cap: &Capability,
    path: &str,
    data: &[u8],
) -> Result<(), FsError> {
    let h = fs.open(cap, path, OpenMode::Create)?;
    let mut done = 0;
    while done < data.len() {
        done += fs.write(cap, h, &data[done..])?;
    }
    fs.close(cap, h)
}

fn get<D: BlockDevice, const N: usize>(
    fs: &mut FatService<'_, D, N>,
    cap: &Capability,
    path: &str,
) -> Result<Vec<u8>, FsError> {
    let h = fs.open(cap, path, OpenMode::Read)?;
    let mut out = Vec::new();
    let mut buf = [0u8; 700];
    loop {
        let n = fs.read(cap, h, &mut buf)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    fs.close(cap, h)?;
    Ok(out)
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 + i / 251) as u8).collect()
}

#[test]
fn round_trip_on_every_fat_kind_across_remount() {
    for (sectors, kind) in [(2880, FatKind::Fat12), (32768, FatKind::Fat16), (80000, FatKind::Fat32)] {
        let ram = formatted(sectors, Some(kind));
        let cap = rw(1, "/");
        let mut token = MountToken::new();
        let mut fs = FatService::<Ram>::mount(ram, &mut token).unwrap();
        let big = pattern(70_000);
        fs.mkdir(&cap, "/apps").unwrap();
        fs.mkdir(&cap, "/apps/A Long Directory Name").unwrap();
        put(&mut fs, &cap, "/apps/A Long Directory Name/Some long file name.txt", &big).unwrap();
        put(&mut fs, &cap, "/SHORT.TXT", b"hi").unwrap();
        assert_eq!(fs.stat(&cap, "/SHORT.TXT").unwrap(), Stat { kind: FileKind::File, size: 2 });
        let ram = fs.unmount().unwrap();

        let mut token = MountToken::new();
        let mut fs = FatService::<Ram>::mount(ram, &mut token).unwrap();
        let long = "/apps/A Long Directory Name/Some long file name.txt";
        assert_eq!(get(&mut fs, &cap, long).unwrap(), big, "{kind:?}");
        assert_eq!(get(&mut fs, &cap, "/short.txt").unwrap(), b"hi");
        // append and seek
        let h = fs.open(&cap, "/SHORT.TXT", OpenMode::Append).unwrap();
        fs.write(&cap, h, b"!!").unwrap();
        assert_eq!(fs.seek(&cap, h, SeekFrom::End(0)).unwrap(), 4);
        fs.close(&cap, h).unwrap();
        assert_eq!(get(&mut fs, &cap, "/SHORT.TXT").unwrap(), b"hi!!");
        let h = fs.open(&cap, "/SHORT.TXT", OpenMode::Update).unwrap();
        fs.seek(&cap, h, SeekFrom::Start(1)).unwrap();
        fs.write(&cap, h, b"O").unwrap();
        fs.close(&cap, h).unwrap();
        assert_eq!(get(&mut fs, &cap, "/SHORT.TXT").unwrap(), b"hO!!");
        // rename then remove
        fs.rename(&cap, "/SHORT.TXT", "/apps/moved.txt").unwrap();
        assert_eq!(fs.stat(&cap, "/SHORT.TXT"), Err(FsError::NotFound));
        assert_eq!(get(&mut fs, &cap, "/apps/moved.txt").unwrap(), b"hO!!");
        assert_eq!(fs.remove(&cap, "/apps"), Err(FsError::NotEmpty));
        fs.remove(&cap, "/apps/moved.txt").unwrap();
        assert_eq!(fs.stat(&cap, "/apps/moved.txt"), Err(FsError::NotFound));
    }
}

#[test]
fn readdir_is_cursor_based_and_bounded() {
    let mut token = MountToken::new();
    let mut fs = FatService::<Ram>::mount(formatted(32768, None), &mut token).unwrap();
    let cap = rw(1, "/");
    for i in 0..10 {
        put(&mut fs, &cap, &std::format!("/file number {i}.dat"), b"x").unwrap();
    }
    fs.mkdir(&cap, "/sub").unwrap();
    let mut seen = Vec::new();
    let (mut cursor, mut calls) = (0u64, 0);
    loop {
        let mut out = [DirEntry::EMPTY; 3];
        let r = fs.readdir(&cap, "/", cursor, &mut out).unwrap();
        assert!(r.count <= 3);
        seen.extend(out[..r.count].iter().map(|e| (e.name().to_owned(), e.kind)));
        calls += 1;
        match r.next {
            Some(c) => cursor = c,
            None => break,
        }
    }
    assert!(calls >= 4);
    assert_eq!(seen.len(), 11);
    assert!(seen.contains(&("file number 7.dat".to_owned(), FileKind::File)));
    assert!(seen.contains(&("sub".to_owned(), FileKind::Dir)));
    assert_eq!(fs.readdir(&cap, "/", 0, &mut []), Err(FsError::Invalid));
    // A forged cursor is bounded by the engine, not a panic.
    let mut out = [DirEntry::EMPTY; 3];
    assert!(fs.readdir(&cap, "/", u64::MAX, &mut out).is_ok());
}

#[test]
fn requests_outside_the_capability_are_refused() {
    let mut token = MountToken::new();
    let mut fs = FatService::<Ram>::mount(formatted(32768, None), &mut token).unwrap();
    let root = rw(1, "/");
    fs.mkdir(&root, "/apps").unwrap();
    fs.mkdir(&root, "/apps/Doom Game").unwrap();
    fs.mkdir(&root, "/secrets").unwrap();
    put(&mut fs, &root, "/secrets/key.txt", b"k").unwrap();
    put(&mut fs, &root, "/apps/Doom Game/wad.dat", b"w").unwrap();
    let app = rw(2, "/apps/doom game"); // case-insensitive prefix match
    assert_eq!(get(&mut fs, &app, "/APPS/DOOM GAME/wad.dat").unwrap(), b"w");
    for denied in [
        "/secrets/key.txt",
        "/apps/Doom Game2/x",
        "/apps/Doom",
        "/apps",
        "/",
        "/apps/DOOMGA~1/wad.dat", // 8.3 alias of the same directory: a different spelling, out of scope
    ] {
        assert_eq!(fs.open(&app, denied, OpenMode::Read).err(), Some(FsError::Denied), "{denied}");
        assert_eq!(fs.stat(&app, denied), Err(FsError::Denied), "{denied}");
        assert_eq!(fs.mkdir(&app, denied), Err(FsError::Denied), "{denied}");
        assert_eq!(fs.remove(&app, denied), Err(FsError::Denied), "{denied}");
    }
    let mut out = [DirEntry::EMPTY; 4];
    assert_eq!(fs.readdir(&app, "/apps", 0, &mut out), Err(FsError::Denied));
    // Traversal and malformed paths are refused before any lookup.
    for bad in [
        "/apps/Doom Game/../../secrets/key.txt",
        "/apps/Doom Game/./wad.dat",
        "apps/Doom Game/wad.dat",
        "/apps/Doom Game//wad.dat",
        "/apps/Doom Game/",
        "/apps/Doom Game/a\\b",
        "",
    ] {
        assert_eq!(fs.open(&app, bad, OpenMode::Read).err(), Some(FsError::BadPath), "{bad:?}");
    }
    // Rename: both ends must be inside; the capability's own root never moves or goes.
    assert_eq!(fs.rename(&app, "/apps/Doom Game/wad.dat", "/secrets/stolen.dat"), Err(FsError::Denied));
    assert_eq!(fs.rename(&app, "/secrets/key.txt", "/apps/Doom Game/key.txt"), Err(FsError::Denied));
    assert_eq!(fs.rename(&app, "/apps/Doom Game", "/apps/Doom Game/inner"), Err(FsError::Denied));
    assert_eq!(fs.remove(&app, "/apps/Doom Game"), Err(FsError::Denied));
    assert_eq!(get(&mut fs, &root, "/secrets/key.txt").unwrap(), b"k");
    // Rights: a read-only capability cannot write, even through a handle.
    let ro = Capability::new(3, "/apps/Doom Game", Rights::READ).unwrap();
    assert_eq!(fs.open(&ro, "/apps/Doom Game/wad.dat", OpenMode::Update).err(), Some(FsError::Denied));
    assert_eq!(fs.mkdir(&ro, "/apps/Doom Game/new"), Err(FsError::Denied));
    // Handles belong to the capability that opened them.
    let h = fs.open(&app, "/apps/Doom Game/wad.dat", OpenMode::Read).unwrap();
    let mut b = [0u8; 4];
    assert_eq!(fs.read(&root, h, &mut b), Err(FsError::BadHandle));
    assert_eq!(fs.close(&root, h), Err(FsError::BadHandle));
    assert_eq!(fs.write(&app, h, b"x"), Err(FsError::Denied)); // opened read-only
    fs.close(&app, h).unwrap();
    assert_eq!(fs.read(&app, h, &mut b), Err(FsError::BadHandle)); // stale after close
}

#[test]
fn open_file_limit_is_enforced() {
    let mut token = MountToken::new();
    let mut fs = FatService::<Ram, 2>::mount(formatted(32768, None), &mut token).unwrap();
    let cap = rw(1, "/");
    let a = fs.open(&cap, "/a", OpenMode::Create).unwrap();
    let _b = fs.open(&cap, "/b", OpenMode::Create).unwrap();
    assert_eq!(fs.open(&cap, "/c", OpenMode::Create).err(), Some(FsError::TooManyOpen));
    fs.close(&cap, a).unwrap();
    let a2 = fs.open(&cap, "/c", OpenMode::Create).unwrap();
    assert_ne!(a, a2); // generation moved on
}

#[test]
fn full_disk_reports_no_space_and_recovers() {
    let mut token = MountToken::new();
    let mut fs = FatService::<Ram>::mount(formatted(2880, Some(FatKind::Fat12)), &mut token).unwrap();
    let cap = rw(1, "/");
    let chunk = pattern(4096);
    let mut files = 0;
    let err = loop {
        match put(&mut fs, &cap, &std::format!("/f{files}"), &[chunk.clone(), chunk.clone()].concat()) {
            Ok(()) => files += 1,
            Err(e) => break e,
        }
        assert!(files < 1000, "disk never filled");
    };
    assert_eq!(err, FsError::NoSpace);
    assert!(files > 100);
    assert_eq!(get(&mut fs, &cap, "/f0").unwrap().len(), 8192);
    fs.remove(&cap, "/f3").unwrap();
    // The failed file may have left a partial entry; removing it must work and free its clusters.
    let _ = fs.remove(&cap, &std::format!("/f{files}"));
    put(&mut fs, &cap, "/again", &chunk).unwrap();
    assert_eq!(get(&mut fs, &cap, "/again").unwrap(), chunk);
}

#[test]
fn corrupt_boot_sector_never_panics() {
    let good = formatted(32768, Some(FatKind::Fat16));
    let cap = rw(1, "/");
    // Whole-sector garbage, zeros and the missing signature.
    for fill in [None, Some(0x00u8), Some(0xFF), Some(0xAA)] {
        let mut ram = good.clone();
        match fill {
            Some(b) => ram.data[..SECTOR].fill(b),
            None => ram.data[510] = 0,
        }
        let mut token = MountToken::new();
        assert!(FatService::<Ram>::mount(ram, &mut token).is_err());
    }
    // Every BPB byte flipped to hostile values, then a few operations on whatever still mounts.
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let (mut mounted, mut refused) = (0, 0);
    for _ in 0..1500 {
        let mut ram = good.clone();
        for _ in 0..1 + next() % 4 {
            let at = (next() % 64) as usize;
            ram.data[at] = [0x00, 0xFF, 0x01, 0x80, next() as u8][(next() % 5) as usize];
        }
        let mut token = MountToken::new();
        match FatService::<Ram>::mount(ram, &mut token) {
            Err(_) => refused += 1,
            Ok(mut fs) => {
                mounted += 1;
                let mut out = [DirEntry::EMPTY; 8];
                let _ = fs.readdir(&cap, "/", 0, &mut out);
                let _ = fs.stat(&cap, "/x");
                let _ = put(&mut fs, &cap, "/probe", &pattern(3000));
                let _ = get(&mut fs, &cap, "/probe");
            }
        }
    }
    assert!(refused > 100 && mounted > 0, "refused {refused}, mounted {mounted}");
}

#[test]
fn power_cut_during_a_write_leaves_old_data_intact_and_mountable() {
    let cap = rw(1, "/");
    let old = pattern(9000);
    let base = {
        let mut token = MountToken::new();
        let mut fs = FatService::<Ram>::mount(formatted(32768, None), &mut token).unwrap();
        put(&mut fs, &cap, "/keep.bin", &old).unwrap();
        fs.unmount().unwrap()
    };
    let mut intact = 0;
    for budget in 0..60 {
        let mut ram = base.clone();
        ram.budget = Some(budget);
        {
            let mut token = MountToken::new();
            let mut fs = FatService::<&mut Ram>::mount(&mut ram, &mut token).unwrap_or_else(|_| unreachable!());
            // The work under test: a new file, an overwrite of another, a delete.
            let _ = put(&mut fs, &cap, "/new.bin", &pattern(20_000));
            let _ = put(&mut fs, &cap, "/tmp.bin", &pattern(5000));
            let _ = fs.remove(&cap, "/tmp.bin");
            let _ = fs.sync(); // dropping without unmount is the power cut
        }
        ram.budget = None;
        let mut token = MountToken::new();
        let mut fs = FatService::<Ram>::mount(ram, &mut token).expect("remounts after a power cut");
        if get(&mut fs, &cap, "/keep.bin").is_ok_and(|d| d == old) {
            intact += 1;
        }
        // A listing of the damaged volume must not panic either.
        let mut out = [DirEntry::EMPTY; 8];
        let _ = fs.readdir(&cap, "/", 0, &mut out);
    }
    assert_eq!(intact, 60, "an untouched file must survive any cut");
}

#[test]
fn write_protected_card_mounts_read_only() {
    let mut ram = formatted(32768, None);
    let cap = rw(1, "/");
    {
        let mut token = MountToken::new();
        let mut fs = FatService::<&mut Ram>::mount(&mut ram, &mut token).unwrap();
        put(&mut fs, &cap, "/a.txt", b"a").unwrap();
        fs.sync().unwrap();
    }
    ram.protected = true;
    let mut token = MountToken::new();
    let mut fs = FatService::<Ram>::mount(ram, &mut token).unwrap();
    assert_eq!(get(&mut fs, &cap, "/a.txt").unwrap(), b"a");
    assert_eq!(put(&mut fs, &cap, "/b.txt", b"b"), Err(FsError::ReadOnly));
}

#[test]
fn partitioned_card_mounts_through_the_mbr() {
    let (start, count) = (2048u64, 30_000u64);
    let mut ram = Ram::new(32768);
    let win = crate::block::Window { dev: &mut ram, start, count };
    format(&mut Adapter(win), &FatOptions::new()).unwrap();
    let mut mbr = [0u8; SECTOR];
    mbr[0] = 0xFA;
    mbr[446 + 4] = 0x0C;
    mbr[446 + 8..446 + 12].copy_from_slice(&(start as u32).to_le_bytes());
    mbr[446 + 12..446 + 16].copy_from_slice(&(count as u32).to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    ram.write_sectors(0, &mbr).unwrap();
    let cap = rw(1, "/");
    let mut token = MountToken::new();
    let mut fs = FatService::<Ram>::mount(ram.clone(), &mut token).unwrap();
    put(&mut fs, &cap, "/p.txt", b"part").unwrap();
    fs.sync().unwrap();
    assert_eq!(get(&mut fs, &cap, "/p.txt").unwrap(), b"part");
    // A table entry reaching past the card is refused.
    let mut bad = ram;
    bad.data[446 + 12..446 + 16].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut token = MountToken::new();
    assert_eq!(FatService::<Ram>::mount(bad, &mut token).err(), Some(MountError::Corrupt));
}

#[test]
fn prefix_matching_is_component_wise() {
    let p = Prefix::new("/apps/doom").unwrap();
    assert!(p.covers("/apps/doom") && p.covers("/APPS/Doom/x/y"));
    assert!(!p.covers("/apps/doom2") && !p.covers("/apps") && !p.covers("/apps/doo"));
    assert!(!p.covers_below("/apps/doom") && p.covers_below("/apps/doom/a"));
    assert!(Prefix::new("/").unwrap().covers("/anything"));
    assert!(Prefix::new("/a/").is_err() && Prefix::new("a").is_err() && Prefix::new("/a/../b").is_err());
}

#[test]
fn write_only_capability_cannot_read() {
    let mut token = MountToken::new();
    let mut fs = FatService::<Ram>::mount(formatted(32768, None), &mut token).unwrap();
    let root = fs.grant("/", Rights::READ_WRITE).unwrap();
    put(&mut fs, &root, "/secret.txt", b"classified").unwrap();
    let wo = fs.grant("/", Rights { read: false, write: true }).unwrap();
    assert_eq!(fs.open(&wo, "/secret.txt", OpenMode::Update).err(), Some(FsError::Denied));
    assert_eq!(fs.open(&wo, "/secret.txt", OpenMode::Read).err(), Some(FsError::Denied));
    assert_eq!(fs.stat(&wo, "/secret.txt"), Err(FsError::Denied));
    // Create and Append handles are write-only: read() on them is refused.
    let h = fs.open(&wo, "/out.txt", OpenMode::Create).unwrap();
    let mut b = [0u8; 8];
    assert_eq!(fs.read(&wo, h, &mut b), Err(FsError::Denied));
    fs.write(&wo, h, b"ok").unwrap();
    fs.close(&wo, h).unwrap();
    let h = fs.open(&root, "/out.txt", OpenMode::Append).unwrap();
    assert_eq!(fs.read(&root, h, &mut b), Err(FsError::Denied));
}

#[test]
fn revoked_capability_frees_its_handles_and_ids_are_never_reused() {
    let mut token = MountToken::new();
    let mut fs = FatService::<Ram, 2>::mount(formatted(32768, None), &mut token).unwrap();
    let a = fs.grant("/", Rights::READ_WRITE).unwrap();
    let h = fs.open(&a, "/a.txt", OpenMode::Create).unwrap();
    fs.write(&a, h, b"data").unwrap();
    let h2 = fs.open(&a, "/b.txt", OpenMode::Create).unwrap();
    fs.revoke(a).unwrap();
    // Both slots are free again, the data was flushed by the close, and a new capability cannot use the old handles.
    let b = fs.grant("/", Rights::READ_WRITE).unwrap();
    let mut buf = [0u8; 4];
    assert_eq!(fs.read(&b, h, &mut buf), Err(FsError::BadHandle));
    assert_eq!(fs.close(&b, h2), Err(FsError::BadHandle));
    assert_eq!(get(&mut fs, &b, "/a.txt").unwrap(), b"data");
    let _x = fs.open(&b, "/x", OpenMode::Create).unwrap();
    let _y = fs.open(&b, "/y", OpenMode::Create).unwrap();
    let c = fs.grant("/", Rights::READ_WRITE).unwrap();
    assert_ne!(b.id(), c.id());
    assert_eq!(fs.read(&c, _x, &mut buf), Err(FsError::BadHandle));
}

#[test]
fn capabilities_do_not_match_handles_of_another_mount() {
    let (mut ta, mut tb) = (MountToken::new(), MountToken::new());
    let mut a = FatService::<Ram>::mount(formatted(32768, None), &mut ta).unwrap();
    let mut b = FatService::<Ram>::mount(formatted(32768, None), &mut tb).unwrap();
    let ca = a.grant("/", Rights::READ_WRITE).unwrap();
    let cb = b.grant("/", Rights::READ_WRITE).unwrap();
    assert_ne!(ca.id(), cb.id());
    // Same slot index and generation on both mounts: only the owner id tells them apart.
    let ha = a.open(&ca, "/a.txt", OpenMode::Create).unwrap();
    let hb = b.open(&cb, "/b.txt", OpenMode::Create).unwrap();
    assert_eq!(ha, hb);
    let mut buf = [0u8; 4];
    assert_eq!(b.write(&ca, ha, b"x"), Err(FsError::BadHandle));
    assert_eq!(b.read(&ca, ha, &mut buf), Err(FsError::BadHandle));
    assert_eq!(b.close(&ca, ha), Err(FsError::BadHandle));
    b.close(&cb, hb).unwrap();
}

/// A device whose writes can be switched off and on while a service holds it.
struct Flaky {
    ram: Ram,
    fail: std::rc::Rc<std::cell::Cell<bool>>,
}

impl BlockDevice for Flaky {
    fn sector_count(&self) -> u64 {
        self.ram.sector_count()
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.ram.read_sectors(lba, buf)
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        if self.fail.get() {
            return Err(BlockError::Io);
        }
        self.ram.write_sectors(lba, buf)
    }
}

#[test]
fn failed_close_does_not_leak_engine_slots() {
    let fail = std::rc::Rc::new(std::cell::Cell::new(false));
    let dev = Flaky { ram: formatted(32768, None), fail: fail.clone() };
    let mut token = MountToken::new();
    let mut fs = FatService::<Flaky, 2>::mount(dev, &mut token).unwrap();
    let cap = fs.grant("/", Rights::READ_WRITE).unwrap();
    for round in 0..4 {
        let a = fs.open(&cap, "/a", OpenMode::Create).unwrap();
        let b = fs.open(&cap, "/b", OpenMode::Create).unwrap();
        fs.write(&cap, a, &pattern(3000)).unwrap();
        fs.write(&cap, b, &pattern(3000)).unwrap();
        fail.set(true);
        assert!(fs.close(&cap, a).is_err(), "round {round}");
        assert!(fs.close(&cap, b).is_err());
        fail.set(false);
    }
    // The card works again: every request that needs an engine slot recovers it, nothing says TooManyOpen or Busy.
    let c = fs.open(&cap, "/c", OpenMode::Create).unwrap();
    fs.close(&cap, c).unwrap();
    fs.remove(&cap, "/c").unwrap();
    fs.rename(&cap, "/a", "/a2").unwrap();
    // Revoke takes the same path.
    let d = fs.grant("/", Rights::READ_WRITE).unwrap();
    let h = fs.open(&d, "/d", OpenMode::Create).unwrap();
    fs.write(&d, h, &pattern(100)).unwrap();
    fail.set(true);
    assert!(fs.revoke(d).is_err());
    fail.set(false);
    let e = fs.open(&cap, "/e", OpenMode::Create).unwrap();
    fs.close(&cap, e).unwrap();
}

#[test]
fn grub_style_mbr_is_not_taken_for_a_bare_volume() {
    let (start, count) = (2048u64, 30_000u64);
    let mut mbr = [0u8; SECTOR];
    mbr[..3].copy_from_slice(&[0xEB, 0x63, 0x90]); // GRUB's jump
    mbr[446 + 4] = 0x0C;
    mbr[446 + 8..446 + 12].copy_from_slice(&(start as u32).to_le_bytes());
    mbr[446 + 12..446 + 16].copy_from_slice(&(count as u32).to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    assert_eq!(find_fat_partition(&mbr, 32768), Some(Partition { start, count }));
    // A real boot sector (jump plus sane BPB) is still the bare volume.
    let mut bpb = [0u8; SECTOR];
    bpb[..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
    bpb[11..13].copy_from_slice(&512u16.to_le_bytes());
    bpb[13] = 4;
    bpb[14] = 1;
    bpb[16] = 2;
    bpb[510] = 0x55;
    bpb[511] = 0xAA;
    assert_eq!(find_fat_partition(&bpb, 32768), Some(Partition { start: 0, count: 32768 }));
    bpb[13] = 3; // sectors per cluster not a power of two: not a volume, and no table either
    assert_eq!(find_fat_partition(&bpb, 32768), None);
}

#[test]
fn mount_reports_blank_unknown_and_corrupt_apart_and_writes_nothing() {
    let good = formatted(32768, Some(FatKind::Fat16));
    let mut cases: Vec<(&str, Ram, MountError)> = Vec::new();
    cases.push(("blank", Ram::new(32768), MountError::Blank));
    // a file system written straight on the card: ext4 leaves its first 1024 bytes empty
    for at in [1024, 64 * 1024 - 1] {
        let mut late = Ram::new(32768);
        late.data[at] = 0x53;
        cases.push(("data after an empty sector 0", late, MountError::Foreign));
    }
    let mut nosig = good.clone();
    nosig.data[510] = 0;
    cases.push(("no signature", nosig, MountError::Foreign));
    let mut table_only = Ram::new(32768);
    table_only.data[510] = 0x55;
    table_only.data[511] = 0xAA;
    table_only.data[446 + 4] = 0x83; // a Linux partition: unknown, not damaged FAT
    cases.push(("foreign table", table_only, MountError::Foreign));
    let mut past_end = Ram::new(32768);
    past_end.data[510] = 0x55;
    past_end.data[511] = 0xAA;
    past_end.data[446 + 4] = 0x06;
    past_end.data[446 + 12..446 + 16].copy_from_slice(&u32::MAX.to_le_bytes());
    cases.push(("fat entry past the end", past_end, MountError::Corrupt));
    for (name, ram, want) in cases {
        let before = ram.data.clone();
        let mut probe = ram;
        let mut token = MountToken::new();
        let got = FatService::<&mut Ram>::mount(&mut probe, &mut token).err();
        assert_eq!(got, Some(want), "{name}");
        assert_eq!(probe.data, before, "{name}: a failed mount must not write");
        assert_eq!(FsError::from(want), FsError::Corrupt);
    }
}

#[test]
fn free_space_shrinks_with_data_and_truncate_resizes() {
    let mut token = MountToken::new();
    let mut fs = FatService::<Ram>::mount(formatted(32768, None), &mut token).unwrap();
    let cap = rw(1, "/");
    let before = fs.free_space().unwrap();
    put(&mut fs, &cap, "/f.bin", &pattern(20000)).unwrap();
    assert!(fs.free_space().unwrap() + 20000 <= before + 4096);
    let h = fs.open(&cap, "/f.bin", OpenMode::Update).unwrap();
    fs.truncate(&cap, h, 100).unwrap();
    fs.close(&cap, h).unwrap();
    assert_eq!(fs.stat(&cap, "/f.bin").unwrap().size, 100);
    assert!(fs.free_space().unwrap() > before - 8192);
}
