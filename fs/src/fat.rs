//! The FAT12/16/32 backend over hadris-fat (MIT): the only module that names the engine, with `dev.rs` (the device
//! adapter). Engine errors map into [`FsError`] here and nowhere else.

use crate::backend::{Backend, MountError};
use crate::block::{BlockDevice, Window, SECTOR};
use crate::dev::Adapter;
use crate::error::FsError;
use crate::fatcheck::{Inspected, Watch};
use crate::freecount::{Counted, FreeCount};
use crate::mbr::{claims_fat, find_fat_partition};
use crate::path::components;
use crate::service::{DirEntry, FileKind, OpenMode, ReadDir, SeekFrom, Stat};
use core::ops::ControlFlow;
use hadris_fat::embedded::sync::Fat;
use hadris_fat::embedded::{Dir, File, Options};
use hadris_fat::FatKind;
use hadris_fs::{DirCursor, ErrorKind, FileType, OpenOptions};

pub(crate) type Volume<'m, D, const N: usize> = Fat<'m, Counted<'m, Window<D>>, N>;

/// One mount's memory: the engine's token, and the free count that the device under the engine keeps.
pub struct MountToken {
    pub(crate) engine: hadris_fat::embedded::MountToken,
    pub(crate) count: FreeCount,
}

impl MountToken {
    pub const fn new() -> Self {
        Self { engine: hadris_fat::embedded::MountToken::new(), count: FreeCount::new() }
    }
}

impl Default for MountToken {
    fn default() -> Self {
        Self::new()
    }
}

/// Maps an engine failure; `NotRecognized` and `Corrupt` both read as a damaged FAT volume.
fn map(kind: ErrorKind) -> FsError {
    match kind {
        ErrorKind::Io => FsError::Io,
        ErrorKind::NotRecognized | ErrorKind::Corrupt => FsError::Corrupt,
        ErrorKind::NotFound => FsError::NotFound,
        ErrorKind::AlreadyExists => FsError::Exists,
        ErrorKind::NotADirectory => FsError::NotADirectory,
        ErrorKind::IsADirectory => FsError::IsADirectory,
        ErrorKind::DirectoryNotEmpty => FsError::NotEmpty,
        ErrorKind::NoSpace | ErrorKind::FileTooLarge => FsError::NoSpace,
        ErrorKind::ReadOnly => FsError::ReadOnly,
        ErrorKind::NameTooLong => FsError::NameTooLong,
        ErrorKind::LimitExceeded => FsError::TooManyOpen,
        ErrorKind::InvalidHandle => FsError::BadHandle,
        ErrorKind::Unsupported => FsError::Unsupported,
        _ => FsError::Invalid,
    }
}

fn mapped<T, E: HasKind>(r: Result<T, E>) -> Result<T, FsError> {
    r.map_err(|e| map(e.kind_of()))
}

/// The engine's error types all expose `kind()`; one adapter keeps `mapped` generic over them.
trait HasKind {
    fn kind_of(&self) -> ErrorKind;
}
impl<D, E> HasKind for hadris_fs::MountError<D, E> {
    fn kind_of(&self) -> ErrorKind {
        self.kind()
    }
}
impl<E> HasKind for hadris_io::Error<E> {
    fn kind_of(&self) -> ErrorKind {
        self.kind()
    }
}

/// Idle steps to wait before the free-count scan is tried again after a device error (never retried from a request).
pub const SCAN_RETRY_IDLES: u32 = 256;
/// Failed scans per mount before the count stays unknown (a card that cannot be read that far has bigger problems).
const SCAN_TRIES: u8 = 3;

/// A FAT volume with at most `FILES` files open.
pub struct FatBackend<'m, D: BlockDevice, const FILES: usize> {
    fat: Volume<'m, D, FILES>,
    /// A close failed: the engine keeps that file's slot until a later sync succeeds (#630 review M1).
    needs_sync: bool,
    /// The engine knows the free clusters: after that its count is kept up to date by every allocation, so asking is
    /// cheap. Before it, a request must not be the one to scan.
    counted: bool,
    /// The count in slices, for a FAT32 volume whose stored count the engine does not trust (#958).
    count: &'m FreeCount,
    /// Failed idle scans so far, and the idle steps still to wait before the next try.
    scan_failures: u8,
    scan_wait: u32,
}

impl<'m, D: BlockDevice, const FILES: usize> FatBackend<'m, D, FILES> {
    #[cfg(test)]
    pub(crate) fn geometry(&self) -> &hadris_fat::Geometry {
        self.fat.info()
    }

    /// Best-effort sync after a failed close; a read-only mount or a still-failing card simply leaves it pending.
    fn reclaim(&mut self) {
        if self.needs_sync && self.fat.sync().is_ok() {
            self.needs_sync = false;
        }
    }

    /// Walks to the directory holding the last component; returns it and the leaf name.
    fn parent<'p>(&mut self, path: &'p str) -> Result<(Dir, &'p str), FsError> {
        let mut dir = self.fat.root();
        let mut it = components(path)?;
        let mut leaf = it.next().ok_or(FsError::BadPath)?;
        for next in it {
            dir = mapped(self.fat.open_dir(dir, leaf))?;
            leaf = next;
        }
        Ok((dir, leaf))
    }

    fn dir_at(&mut self, path: &str) -> Result<Dir, FsError> {
        let mut dir = self.fat.root();
        for c in components(path)? {
            dir = mapped(self.fat.open_dir(dir, c))?;
        }
        Ok(dir)
    }
}

/// How much of a medium without a FAT partition is read before it is called `Blank`: a file system written straight on the
/// card may leave its first kilobytes empty (ext4 the first 1024 bytes, others more).
const BLANK_SECTORS: u64 = 64 * 1024 / SECTOR as u64;

/// Finds the FAT partition of sector 0. A medium that cannot be FAT at all is `Blank` (nothing found: its first 64 KiB are
/// zero) or `Foreign`: no boot signature, or a partition table without a FAT entry (an entry that claims FAT but is refused
/// is `Corrupt`).
pub(crate) fn locate<D: BlockDevice>(dev: &mut D) -> Result<crate::mbr::Partition, MountError> {
    let mut s0 = [0u8; SECTOR];
    dev.read_sectors(0, &mut s0).map_err(|_| MountError::Failed(FsError::Io))?;
    if let Some(part) = find_fat_partition(&s0, dev.sector_count()) {
        return Ok(part);
    }
    if claims_fat(&s0) {
        return Err(MountError::Corrupt);
    }
    let end = BLANK_SECTORS.min(dev.sector_count());
    for lba in 1.. {
        if s0.iter().any(|b| *b != 0) {
            return Err(MountError::Foreign);
        }
        if lba >= end {
            break;
        }
        dev.read_sectors(lba, &mut s0).map_err(|_| MountError::Failed(FsError::Io))?;
    }
    Err(MountError::Blank)
}

impl<'m, D: BlockDevice, const FILES: usize> Backend<'m, FILES> for FatBackend<'m, D, FILES> {
    type Dev = D;
    type Token = MountToken;
    type File = File<'m>;

    fn mount(mut dev: D, token: &'m mut MountToken) -> Result<Self, MountError> {
        let part = locate(&mut dev)?;
        let window = Window { dev, start: part.start, count: part.count };
        let MountToken { engine, count } = token;
        count.reset();
        let count: &'m FreeCount = count;
        let dev = Counted { dev: Adapter(window), count, guard: None };
        let fat = Fat::mount_with(dev, engine, Options::new()).map_err(|e| match map(e.kind()) {
            FsError::Corrupt => MountError::Corrupt,
            other => MountError::Failed(other),
        })?;
        Ok(Self { fat, needs_sync: false, counted: false, count, scan_failures: 0, scan_wait: 0 })
    }

    fn unmount(self) -> Result<D, FsError> {
        Ok(mapped(self.fat.unmount())?.dev.0.dev)
    }

    fn inspect(
        dev: D,
        token: &mut MountToken,
        scratch: &mut [u8],
        watch: &mut dyn Watch,
    ) -> Result<Inspected, FsError> {
        Ok(crate::fatcheck::inspect::<D, FILES>(dev, token, scratch, watch))
    }

    fn unclosed(&self) -> Option<bool> {
        Some(self.fat.was_dirty())
    }

    fn sync(&mut self) -> Result<(), FsError> {
        let r = mapped(self.fat.sync());
        self.needs_sync = r.is_err() && self.needs_sync;
        r
    }

    fn free_space(&mut self) -> Result<u64, FsError> {
        Ok(mapped(self.fat.stats())?.free_bytes())
    }

    fn known_space(&mut self, _path: &str) -> Result<Option<(u64, u64)>, FsError> {
        if self.counted {
            let s = mapped(self.fat.stats())?;
            return Ok(Some((s.free_bytes(), s.total_bytes())));
        }
        let geo = self.fat.info();
        let bytes = |clusters: u32| u64::from(clusters) * u64::from(geo.cluster_size());
        Ok(self.count.total().map(|free| (bytes(free), bytes(geo.max_cluster() - 1))))
    }

    /// Finds the free count, when nothing else waits. A FAT32 volume that was not closed cleanly is counted one slice a
    /// step (`freecount.rs`); FAT12 and FAT16 are at most 256 sectors and the engine scans them in one. A device error
    /// leaves the count unknown (requests answer "not yet" and never scan), and the scan is tried again after
    /// `SCAN_RETRY_IDLES` idle steps, at most `SCAN_TRIES` times a mount; the slices go on where they stopped.
    fn idle_step(&mut self) -> Result<bool, FsError> {
        if self.counted || self.count.total().is_some() || self.scan_failures >= SCAN_TRIES {
            return Ok(false);
        }
        if self.scan_wait > 0 {
            self.scan_wait -= 1;
            return Ok(false);
        }
        let geo = self.fat.info();
        if geo.kind() == FatKind::Fat32 {
            self.count.arm(geo.fat_copy(geo.active_fat()), geo.max_cluster() + 1);
        }
        let known = mapped(self.fat.stats());
        let step = match self.count.disarm() {
            Some(slice) => slice.map_err(|_| FsError::Io),
            None => known.map(|_| self.counted = true),
        };
        if step.is_err() {
            self.scan_failures += 1;
            self.scan_wait = SCAN_RETRY_IDLES;
        }
        step.map(|()| true)
    }

    fn stat(&mut self, path: &str) -> Result<Stat, FsError> {
        if path == "/" {
            return Ok(Stat { kind: FileKind::Dir, size: 0 });
        }
        let (dir, leaf) = self.parent(path)?;
        let m = mapped(self.fat.metadata(dir, leaf))?;
        let kind = if m.file_type() == FileType::Dir { FileKind::Dir } else { FileKind::File };
        Ok(Stat { kind, size: m.len() })
    }

    fn readdir(&mut self, path: &str, cursor: u64, out: &mut [DirEntry]) -> Result<ReadDir, FsError> {
        let dir = self.dir_at(path)?;
        let (mut count, mut last) = (0usize, None);
        mapped(self.fat.list(dir, DirCursor::from_raw(cursor), |e| {
            if count == out.len() {
                return ControlFlow::Break(());
            }
            let kind = if e.is_dir() { FileKind::Dir } else { FileKind::File };
            if out[count].set(e.chars(), kind, e.len()).is_some() {
                count += 1;
            }
            last = Some(e.next_cursor().into_raw());
            ControlFlow::Continue(())
        }))?;
        // The listing stopped on a full buffer exactly when the callback broke; resume after the last entry seen.
        let next = if count == out.len() && count > 0 { last } else { None };
        Ok(ReadDir { count, next })
    }

    fn mkdir(&mut self, path: &str) -> Result<(), FsError> {
        let (dir, leaf) = self.parent(path)?;
        mapped(self.fat.create_dir(dir, leaf)).map(|_| ())
    }

    fn remove(&mut self, path: &str) -> Result<(), FsError> {
        self.reclaim();
        let (dir, leaf) = self.parent(path)?;
        let m = mapped(self.fat.metadata(dir, leaf))?;
        if m.file_type() == FileType::Dir {
            mapped(self.fat.remove_dir(dir, leaf))
        } else {
            mapped(self.fat.remove_file(dir, leaf))
        }
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<(), FsError> {
        self.reclaim();
        let (fd, fname) = self.parent(from)?;
        let (td, tname) = self.parent(to)?;
        mapped(self.fat.rename(fd, fname, td, tname))
    }

    fn open(&mut self, path: &str, mode: OpenMode) -> Result<File<'m>, FsError> {
        self.reclaim();
        let (dir, leaf) = self.parent(path)?;
        let o = OpenOptions::new();
        let o = match mode {
            OpenMode::Read => o.read(),
            OpenMode::Update => o.read().write(),
            OpenMode::Create => o.write().create().truncate(),
            OpenMode::Append => o.write().create().append(),
        };
        mapped(self.fat.open(dir, leaf, o))
    }

    fn read(&mut self, file: &File<'m>, buf: &mut [u8]) -> Result<usize, FsError> {
        mapped(self.fat.read(file, buf))
    }

    fn write(&mut self, file: &File<'m>, data: &[u8]) -> Result<usize, FsError> {
        mapped(self.fat.write(file, data))
    }

    fn seek(&mut self, file: &File<'m>, to: SeekFrom) -> Result<u64, FsError> {
        let pos = match to {
            SeekFrom::Start(n) => hadris_fs::SeekFrom::Start(n),
            SeekFrom::Current(n) => hadris_fs::SeekFrom::Current(n),
            SeekFrom::End(n) => hadris_fs::SeekFrom::End(n),
        };
        mapped(self.fat.seek(file, pos))
    }

    fn truncate(&mut self, file: &File<'m>, len: u64) -> Result<(), FsError> {
        mapped(self.fat.set_len(file, len))
    }

    /// When the engine's close fails it holds the file's slot until a sync succeeds: remember it and try at once;
    /// later requests retry through `reclaim` (a flaky card must not leak slots for good).
    fn close(&mut self, file: File<'m>) -> Result<(), FsError> {
        let result = mapped(self.fat.close(file));
        if result.is_err() {
            self.needs_sync = true;
            self.reclaim();
        }
        result
    }
}

/// Makes a fresh FAT volume over the whole of `dev` (no partition table), the engine choosing FAT12/16/32 by size.
#[inline(never)]
pub(crate) fn format<D: BlockDevice>(dev: D) -> Result<(), FsError> {
    let opts = hadris_fat::FatOptions::new();
    // as the device of a mount, so that the engine's helpers are there once
    let count = FreeCount::new();
    let mut dev = Counted { dev: Adapter(dev), count: &count, guard: None };
    mapped(hadris_fat::sync::format(&mut dev, &opts)).map(|_| ())
}
