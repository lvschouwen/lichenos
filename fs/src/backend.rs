//! The seam between the capability service and the on-disk format (#834, epic #832).
//!
//! [`crate::FsService`] and the server speak only this trait; FAT ([`crate::fat::FatBackend`]) is the one
//! implementation today and a LittleFS backend can replace it without touching the protocol, the SDK or the server
//! logic. The volume is the unit: no VFS and no mount table. The backend works on absolute, already validated paths
//! (see `path.rs`: no `.`/`..`, bounded components); capability checks stay above it.

use crate::block::BlockDevice;
use crate::error::FsError;
use crate::fatcheck::{Inspected, Watch};
use crate::service::{DirEntry, OpenMode, Place, ReadDir, SeekFrom, Stat};

/// Why a volume did not mount. Never a reason to write: a mount only reads (#836). Preparing a blank medium is an
/// explicit, owner-run act; a foreign or corrupt volume is never formatted or repaired as a side effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountError {
    /// Blank medium: the first sector is all zero. Nothing was written.
    Blank,
    /// Foreign medium: data, but no filesystem of this backend's kind claims it (another format, a partition table
    /// without our partition). Nothing was written.
    Foreign,
    /// The volume looks like this backend's format but is damaged. Nothing was written.
    Corrupt,
    /// Any other failure (the device, a read-only refusal).
    Failed(FsError),
}

impl From<MountError> for FsError {
    /// The wire has one "no usable volume" answer for the first two.
    fn from(e: MountError) -> Self {
        match e {
            MountError::Blank | MountError::Foreign | MountError::Corrupt => Self::Corrupt,
            MountError::Failed(e) => e,
        }
    }
}

/// A mounted volume with at most `FILES` files open. Every failure is already an [`FsError`]: the engine's own error
/// type is mapped inside the backend, in one place.
pub trait Backend<'m, const FILES: usize>: Sized {
    /// Whether names that differ only in case are different names on this volume. The capability gate matches
    /// prefixes the same way (FAT folds ASCII case, LittleFS does not), else a grant would cover a sibling directory.
    const CASE_SENSITIVE: bool = false;
    /// `CASE_SENSITIVE` for the part of the volume `path` lies in (a router over two volume formats differs per path).
    fn case_sensitive(_path: &str) -> bool {
        Self::CASE_SENSITIVE
    }
    type Dev: BlockDevice;
    /// The caller-owned memory a mount lives in: FAT's engine buffers, or LittleFS's whole engine state (the volume, 4
    /// KiB caches), which is too big to move by value on a small stack. Lent for one mount at a time.
    type Token;
    /// An open file as the backend knows it.
    type File;

    /// Mounts the volume on `dev`. The probe only reads: a failed mount leaves the medium byte-identical, and a
    /// blank medium is never formatted here.
    fn mount(dev: Self::Dev, token: &'m mut Self::Token) -> Result<Self, MountError>;
    /// Lays this backend's volume out on `dev`, destroying what is there, with `sys_sectors` for the system partition
    /// of a split card. Only [`crate::server::Server::provision`] calls it, on an explicit request: never a mount.
    fn provision(_dev: Self::Dev, _sys_sectors: u64, _token: &mut Self::Token) -> Result<(), FsError> {
        Err(FsError::Unsupported)
    }
    /// The structural check of the FAT volume on `dev`, on which nothing is mounted: takes the "not closed" mark off when
    /// nothing is wrong, and writes nothing otherwise (`fatcheck`, #960). Only on an explicit request. `Unsupported`: no
    /// such volume here.
    fn inspect(
        _dev: Self::Dev,
        _token: &mut Self::Token,
        _scratch: &mut [u8],
        _watch: &mut dyn Watch,
    ) -> Result<Inspected, FsError> {
        Err(FsError::Unsupported)
    }
    /// Whether the volume `inspect` checks carried the "not closed" mark when it was mounted; `None`: there is no such
    /// volume here.
    fn unclosed(&self) -> Option<bool> {
        None
    }
    /// Writes everything and gives the device back.
    fn unmount(self) -> Result<Self::Dev, FsError>;
    /// Background work for a moment with no request waiting: one step, reads only (a LittleFS volume counts its blocks and
    /// looks for free ones). `Ok(true)` when it did something. Never writes.
    fn idle_step(&mut self) -> Result<bool, FsError> {
        Ok(false)
    }
    /// A change of what is at `path` would first have to look at the whole volume for free blocks: one read for every other
    /// block in use (#982). Whoever can ask again does `search_step`s until this is false, with others served in between; a
    /// change that does not wait does all of it. One that takes no new blocks, a removal, says so with `takes`.
    fn must_wait(&self, _path: &str, _takes: bool) -> bool {
        false
    }
    /// `must_wait` for a request on an open file: one that `writes`, or one that may finish what was written before.
    fn must_wait_file(&self, _file: &Self::File, _writes: bool) -> bool {
        false
    }
    /// One step of that search: about as long as an `idle_step`, reads only.
    fn search_step(&mut self) -> Result<(), FsError> {
        Ok(())
    }
    /// Makes everything written so far durable.
    fn sync(&mut self) -> Result<(), FsError>;
    /// Makes one file's written data durable, and nothing of another's. `flush` finishes it: a volume whose writes go in
    /// place has all of its work there.
    fn sync_file(&mut self, _file: &Self::File) -> Result<(), FsError> {
        Ok(())
    }
    /// The volume's own part of a sync: what no open file holds back.
    fn flush(&mut self) -> Result<(), FsError> {
        self.sync()
    }
    /// Bytes that the next sync, seek, read or close of `file` copies before anything else. LittleFS never writes in place:
    /// after a write in the middle everything behind it moves along (#968).
    fn rest(&mut self, _file: &Self::File) -> Result<u64, FsError> {
        Ok(0)
    }
    /// Copies at most `max` of `rest` now. What was copied stays copied; the file on the medium changes at its sync.
    fn settle(&mut self, _file: &Self::File, _max: u64) -> Result<(), FsError> {
        Ok(())
    }
    /// Closes the file without copying its `rest`: on the medium it stays as it was at its last sync.
    fn abandon(&mut self, file: Self::File) -> Result<(), FsError> {
        self.close(file)
    }
    /// Free space in bytes.
    fn free_space(&mut self) -> Result<u64, FsError>;
    /// `(free, total)` bytes of the volume that holds `path`, from a count that is already known; never scans, so a
    /// request can always afford it. `None` until an idle step has found the count (#877).
    fn known_space(&mut self, _path: &str) -> Result<Option<(u64, u64)>, FsError> {
        Ok(None)
    }

    fn stat(&mut self, path: &str) -> Result<Stat, FsError>;
    /// Lists from `cursor` (0 = start) into `out`; `next` is the cursor to continue with when `out` filled.
    fn readdir(&mut self, path: &str, cursor: u64, out: &mut [DirEntry]) -> Result<ReadDir, FsError>;
    /// `readdir` with the place where the listing stopped. FAT needs none: its cursor says where the entry is.
    fn readdir_from(
        &mut self,
        path: &str,
        cursor: u64,
        _place: &mut Place,
        out: &mut [DirEntry],
    ) -> Result<ReadDir, FsError> {
        self.readdir(path, cursor, out)
    }
    fn mkdir(&mut self, path: &str) -> Result<(), FsError>;
    /// Removes a file or an empty directory.
    fn remove(&mut self, path: &str) -> Result<(), FsError>;
    fn rename(&mut self, from: &str, to: &str) -> Result<(), FsError>;

    fn open(&mut self, path: &str, mode: OpenMode) -> Result<Self::File, FsError>;
    fn read(&mut self, file: &Self::File, buf: &mut [u8]) -> Result<usize, FsError>;
    fn write(&mut self, file: &Self::File, data: &[u8]) -> Result<usize, FsError>;
    fn seek(&mut self, file: &Self::File, to: SeekFrom) -> Result<u64, FsError>;
    /// Sets the file's length (growth reads as zeros).
    fn truncate(&mut self, file: &Self::File, len: u64) -> Result<(), FsError>;
    /// Closes the file; the backend frees its slot even when the close fails (it retries internally).
    fn close(&mut self, file: Self::File) -> Result<(), FsError>;
}
