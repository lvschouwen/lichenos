//! The hybrid card (#832, #840): a small LittleFS system partition and FAT bulk data on one card, behind one
//! [`Backend`]. The first path component routes: `sys`, `apps` and `data` (byte-exact, lower case) belong to LittleFS,
//! every other path to FAT, so the paths of today's FAT-only cards (`/sd/...`) are unchanged. `/` itself lists both.
//!
//! The card's MBR says what exists: a partition of type [`LFS_TYPE`] is the system volume, a FAT partition the bulk
//! volume. Either may be missing (a FAT-only card serves as it always did, system paths then answer `NotFound`), but a
//! partition that claims its format and fails to mount fails the whole mount (as `Corrupt`, never as blank): the owner
//! is told, nothing is repaired.
//! A mount reads only (#836). Provisioning ([`format_hybrid`]) is an explicit act, never a mount's.

use crate::backend::{Backend, MountError};
use crate::block::{BlockDevice, Window, SECTOR};
use crate::error::FsError;
use crate::fat::{FatBackend, MountToken};
use crate::fatcheck::{Inspected, Watch};
use crate::lfs::{LfsBackend, LfsFile, LfsToken};
use crate::mbr::{claims_fat, find_fat_partition, find_lfs_partition, lfs_overlaps, LFS_TYPE};
use crate::service::{DirEntry, FileKind, OpenMode, Place, ReadDir, SeekFrom, Stat};

/// Top-level directories that live on the LittleFS volume.
pub const SYS_ROOTS: [&str; 3] = ["sys", "apps", "data"];
const SYS_PATHS: [&str; 3] = ["/sys", "/apps", "/data"];

/// Which volume a path lies in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Route {
    Root,
    Sys,
    Bulk,
}

fn route(path: &str) -> Route {
    match path.trim_start_matches('/').split('/').next() {
        None | Some("") => Route::Root,
        Some(first) if SYS_ROOTS.contains(&first) => Route::Sys,
        Some(_) => Route::Bulk,
    }
}

/// A listing cursor past the FAT root's entries: the virtual `sys`/`apps`/`data` directories, by index.
const VIRTUAL: u64 = 1 << 62;

/// Both engines' mount memory.
pub struct HybridToken<D: BlockDevice + Clone + 'static, const FILES: usize> {
    lfs: LfsToken<Window<D>, FILES>,
    fat: MountToken,
}

impl<D: BlockDevice + Clone + 'static, const FILES: usize> HybridToken<D, FILES> {
    pub const fn new() -> Self {
        Self { lfs: LfsToken::new(), fat: MountToken::new() }
    }
}

impl<D: BlockDevice + Clone + 'static, const FILES: usize> Default for HybridToken<D, FILES> {
    fn default() -> Self {
        Self::new()
    }
}

/// An open file on whichever volume holds it.
pub enum HybridFile<'m, D: BlockDevice + Clone + 'static, const FILES: usize> {
    Sys(LfsFile),
    Bulk(<FatBackend<'m, D, FILES> as Backend<'m, FILES>>::File),
}

/// The hybrid volume: either side may be absent.
pub struct HybridBackend<'m, D: BlockDevice + Clone + 'static, const FILES: usize> {
    sys: Option<LfsBackend<'m, Window<D>, FILES>>,
    bulk: Option<FatBackend<'m, D, FILES>>,
}

impl<'m, D: BlockDevice + Clone + 'static, const FILES: usize> HybridBackend<'m, D, FILES> {
    fn sys(&mut self) -> Result<&mut LfsBackend<'m, Window<D>, FILES>, FsError> {
        self.sys.as_mut().ok_or(FsError::NotFound)
    }

    fn bulk(&mut self) -> Result<&mut FatBackend<'m, D, FILES>, FsError> {
        self.bulk.as_mut().ok_or(FsError::NotFound)
    }

    /// The first `out.len()` entries of `/` from `cursor`: FAT's root (minus names the system volume owns), then the
    /// system directories that exist. The cursor is FAT's own, or `VIRTUAL | index` once FAT's listing is done.
    fn list_root(&mut self, cursor: u64, out: &mut [DirEntry]) -> Result<ReadDir, FsError> {
        let mut count = 0;
        let mut next = None;
        if cursor < VIRTUAL
            && let Some(bulk) = self.bulk.as_mut()
        {
            let r = bulk.readdir("/", cursor, out)?;
            // a FAT entry named exactly like a system directory is unreachable (the path routes to LittleFS): not listed
            for i in 0..r.count {
                if !SYS_ROOTS.contains(&out[i].name()) {
                    out[count] = out[i];
                    count += 1;
                }
            }
            if r.next.is_some() {
                return Ok(ReadDir { count, next: r.next });
            }
        }
        let mut i = if cursor >= VIRTUAL { (cursor - VIRTUAL) as usize } else { 0 };
        while i < SYS_ROOTS.len() {
            let exists = self.sys.as_mut().is_some_and(|s| s.stat(SYS_PATHS[i]).is_ok());
            if exists {
                if count == out.len() {
                    next = Some(VIRTUAL + i as u64);
                    break;
                }
                let _ = out[count].set(SYS_ROOTS[i].chars(), FileKind::Dir, 0);
                count += 1;
            }
            i += 1;
        }
        Ok(ReadDir { count, next })
    }
}

/// A partition the table lists and that has nothing on it, or something else, is damage: the card is not blank, and a
/// format that names `blank` or `foreign` must not reach the volume next to it.
fn listed(e: MountError) -> MountError {
    match e {
        MountError::Blank | MountError::Foreign => MountError::Corrupt,
        other => other,
    }
}

/// What the card's first sector says about the system partition, and what FAT claims of it.
struct Layout {
    lfs: Option<crate::mbr::Partition>,
    fat: bool,
}

fn layout<D: BlockDevice>(dev: &mut D) -> Result<Layout, MountError> {
    let mut s0 = [0u8; SECTOR];
    dev.read_sectors(0, &mut s0).map_err(|_| MountError::Failed(FsError::Io))?;
    let total = dev.sector_count();
    if lfs_overlaps(&s0, total) {
        return Err(MountError::Corrupt);
    }
    Ok(Layout { lfs: find_lfs_partition(&s0, total), fat: find_fat_partition(&s0, total).is_some() || claims_fat(&s0) })
}

impl<'m, D: BlockDevice + Clone + 'static, const FILES: usize> Backend<'m, FILES> for HybridBackend<'m, D, FILES> {
    type Dev = D;
    type Token = HybridToken<D, FILES>;
    type File = HybridFile<'m, D, FILES>;

    fn case_sensitive(path: &str) -> bool {
        route(path) == Route::Sys
    }

    fn mount(mut dev: D, token: &'m mut HybridToken<D, FILES>) -> Result<Self, MountError> {
        let found = layout(&mut dev)?;
        let HybridToken { lfs, fat } = token;
        let sys = match found.lfs {
            Some(p) => {
                let window = Window { dev: dev.clone(), start: p.start, count: p.count };
                Some(LfsBackend::mount(window, lfs).map_err(listed)?)
            }
            None => None,
        };
        // No FAT either: the plain FAT mount names why (blank, foreign, damaged) for a card with neither volume.
        let bulk = if found.fat || sys.is_none() { Some(FatBackend::mount(dev, fat)?) } else { None };
        Ok(Self { sys, bulk })
    }

    fn provision(dev: D, sys_sectors: u64, token: &mut HybridToken<D, FILES>) -> Result<(), FsError> {
        format_hybrid_in(dev, sys_sectors, token)
    }

    /// The bulk volume only: LittleFS has no such mark, and its writes are whole or not there.
    fn inspect(
        mut dev: D,
        token: &mut HybridToken<D, FILES>,
        scratch: &mut [u8],
        watch: &mut dyn Watch,
    ) -> Result<Inspected, FsError> {
        if !layout(&mut dev)?.fat {
            return Err(FsError::Unsupported);
        }
        FatBackend::<D, FILES>::inspect(dev, &mut token.fat, scratch, watch)
    }

    fn unclosed(&self) -> Option<bool> {
        self.bulk.as_ref()?.unclosed()
    }

    fn unmount(self) -> Result<D, FsError> {
        let sys = self.sys.map(Backend::unmount).transpose();
        let bulk = self.bulk.map(Backend::unmount).transpose();
        match (sys, bulk) {
            (Err(e), _) | (_, Err(e)) => Err(e),
            (_, Ok(Some(dev))) => Ok(dev),
            (Ok(Some(window)), Ok(None)) => Ok(window.dev),
            (Ok(None), Ok(None)) => Err(FsError::Io),
        }
    }

    fn idle_step(&mut self) -> Result<bool, FsError> {
        if let Some(s) = self.sys.as_mut()
            && s.idle_step()?
        {
            return Ok(true);
        }
        match self.bulk.as_mut() {
            Some(b) => b.idle_step(),
            None => Ok(false),
        }
    }

    /// The count of the volume `path` is on: a data directory is on the system volume, the rest on the bulk one.
    fn known_space(&mut self, path: &str) -> Result<Option<(u64, u64)>, FsError> {
        match (route(path), self.sys.as_mut(), self.bulk.as_mut()) {
            (Route::Sys, Some(s), _) => s.known_space(path),
            (Route::Bulk | Route::Root, _, Some(b)) => b.known_space(path),
            (_, Some(s), None) => s.known_space(path),
            _ => Err(FsError::NotFound),
        }
    }

    fn sync(&mut self) -> Result<(), FsError> {
        let a = self.sys.as_mut().map_or(Ok(()), |s| s.sync());
        let b = self.bulk.as_mut().map_or(Ok(()), |s| s.sync());
        a.and(b)
    }

    fn sync_file(&mut self, file: &Self::File) -> Result<(), FsError> {
        match file {
            HybridFile::Sys(f) => self.sys()?.sync_file(f),
            HybridFile::Bulk(f) => self.bulk()?.sync_file(f),
        }
    }

    fn flush(&mut self) -> Result<(), FsError> {
        let a = self.sys.as_mut().map_or(Ok(()), |s| s.flush());
        let b = self.bulk.as_mut().map_or(Ok(()), |s| s.flush());
        a.and(b)
    }

    fn rest(&mut self, file: &Self::File) -> Result<u64, FsError> {
        match file {
            HybridFile::Sys(f) => self.sys()?.rest(f),
            HybridFile::Bulk(f) => self.bulk()?.rest(f),
        }
    }

    fn settle(&mut self, file: &Self::File, max: u64) -> Result<(), FsError> {
        match file {
            HybridFile::Sys(f) => self.sys()?.settle(f, max),
            HybridFile::Bulk(f) => self.bulk()?.settle(f, max),
        }
    }

    fn abandon(&mut self, file: Self::File) -> Result<(), FsError> {
        match file {
            HybridFile::Sys(f) => self.sys()?.abandon(f),
            HybridFile::Bulk(f) => self.bulk()?.abandon(f),
        }
    }

    /// The bulk volume's free space (what clients ask it for), else the system volume's.
    fn free_space(&mut self) -> Result<u64, FsError> {
        match self.bulk.as_mut() {
            Some(b) => b.free_space(),
            None => self.sys()?.free_space(),
        }
    }

    fn stat(&mut self, path: &str) -> Result<Stat, FsError> {
        match route(path) {
            Route::Root => Ok(Stat { kind: FileKind::Dir, size: 0 }),
            Route::Sys => self.sys()?.stat(path),
            Route::Bulk => self.bulk()?.stat(path),
        }
    }

    fn readdir(&mut self, path: &str, cursor: u64, out: &mut [DirEntry]) -> Result<ReadDir, FsError> {
        self.readdir_from(path, cursor, &mut Place::none(), out)
    }

    fn readdir_from(
        &mut self,
        path: &str,
        cursor: u64,
        place: &mut Place,
        out: &mut [DirEntry],
    ) -> Result<ReadDir, FsError> {
        match route(path) {
            Route::Root => self.list_root(cursor, out),
            Route::Sys => self.sys()?.readdir_from(path, cursor, place, out),
            Route::Bulk => self.bulk()?.readdir(path, cursor, out),
        }
    }

    fn must_wait(&self, path: &str, takes: bool) -> bool {
        route(path) == Route::Sys && self.sys.as_ref().is_some_and(|s| s.must_wait(path, takes))
    }

    fn must_wait_file(&self, file: &Self::File, writes: bool) -> bool {
        match file {
            HybridFile::Sys(f) => self.sys.as_ref().is_some_and(|s| s.must_wait_file(f, writes)),
            HybridFile::Bulk(_) => false,
        }
    }

    fn search_step(&mut self) -> Result<(), FsError> {
        self.sys.as_mut().map_or(Ok(()), |s| s.search_step())
    }

    fn mkdir(&mut self, path: &str) -> Result<(), FsError> {
        match route(path) {
            Route::Root => Err(FsError::Exists),
            Route::Sys => self.sys()?.mkdir(path),
            Route::Bulk => self.bulk()?.mkdir(path),
        }
    }

    fn remove(&mut self, path: &str) -> Result<(), FsError> {
        match route(path) {
            Route::Root => Err(FsError::Invalid),
            Route::Sys => self.sys()?.remove(path),
            Route::Bulk => self.bulk()?.remove(path),
        }
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<(), FsError> {
        match (route(from), route(to)) {
            (Route::Sys, Route::Sys) => self.sys()?.rename(from, to),
            (Route::Bulk, Route::Bulk) => self.bulk()?.rename(from, to),
            // a move between two volumes is a copy, not a rename
            _ => Err(FsError::Unsupported),
        }
    }

    fn open(&mut self, path: &str, mode: OpenMode) -> Result<Self::File, FsError> {
        match route(path) {
            Route::Root => Err(FsError::IsADirectory),
            Route::Sys => self.sys()?.open(path, mode).map(HybridFile::Sys),
            Route::Bulk => self.bulk()?.open(path, mode).map(HybridFile::Bulk),
        }
    }

    fn read(&mut self, file: &Self::File, buf: &mut [u8]) -> Result<usize, FsError> {
        match file {
            HybridFile::Sys(f) => self.sys()?.read(f, buf),
            HybridFile::Bulk(f) => self.bulk()?.read(f, buf),
        }
    }

    fn write(&mut self, file: &Self::File, data: &[u8]) -> Result<usize, FsError> {
        match file {
            HybridFile::Sys(f) => self.sys()?.write(f, data),
            HybridFile::Bulk(f) => self.bulk()?.write(f, data),
        }
    }

    fn seek(&mut self, file: &Self::File, to: SeekFrom) -> Result<u64, FsError> {
        match file {
            HybridFile::Sys(f) => self.sys()?.seek(f, to),
            HybridFile::Bulk(f) => self.bulk()?.seek(f, to),
        }
    }

    fn truncate(&mut self, file: &Self::File, len: u64) -> Result<(), FsError> {
        match file {
            HybridFile::Sys(f) => self.sys()?.truncate(f, len),
            HybridFile::Bulk(f) => self.bulk()?.truncate(f, len),
        }
    }

    fn close(&mut self, file: Self::File) -> Result<(), FsError> {
        match file {
            HybridFile::Sys(f) => self.sys()?.close(f),
            HybridFile::Bulk(f) => self.bulk()?.close(f),
        }
    }
}

/// Lays a hybrid card out on `dev`: an MBR with a LittleFS system partition of `sys_sectors` at sector 2048 and a FAT
/// partition on the rest, both formatted, and the system directories created. Destroys everything on the device:
/// an explicit provisioning act (#836), never a mount's. Host tests and bench images only until the owner clears a
/// real card.
pub fn format_hybrid<D: BlockDevice + Clone + 'static>(dev: D, sys_sectors: u64) -> Result<(), FsError> {
    // one file slot is enough for the mkdirs, and the token (about 9 KB) is on this stack: a system process uses
    // `format_hybrid_in` with its own static token instead
    let mut token = HybridToken::<D, 1>::new();
    format_hybrid_in(dev, sys_sectors, &mut token)
}

/// `format_hybrid` with the caller's mount token (nothing may be mounted on it): for a process whose stack cannot hold one.
pub fn format_hybrid_in<D: BlockDevice + Clone + 'static, const FILES: usize>(
    dev: D,
    sys_sectors: u64,
    token: &mut HybridToken<D, FILES>,
) -> Result<(), FsError> {
    const FIRST: u64 = 2048;
    let total = dev.sector_count();
    let bulk_start = FIRST + sys_sectors;
    if sys_sectors == 0 || bulk_start >= total || u32::try_from(total).is_err() {
        return Err(FsError::Invalid);
    }
    let bulk = total - bulk_start;
    // Sector 0 goes first and the table is written last: a format that is cut leaves a card that reads as blank,
    // never one whose old volume is half overwritten and still claims to be there.
    let mut mbr = [0u8; SECTOR];
    let mut first = dev.clone();
    first.write_sectors(0, &mbr).map_err(|_| FsError::Io)?;
    crate::lfs::format(Window { dev: dev.clone(), start: FIRST, count: sys_sectors })?;
    crate::fat::format(Window { dev: dev.clone(), start: bulk_start, count: bulk })?;
    let mut entry = |i: usize, kind: u8, start: u64, count: u64| {
        let e = &mut mbr[446 + 16 * i..446 + 16 * (i + 1)];
        e[4] = kind;
        e[8..12].copy_from_slice(&(start as u32).to_le_bytes());
        e[12..16].copy_from_slice(&(count as u32).to_le_bytes());
    };
    entry(0, LFS_TYPE, FIRST, sys_sectors);
    entry(1, 0x0C, bulk_start, bulk);
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    let mut dev = dev;
    dev.write_sectors(0, &mbr).map_err(|_| FsError::Io)?;
    // the system directories, through a mount of the new card
    let mut vol = HybridBackend::<D, FILES>::mount(dev, token).map_err(FsError::from)?;
    for d in SYS_PATHS {
        vol.mkdir(d)?;
    }
    vol.unmount().map(drop)
}
