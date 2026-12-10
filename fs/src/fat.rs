//! The FAT12/16/32 backend over hadris-fat (MIT): the only module that names the engine, with `dev.rs` (the device
//! adapter). Engine errors map into [`FsError`] here and nowhere else.

use crate::backend::{Backend, MountError};
use crate::block::{BlockDevice, Window, SECTOR};
use crate::dev::Adapter;
use crate::error::FsError;
use crate::mbr::{claims_fat, find_fat_partition};
use crate::path::components;
use crate::service::{DirEntry, FileKind, OpenMode, ReadDir, SeekFrom, Stat};
use core::ops::ControlFlow;
use hadris_fat::embedded::sync::Fat;
use hadris_fat::embedded::{Dir, File, Options};
use hadris_fs::{DirCursor, ErrorKind, FileType, OpenOptions};

pub use hadris_fat::embedded::MountToken;

type Volume<'m, D, const N: usize> = Fat<'m, Adapter<Window<D>>, N>;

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

/// A FAT volume with at most `FILES` files open.
pub struct FatBackend<'m, D: BlockDevice, const FILES: usize> {
    fat: Volume<'m, D, FILES>,
    /// A close failed: the engine keeps that file's slot until a later sync succeeds (#630 review M1).
    needs_sync: bool,
}

impl<'m, D: BlockDevice, const FILES: usize> FatBackend<'m, D, FILES> {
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

/// Finds the FAT partition of sector 0. A medium that cannot be FAT at all is `Blank` (sector 0 all zero) or `Foreign`: no
/// boot signature, or a partition table without a FAT entry (an entry that claims FAT but is refused is `Corrupt`).
fn locate<D: BlockDevice>(dev: &mut D) -> Result<crate::mbr::Partition, MountError> {
    let mut s0 = [0u8; SECTOR];
    dev.read_sectors(0, &mut s0).map_err(|_| MountError::Failed(FsError::Io))?;
    find_fat_partition(&s0, dev.sector_count()).ok_or(if claims_fat(&s0) {
        MountError::Corrupt
    } else if s0.iter().all(|b| *b == 0) {
        MountError::Blank
    } else {
        MountError::Foreign
    })
}

impl<'m, D: BlockDevice, const FILES: usize> Backend<'m, FILES> for FatBackend<'m, D, FILES> {
    type Dev = D;
    type Token = MountToken;
    type File = File<'m>;

    fn mount(mut dev: D, token: &'m mut MountToken) -> Result<Self, MountError> {
        let part = locate(&mut dev)?;
        let window = Window { dev, start: part.start, count: part.count };
        let fat = Fat::mount_with(Adapter(window), token, Options::new()).map_err(|e| match map(e.kind()) {
            FsError::Corrupt => MountError::Corrupt,
            other => MountError::Failed(other),
        })?;
        Ok(Self { fat, needs_sync: false })
    }

    fn unmount(self) -> Result<D, FsError> {
        Ok(mapped(self.fat.unmount())?.0.dev)
    }

    fn sync(&mut self) -> Result<(), FsError> {
        let r = mapped(self.fat.sync());
        self.needs_sync = r.is_err() && self.needs_sync;
        r
    }

    fn free_space(&mut self) -> Result<u64, FsError> {
        Ok(mapped(self.fat.stats())?.free_bytes())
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
pub(crate) fn format<D: BlockDevice>(dev: D) -> Result<(), FsError> {
    let opts = hadris_fat::FatOptions::new();
    mapped(hadris_fat::sync::format(&mut Adapter(dev), &opts)).map(|_| ())
}
