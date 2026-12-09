//! The capability-shaped service. Every entry point takes the caller's [`Capability`] and checks it before the
//! volume is touched; a request outside the capability is `FsError::Denied`.

use crate::block::{BlockDevice, Window, SECTOR};
use crate::dev::Adapter;
use crate::error::FsError;
use crate::mbr::find_fat_partition;
use crate::path::{components, validate, Prefix, NAME_MAX};
use core::ops::ControlFlow;
use core::sync::atomic::{AtomicU32, Ordering};
use hadris_fat::embedded::sync::Fat;
use hadris_fat::embedded::{Dir, File, MountToken, Options};
use hadris_fs::{DirCursor, FileType, OpenOptions};

/// Next capability id; 0 is never issued (the empty-slot owner).
static NEXT_CAP: AtomicU32 = AtomicU32::new(1);

type Volume<'m, D, const N: usize> = Fat<'m, Adapter<Window<D>>, N>;

/// What a capability allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rights {
    pub read: bool,
    pub write: bool,
}

impl Rights {
    pub const READ: Self = Self { read: true, write: false };
    pub const READ_WRITE: Self = Self { read: true, write: true };
}

/// A path prefix and rights, issued only by [`FsService::grant`]: the id is unique per mount, so a new capability
/// never inherits another's open handles. Not `Clone`: [`FsService::revoke`] consumes it.
#[derive(Debug)]
pub struct Capability {
    id: u32,
    prefix: Prefix,
    rights: Rights,
}

impl Capability {
    /// The mount-unique id the kernel keys its capability table on.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Test-only: lets tests pick ids; production capabilities come from `grant`.
    #[cfg(test)]
    pub(crate) fn new(id: u32, prefix: &str, rights: Rights) -> Result<Self, FsError> {
        Ok(Self { id, prefix: Prefix::new(prefix)?, rights })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File,
    Dir,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub kind: FileKind,
    pub size: u64,
}

/// How [`FsService::open`] opens a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// Existing file, read only.
    Read,
    /// Existing file, read and write, no truncation.
    Update,
    /// Create or empty the file, write.
    Create,
    /// Create if missing, every write goes to the end.
    Append,
}

#[derive(Clone, Copy, Debug)]
pub enum SeekFrom {
    Start(u64),
    Current(i64),
    End(i64),
}

/// An open file. Valid only for the capability that opened it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileHandle {
    index: u8,
    generation: u16,
}

impl FileHandle {
    /// The handle as one word for a protocol (the fs service's `file` id): generation << 8 | index, below 2^24.
    pub const fn to_raw(self) -> u32 {
        (self.generation as u32) << 8 | self.index as u32
    }
    /// A word back into a handle: None above 2^24 (no handle encodes there). A forged word is harmless: every use
    /// checks the slot's generation and owner (`BadHandle`).
    pub const fn from_raw(raw: u32) -> Option<Self> {
        if raw >> 24 != 0 {
            return None;
        }
        Some(Self { index: raw as u8, generation: (raw >> 8) as u16 })
    }
}

/// One directory entry. Names longer than [`NAME_MAX`] bytes in UTF-8 are skipped: they cannot be addressed.
#[derive(Clone, Copy)]
pub struct DirEntry {
    name: [u8; NAME_MAX],
    len: u8,
    pub kind: FileKind,
    pub size: u64,
}

impl DirEntry {
    pub const EMPTY: Self = Self { name: [0; NAME_MAX], len: 0, kind: FileKind::File, size: 0 };

    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..usize::from(self.len)]).unwrap_or("")
    }
}

/// One `readdir` batch: `count` entries written, and the cursor to continue with when the buffer filled
/// (`None` = listing finished). Cursors are opaque and may be forged by the caller; the engine bounds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadDir {
    pub count: usize,
    pub next: Option<u64>,
}

struct Slot<'m> {
    file: Option<File<'m>>,
    generation: u16,
    owner: u32,
    readable: bool,
    writable: bool,
}

/// The mounted volume and its open-file table.
pub struct FsService<'m, D: BlockDevice, const FILES: usize = 4> {
    fat: Volume<'m, D, FILES>,
    slots: [Slot<'m>; FILES],
    /// A close failed: the engine keeps that file's slot until a later sync succeeds (#630 review M1).
    needs_sync: bool,
}

impl<'m, D: BlockDevice, const FILES: usize> FsService<'m, D, FILES> {
    /// Handle indices are `u8`.
    const FILES_FIT: () = assert!(FILES <= 256, "FsService supports at most 256 open files");

    /// Finds the FAT partition (MBR or bare volume) and mounts it. A damaged boot sector is `Corrupt`, never a
    /// panic: the engine validates the BPB and the partition is bounds-checked here first.
    pub fn mount(mut dev: D, token: &'m mut MountToken) -> Result<Self, FsError> {
        let () = Self::FILES_FIT;
        let mut s0 = [0u8; SECTOR];
        dev.read_sectors(0, &mut s0).map_err(|_| FsError::Io)?;
        let part = find_fat_partition(&s0, dev.sector_count()).ok_or(FsError::Corrupt)?;
        let window = Window { dev, start: part.start, count: part.count };
        let fat = Fat::mount_with(Adapter(window), token, Options::new()).map_err(|e| FsError::from(e.kind()))?;
        let slots =
            core::array::from_fn(|_| Slot { file: None, generation: 0, owner: 0, readable: false, writable: false });
        Ok(Self { fat, slots, needs_sync: false })
    }

    /// Issues a capability with a fresh id (a global monotonic counter, never reused, unique across mounts).
    pub fn grant(&mut self, prefix: &str, rights: Rights) -> Result<Capability, FsError> {
        let prefix = Prefix::new(prefix)?;
        // One counter for every mount, so a capability of one volume never matches another volume's handles. It
        // stops at u32::MAX instead of wrapping: an exhausted counter refuses, it never reissues an id.
        let id = NEXT_CAP
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| FsError::Invalid)?;
        Ok(Capability { id, prefix, rights })
    }

    /// Ends a capability: closes every file it still has open and frees the slots. The kernel calls this when the
    /// owning app exits or the capability is withdrawn. The capability is consumed, and its id is never reissued, on this or any other mount.
    pub fn revoke(&mut self, cap: Capability) -> Result<(), FsError> {
        let mut result = Ok(());
        for i in 0..FILES {
            if self.slots[i].owner == cap.id {
                if let Some(file) = self.slots[i].file.take() {
                    if let Err(e) = self.close_file(file) {
                        result = Err(e);
                    }
                }
            }
        }
        result
    }

    /// Closes an engine file. When that fails the engine holds the file's slot until a sync succeeds, so remember
    /// it and try at once; later requests retry through `reclaim` (a flaky card must not leak slots for good).
    fn close_file(&mut self, file: File<'m>) -> Result<(), FsError> {
        let result = self.fat.close(file).map_err(|e| FsError::from(e.kind()));
        if result.is_err() {
            self.needs_sync = true;
            self.reclaim();
        }
        result
    }

    /// Best-effort sync after a failed close; a read-only mount or a still-failing card simply leaves it pending.
    fn reclaim(&mut self) {
        if self.needs_sync && self.fat.sync().is_ok() {
            self.needs_sync = false;
        }
    }

    /// Flushes file sizes and FAT state; call before the card can be removed or power cut.
    pub fn sync(&mut self) -> Result<(), FsError> {
        let r = self.fat.sync().map_err(|e| FsError::from(e.kind()));
        self.needs_sync = r.is_err() && self.needs_sync;
        r
    }

    /// Gives the device back after writing everything.
    pub fn unmount(self) -> Result<D, FsError> {
        let adapter = self.fat.unmount().map_err(|e| FsError::from(e.kind()))?;
        Ok(adapter.0.dev)
    }

    /// Walks to the directory holding the last component; returns it and the leaf name. `path` must be below the
    /// volume root (it has a leaf).
    fn parent<'p>(&mut self, path: &'p str) -> Result<(Dir, &'p str), FsError> {
        let mut dir = self.fat.root();
        let mut it = components(path)?;
        let mut leaf = it.next().ok_or(FsError::BadPath)?;
        for next in it {
            dir = self.fat.open_dir(dir, leaf).map_err(|e| FsError::from(e.kind()))?;
            leaf = next;
        }
        Ok((dir, leaf))
    }

    fn dir_at(&mut self, path: &str) -> Result<Dir, FsError> {
        let mut dir = self.fat.root();
        for c in components(path)? {
            dir = self.fat.open_dir(dir, c).map_err(|e| FsError::from(e.kind()))?;
        }
        Ok(dir)
    }

    pub fn stat(&mut self, cap: &Capability, path: &str) -> Result<Stat, FsError> {
        check(cap, path, false, false)?;
        if path == "/" {
            return Ok(Stat { kind: FileKind::Dir, size: 0 });
        }
        let (dir, leaf) = self.parent(path)?;
        let m = self.fat.metadata(dir, leaf).map_err(|e| FsError::from(e.kind()))?;
        let kind = if m.file_type() == FileType::Dir { FileKind::Dir } else { FileKind::File };
        Ok(Stat { kind, size: m.len() })
    }

    /// Lists up to `out.len()` entries of the directory at `path`, from `cursor` (0 = start).
    pub fn readdir(
        &mut self,
        cap: &Capability,
        path: &str,
        cursor: u64,
        out: &mut [DirEntry],
    ) -> Result<ReadDir, FsError> {
        check(cap, path, false, false)?;
        if out.is_empty() {
            return Err(FsError::Invalid);
        }
        let dir = self.dir_at(path)?;
        let (mut count, mut last) = (0usize, None);
        self.fat
            .list(dir, DirCursor::from_raw(cursor), |e| {
                if count == out.len() {
                    return ControlFlow::Break(());
                }
                if fill(&mut out[count], e).is_some() {
                    count += 1;
                }
                last = Some(e.next_cursor().into_raw());
                ControlFlow::Continue(())
            })
            .map_err(|e| FsError::from(e.kind()))?;
        // The listing stopped on a full buffer exactly when the callback broke; resume after the last entry seen.
        let next = if count == out.len() && count > 0 { last } else { None };
        Ok(ReadDir { count, next })
    }

    pub fn mkdir(&mut self, cap: &Capability, path: &str) -> Result<(), FsError> {
        check(cap, path, true, true)?;
        let (dir, leaf) = self.parent(path)?;
        self.fat.create_dir(dir, leaf).map(|_| ()).map_err(|e| e.kind().into())
    }

    /// Removes a file or an empty directory.
    pub fn remove(&mut self, cap: &Capability, path: &str) -> Result<(), FsError> {
        check(cap, path, true, true)?;
        self.reclaim();
        let (dir, leaf) = self.parent(path)?;
        let m = self.fat.metadata(dir, leaf).map_err(|e| FsError::from(e.kind()))?;
        if m.file_type() == FileType::Dir {
            self.fat.remove_dir(dir, leaf).map_err(|e| e.kind().into())
        } else {
            self.fat.remove_file(dir, leaf).map_err(|e| e.kind().into())
        }
    }

    /// Renames or moves within the capability: both ends must be inside it.
    pub fn rename(&mut self, cap: &Capability, from: &str, to: &str) -> Result<(), FsError> {
        check(cap, from, true, true)?;
        check(cap, to, true, true)?;
        self.reclaim();
        let (fd, fname) = self.parent(from)?;
        let (td, tname) = self.parent(to)?;
        self.fat.rename(fd, fname, td, tname).map_err(|e| e.kind().into())
    }

    pub fn open(&mut self, cap: &Capability, path: &str, mode: OpenMode) -> Result<FileHandle, FsError> {
        let writes = mode != OpenMode::Read;
        let reads = matches!(mode, OpenMode::Read | OpenMode::Update);
        if reads && !cap.rights.read {
            return Err(FsError::Denied);
        }
        check(cap, path, writes, true)?;
        self.reclaim();
        let index = self.slots.iter().position(|s| s.file.is_none()).ok_or(FsError::TooManyOpen)?;
        let (dir, leaf) = self.parent(path)?;
        let o = OpenOptions::new();
        let o = match mode {
            OpenMode::Read => o.read(),
            OpenMode::Update => o.read().write(),
            OpenMode::Create => o.write().create().truncate(),
            OpenMode::Append => o.write().create().append(),
        };
        let file = self.fat.open(dir, leaf, o).map_err(|e| FsError::from(e.kind()))?;
        let s = &mut self.slots[index];
        s.generation = s.generation.wrapping_add(1);
        *s = Slot { file: Some(file), generation: s.generation, owner: cap.id, readable: reads, writable: writes };
        Ok(FileHandle { index: index as u8, generation: s.generation })
    }

    fn slot(&self, cap: &Capability, h: FileHandle) -> Result<usize, FsError> {
        let i = usize::from(h.index);
        match self.slots.get(i) {
            Some(s) if s.file.is_some() && s.generation == h.generation && s.owner == cap.id => Ok(i),
            _ => Err(FsError::BadHandle),
        }
    }

    pub fn read(&mut self, cap: &Capability, h: FileHandle, buf: &mut [u8]) -> Result<usize, FsError> {
        let i = self.slot(cap, h)?;
        if !self.slots[i].readable || !cap.rights.read {
            return Err(FsError::Denied);
        }
        let file = self.slots[i].file.as_ref().ok_or(FsError::BadHandle)?;
        self.fat.read(file, buf).map_err(|e| e.kind().into())
    }

    pub fn write(&mut self, cap: &Capability, h: FileHandle, data: &[u8]) -> Result<usize, FsError> {
        let i = self.slot(cap, h)?;
        if !self.slots[i].writable || !cap.rights.write {
            return Err(FsError::Denied);
        }
        let file = self.slots[i].file.as_ref().ok_or(FsError::BadHandle)?;
        self.fat.write(file, data).map_err(|e| e.kind().into())
    }

    pub fn seek(&mut self, cap: &Capability, h: FileHandle, to: SeekFrom) -> Result<u64, FsError> {
        let i = self.slot(cap, h)?;
        let file = self.slots[i].file.as_ref().ok_or(FsError::BadHandle)?;
        let pos = match to {
            SeekFrom::Start(n) => hadris_fs::SeekFrom::Start(n),
            SeekFrom::Current(n) => hadris_fs::SeekFrom::Current(n),
            SeekFrom::End(n) => hadris_fs::SeekFrom::End(n),
        };
        self.fat.seek(file, pos).map_err(|e| e.kind().into())
    }

    pub fn close(&mut self, cap: &Capability, h: FileHandle) -> Result<(), FsError> {
        let i = self.slot(cap, h)?;
        let file = self.slots[i].file.take().ok_or(FsError::BadHandle)?;
        self.close_file(file)
    }
}

/// The scope gate, run before any volume access: path shape, then prefix, then rights. `below` demands a strict
/// descendant of the prefix (the capability's own root is never removed, renamed or recreated).
fn check(cap: &Capability, path: &str, write: bool, below: bool) -> Result<(), FsError> {
    validate(path)?;
    let inside = if below { cap.prefix.covers_below(path) } else { cap.prefix.covers(path) };
    let allowed = if write { cap.rights.write } else { cap.rights.read };
    if inside && allowed {
        Ok(())
    } else {
        Err(FsError::Denied)
    }
}

/// Copies a listed entry into `out`; `None` when its name does not fit [`NAME_MAX`] bytes.
fn fill(out: &mut DirEntry, e: &hadris_fat::embedded::Entry<'_, '_>) -> Option<()> {
    let mut n = 0usize;
    for ch in e.chars() {
        let mut tmp = [0u8; 4];
        let b = ch.encode_utf8(&mut tmp).as_bytes();
        if n + b.len() > NAME_MAX {
            return None;
        }
        out.name[n..n + b.len()].copy_from_slice(b);
        n += b.len();
    }
    out.len = n as u8;
    out.kind = if e.is_dir() { FileKind::Dir } else { FileKind::File };
    out.size = e.len();
    Some(())
}
