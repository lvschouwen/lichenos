//! The LittleFS v2 backend over the vendored `littlefs` engine (BSD-3-Clause, `third_party/littlefs`, #840): the only
//! module that names the engine. For the small system partition of the hybrid layout (#832); FAT keeps the bulk data.
//!
//! The device handed to [`LfsBackend::mount`] is the partition itself (provisioning decides where it lies, #836): no
//! partition table is read here. Geometry is fixed at compile time as the owner decided (#832): 512-byte read/program
//! units (one sector), 4096-byte blocks, 4096-byte caches, an 8192-byte lookahead (65,536 blocks per allocator refill),
//! `block_cycles` 0 (the card levels its own wear). Erase is a no-op: an SD card has no erase, and the engine checks
//! its forward CRC before trusting blocks as erased.
//!
//! Mount reads only. Recovery of an interrupted update (orphans, a half-done move) runs lazily inside the first
//! operation that can write: a write-mode `open`, `mkdir`, `remove` or `rename`. A read-only operation never writes.

use crate::backend::{Backend, MountError};
use crate::block::{BlockDevice, BlockError, SECTOR};
use crate::error::FsError;
use crate::path::components;
use crate::service::{DirEntry, FileKind, OpenMode, ReadDir, SeekFrom, Stat};
use core::mem::MaybeUninit;
use littlefs::{DiskVersion, Error, FileId, Filesystem, Info, OpenFlags, Storage, Volume};

/// Bytes per block and sectors per block.
const BLOCK: u32 = 4096;
const SECTORS_PER_BLOCK: u64 = (BLOCK as u64) / (SECTOR as u64);

/// The engine's view of the partition. Remembers a refused write so the engine's generic I/O error can be reported as
/// read-only.
pub struct Store<D: BlockDevice> {
    /// The partition while a volume is mounted; none between mounts (the engine state outlives them, in the token).
    dev: Option<D>,
    refused_write: bool,
    /// The allocator scan ran since the mount.
    warm: bool,
    /// Free bytes as of the last walk, and whether a change since makes it stale. A walk reads the whole tree (about
    /// one read per used block), so `free_space` answers from here and `idle_step` refreshes it.
    free: Option<u64>,
    free_stale: bool,
    /// The volume's size in bytes, from the same walk.
    total: u64,
}

impl<D: BlockDevice> Store<D> {
    fn attached(dev: D) -> Self {
        Self { dev: Some(dev), refused_write: false, warm: false, free: None, free_stale: false, total: 0 }
    }

    fn dev(&mut self) -> Result<&mut D, Error> {
        self.dev.as_mut().ok_or(Error::Io)
    }

    /// First sector of `block`, checked: a block beyond the device is the engine's `Corrupt`.
    fn lba(&mut self, block: u32, off: u32) -> Result<u64, Error> {
        let lba = u64::from(block) * SECTORS_PER_BLOCK + u64::from(off) / SECTOR as u64;
        if lba >= self.dev()?.sector_count() {
            return Err(Error::Corrupt);
        }
        Ok(lba)
    }
}

impl<D: BlockDevice> Storage for Store<D> {
    const DISK_VERSION: DiskVersion = DiskVersion::V2_1;
    const READ_SIZE: u32 = SECTOR as u32;
    const PROG_SIZE: u32 = SECTOR as u32;
    const BLOCK_SIZE: u32 = BLOCK;
    const BLOCK_CYCLES: u32 = 0;
    type Cache = [u8; BLOCK as usize];
    type Lookahead = [u8; 8192];

    fn block_count(&self) -> u32 {
        self.dev.as_ref().map_or(0, |d| u32::try_from(d.sector_count() / SECTORS_PER_BLOCK).unwrap_or(u32::MAX))
    }

    fn read(&mut self, block: u32, off: u32, buf: &mut [u8]) -> Result<(), Error> {
        let lba = self.lba(block, off)?;
        self.dev()?.read_sectors(lba, buf).map_err(|_| Error::Io)
    }

    fn prog(&mut self, block: u32, off: u32, data: &[u8]) -> Result<(), Error> {
        let lba = self.lba(block, off)?;
        let r = self.dev()?.write_sectors(lba, data);
        r.map_err(|e| {
            self.refused_write |= e == BlockError::ReadOnly;
            Error::Io
        })
    }

    fn erase(&mut self, _block: u32) -> Result<(), Error> {
        Ok(())
    }

    fn sync(&mut self) -> Result<(), Error> {
        self.dev()?.flush().map_err(|_| Error::Io)
    }
}

/// Maps an engine failure; a generic I/O error after a refused write is a read-only medium.
fn map(e: Error, store_refused: bool) -> FsError {
    match e {
        Error::Io if store_refused => FsError::ReadOnly,
        Error::Io => FsError::Io,
        Error::Corrupt => FsError::Corrupt,
        Error::NoEntry => FsError::NotFound,
        Error::Exists => FsError::Exists,
        Error::NotDir => FsError::NotADirectory,
        Error::IsDir => FsError::IsADirectory,
        Error::NotEmpty => FsError::NotEmpty,
        Error::BadFile => FsError::BadHandle,
        Error::FileTooBig | Error::NoSpace => FsError::NoSpace,
        Error::NoMemory => FsError::TooManyOpen,
        Error::NameTooLong => FsError::NameTooLong,
        Error::Invalid | Error::NoAttribute | Error::Other => FsError::Invalid,
    }
}

/// An open file: the engine's table index.
pub struct LfsFile(FileId);

/// Where a LittleFS mount lives: the engine's volume with its caches (about 21 KB for 4 files), in memory the caller
/// owns for the life of the process (a static in fs-svc). Moving that by value (a `Result<Self>` through the mount
/// path) costs several copies of it on a 4 KiB-class stack, so the backend is a handle to it and a mount works in
/// place. Idle between mounts: the device is only attached while a volume is mounted.
pub struct LfsToken<D: BlockDevice + 'static, const FILES: usize> {
    /// Built in place by the first mount, never moved; uninitialised (and all-zero in a static's `.bss`) until then.
    vol: MaybeUninit<Volume<'static, Store<D>, FILES>>,
    live: bool,
}

impl<D: BlockDevice + 'static, const FILES: usize> LfsToken<D, FILES> {
    pub const fn new() -> Self {
        Self { vol: MaybeUninit::uninit(), live: false }
    }

    /// The volume, built in place on first use.
    #[allow(unsafe_code)]
    fn volume(&mut self, store: Store<D>) -> &mut Volume<'static, Store<D>, FILES> {
        if !self.live {
            Volume::init(&mut self.vol, store);
            // after the init: a panic inside it leaves `live` false, and the token's Drop then touches nothing
            self.live = true;
            // SAFETY: just initialised.
            return unsafe { self.vol.assume_init_mut() };
        }
        // SAFETY: `live` is set only after `init` returned, and the volume is dropped only with the token.
        let v = unsafe { self.vol.assume_init_mut() };
        *v.storage_mut() = store;
        v
    }
}

impl<D: BlockDevice + 'static, const FILES: usize> Drop for LfsToken<D, FILES> {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        if self.live {
            // SAFETY: initialised (`live`), and never used again.
            unsafe { self.vol.assume_init_drop() };
        }
    }
}

impl<D: BlockDevice + 'static, const FILES: usize> Default for LfsToken<D, FILES> {
    fn default() -> Self {
        Self::new()
    }
}

/// A mounted LittleFS volume (a handle into the token) with at most `FILES` files open.
pub struct LfsBackend<'m, D: BlockDevice + 'static, const FILES: usize> {
    vol: &'m mut Volume<'static, Store<D>, FILES>,
}

impl<'m, D: BlockDevice + 'static, const FILES: usize> LfsBackend<'m, D, FILES> {
    fn walk_free(&mut self) -> Result<u64, FsError> {
        let (used, total) = self.run(|v| v.used_blocks())?;
        let free = u64::from(total.saturating_sub(used)) * u64::from(BLOCK);
        let store = self.vol.storage_mut();
        (store.free, store.free_stale, store.total) = (Some(free), false, u64::from(total) * u64::from(BLOCK));
        Ok(free)
    }

    /// A change that can move the free count: the cached value stays (an estimate) until an idle step walks again.
    fn changed(&mut self) {
        self.vol.storage_mut().free_stale = true;
    }

    fn err(&self, e: Error) -> FsError {
        map(e, self.vol.storage().refused_write)
    }

    fn run<T>(
        &mut self,
        f: impl FnOnce(&mut Volume<'static, Store<D>, FILES>) -> Result<T, Error>,
    ) -> Result<T, FsError> {
        f(self.vol).map_err(|e| self.err(e))
    }
}

/// What the first two blocks say. The superblock's name entry carries "littlefs" at byte 8 of a metadata block, in
/// either block of the root pair (one may be mid-update). Neither: `Blank` when the first sector is all zero (or all
/// 0xFF, an erased flash) and `Foreign` otherwise.
fn probe<D: BlockDevice>(store: &mut Store<D>) -> Result<(), MountError> {
    let (mut sector, mut first) = ([0u8; SECTOR], [0u8; SECTOR]);
    for block in 0..2 {
        store.read(block, 0, &mut sector).map_err(|_| MountError::Failed(FsError::Io))?;
        if &sector[8..16] == b"littlefs" {
            return Ok(());
        }
        if block == 0 {
            first = sector;
        }
    }
    let uniform = |b: u8| first.iter().all(|x| *x == b);
    Err(if uniform(0) || uniform(0xFF) { MountError::Blank } else { MountError::Foreign })
}

fn lfs_path(path: &str) -> Result<&[u8], FsError> {
    components(path)?.for_each(drop);
    Ok(path.as_bytes())
}

impl<'m, D: BlockDevice + 'static, const FILES: usize> Backend<'m, FILES> for LfsBackend<'m, D, FILES> {
    const CASE_SENSITIVE: bool = true;
    type Dev = D;
    type Token = LfsToken<D, FILES>;
    type File = LfsFile;

    fn mount(dev: D, token: &'m mut LfsToken<D, FILES>) -> Result<Self, MountError> {
        let mut store = Store::attached(dev);
        probe(&mut store)?;
        let vol = token.volume(store);
        match vol.remount() {
            Ok(()) => Ok(Self { vol }),
            Err(e) => {
                vol.storage_mut().dev = None;
                Err(if e == Error::Io { MountError::Failed(FsError::Io) } else { MountError::Corrupt })
            }
        }
    }

    fn unmount(mut self) -> Result<D, FsError> {
        let synced = self.sync();
        let dev = self.vol.storage_mut().dev.take();
        synced?;
        dev.ok_or(FsError::Io)
    }

    fn sync(&mut self) -> Result<(), FsError> {
        self.run(|v| v.sync())
    }

    fn sync_file(&mut self, file: &LfsFile) -> Result<(), FsError> {
        self.run(|v| v.sync_file(file.0))
    }

    fn flush(&mut self) -> Result<(), FsError> {
        self.run(|v| v.sync_device())
    }

    fn rest(&mut self, file: &LfsFile) -> Result<u64, FsError> {
        self.run(|v| v.rest(file.0)).map(u64::from)
    }

    fn settle(&mut self, file: &LfsFile, max: u64) -> Result<(), FsError> {
        self.changed();
        self.run(|v| v.settle(file.0, u32::try_from(max).unwrap_or(u32::MAX)))
    }

    fn abandon(&mut self, file: LfsFile) -> Result<(), FsError> {
        self.changed();
        self.run(|v| v.abandon(file.0))
    }

    /// The last walk's count, possibly stale after writes (refreshed when idle); the first call walks.
    fn free_space(&mut self) -> Result<u64, FsError> {
        if let Some(free) = self.vol.storage().free {
            return Ok(free);
        }
        self.walk_free()
    }

    fn known_space(&mut self, _path: &str) -> Result<Option<(u64, u64)>, FsError> {
        let store = self.vol.storage();
        Ok(store.free.map(|free| (free, store.total)))
    }

    fn idle_step(&mut self) -> Result<bool, FsError> {
        if !self.vol.storage().warm {
            // marked first: a scan that fails is not retried in a loop, the first write retries it
            self.vol.storage_mut().warm = true;
            self.run(|v| v.prewarm())?;
            self.walk_free()?;
            return Ok(true);
        }
        if self.vol.storage().free_stale {
            self.walk_free()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn stat(&mut self, path: &str) -> Result<Stat, FsError> {
        if path == "/" {
            return Ok(Stat { kind: FileKind::Dir, size: 0 });
        }
        let path = lfs_path(path)?;
        let mut info = Info::default();
        self.run(|v| v.stat(path, &mut info))?;
        Ok(Stat { kind: kind_of(&info), size: u64::from(info.size()) })
    }

    fn readdir(&mut self, path: &str, cursor: u64, out: &mut [DirEntry]) -> Result<ReadDir, FsError> {
        let path = if path == "/" { b"/".as_slice() } else { lfs_path(path)? };
        let from = u32::try_from(cursor).map_err(|_| FsError::Invalid)?;
        let mut count = 0;
        let next = self.run(|v| {
            v.read_dir(path, from, &mut |info| {
                if count == out.len() {
                    return false;
                }
                // A name that is not UTF-8 or does not fit the wire is not listed.
                if let Ok(name) = core::str::from_utf8(info.name_bytes())
                    && out[count].set(name.chars(), kind_of(info), u64::from(info.size())).is_some()
                {
                    count += 1;
                }
                true
            })
        })?;
        Ok(ReadDir { count, next: next.map(u64::from) })
    }

    fn mkdir(&mut self, path: &str) -> Result<(), FsError> {
        let path = lfs_path(path)?;
        self.changed();
        self.run(|v| v.mkdir(path))
    }

    fn remove(&mut self, path: &str) -> Result<(), FsError> {
        let path = lfs_path(path)?;
        self.changed();
        self.run(|v| v.remove(path))
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<(), FsError> {
        let (from, to) = (lfs_path(from)?, lfs_path(to)?);
        self.changed();
        self.run(|v| v.rename(from, to))
    }

    fn open(&mut self, path: &str, mode: OpenMode) -> Result<LfsFile, FsError> {
        let path = lfs_path(path)?;
        let flags = match mode {
            OpenMode::Read => OpenFlags::READ,
            OpenMode::Update => OpenFlags::RDWR,
            OpenMode::Create => OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNC,
            OpenMode::Append => OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::APPEND,
        };
        self.run(|v| v.open(path, flags)).map(LfsFile)
    }

    fn read(&mut self, file: &LfsFile, buf: &mut [u8]) -> Result<usize, FsError> {
        self.run(|v| v.read(file.0, buf))
    }

    fn write(&mut self, file: &LfsFile, data: &[u8]) -> Result<usize, FsError> {
        self.changed();
        self.run(|v| v.write(file.0, data))
    }

    fn seek(&mut self, file: &LfsFile, to: SeekFrom) -> Result<u64, FsError> {
        let to = match to {
            SeekFrom::Start(n) => littlefs::SeekFrom::Start(u32::try_from(n).map_err(|_| FsError::Invalid)?),
            SeekFrom::Current(n) => littlefs::SeekFrom::Current(i32::try_from(n).map_err(|_| FsError::Invalid)?),
            SeekFrom::End(n) => littlefs::SeekFrom::End(i32::try_from(n).map_err(|_| FsError::Invalid)?),
        };
        self.run(|v| v.seek(file.0, to)).map(u64::from)
    }

    fn truncate(&mut self, file: &LfsFile, len: u64) -> Result<(), FsError> {
        let len = u32::try_from(len).map_err(|_| FsError::NoSpace)?;
        self.changed();
        self.run(|v| v.set_len(file.0, len))
    }

    fn close(&mut self, file: LfsFile) -> Result<(), FsError> {
        self.run(|v| v.close(file.0))
    }
}

fn kind_of(info: &Info) -> FileKind {
    if info.is_dir() {
        FileKind::Dir
    } else {
        FileKind::File
    }
}

/// Makes a fresh LittleFS volume over the whole of `dev` (the partition). Destroys what was there: never called by a
/// mount, only by an explicit provisioning request (#836) and tests.
#[inline(never)]
pub(crate) fn format<D: BlockDevice>(dev: D) -> Result<(), FsError> {
    let mut store = Store::attached(dev);
    Filesystem::<Store<D>>::format(&mut store).map_err(|e| map(e, store.refused_write))
}
