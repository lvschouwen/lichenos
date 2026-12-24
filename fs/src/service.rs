//! The capability-shaped service. Every entry point takes the caller's [`Capability`] and checks it before the
//! volume is touched; a request outside the capability is `FsError::Denied`.

use crate::backend::{Backend, MountError};
use crate::error::FsError;
use crate::path::{validate, Prefix, NAME_MAX};
use core::sync::atomic::{AtomicU32, Ordering};

/// Next capability id; 0 is never issued (the empty-slot owner).
static NEXT_CAP: AtomicU32 = AtomicU32::new(1);

/// How far past the end of its file a write may start (#968). Both engines fill the gap with zeros inside that one
/// request, and the service has one thread: without a limit a single byte written far out holds everybody up for as long
/// as the card takes, and fills it. This much is 128 sectors of zeros. A file grows further by being written.
pub const GAP_MAX: u64 = 64 * 1024;

/// How much of a file one request copies (#968). LittleFS never writes in place: what lies behind a write in the middle of a
/// file moves along before the next sync, seek, read or close. Up to this much is done within that request; with more to
/// go it copies one part and answers `InProgress`, others get their turn, and the caller asks again.
pub const COPY_MAX: u64 = 64 * 1024;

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

    /// Fills the entry from a backend's listing; `None` (entry left unchanged in `kind` and `size`, name undefined)
    /// when the name does not fit [`NAME_MAX`] bytes.
    pub fn set(&mut self, name: impl Iterator<Item = char>, kind: FileKind, size: u64) -> Option<()> {
        let mut n = 0usize;
        for ch in name {
            let mut tmp = [0u8; 4];
            let b = ch.encode_utf8(&mut tmp).as_bytes();
            if n + b.len() > NAME_MAX {
                return None;
            }
            self.name[n..n + b.len()].copy_from_slice(b);
            n += b.len();
        }
        self.len = n as u8;
        self.kind = kind;
        self.size = size;
        Some(())
    }
}

/// One `readdir` batch: `count` entries written, and the cursor to continue with when the buffer filled
/// (`None` = listing finished). Cursors are opaque and may be forged by the caller; the engine bounds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadDir {
    pub count: usize,
    pub next: Option<u64>,
}

/// Where a listing stopped, for the engine to go on there (`readdir_from`): one for each listing of one directory. It is
/// only a shortcut. The cursor says what comes next, and an engine that cannot use the place any more walks to it.
#[derive(Clone, Copy)]
pub struct Place(pub(crate) littlefs::DirPlace);

impl Place {
    pub const fn none() -> Self {
        Self(littlefs::DirPlace::none())
    }
}

struct Slot<F> {
    file: Option<F>,
    generation: u16,
    owner: u32,
    readable: bool,
    writable: bool,
    /// The position may be past the file's end: looked at before the next write.
    moved: bool,
    /// A long copy was begun (`COPY_MAX`): the engine finishes it before the next write.
    copying: bool,
}

/// The mounted volume and its open-file table: capability checks and handle bookkeeping over a [`Backend`].
pub struct FsService<'m, B: Backend<'m, FILES>, const FILES: usize = 4> {
    vol: B,
    slots: [Slot<B::File>; FILES],
    _token: core::marker::PhantomData<&'m mut B::Token>,
}

impl<'m, B: Backend<'m, FILES>, const FILES: usize> FsService<'m, B, FILES> {
    /// Handle indices are `u8`.
    const FILES_FIT: () = assert!(FILES <= 256, "FsService supports at most 256 open files");

    /// Mounts the volume. The backend's outcomes stay apart (`MountError`): a damaged boot sector is `Corrupt`,
    /// never a panic, and a failed mount writes nothing.
    pub fn mount(dev: B::Dev, token: &'m mut B::Token) -> Result<Self, MountError> {
        let () = Self::FILES_FIT;
        let vol = B::mount(dev, token)?;
        let slots = core::array::from_fn(|_| Slot {
            file: None,
            generation: 0,
            owner: 0,
            readable: false,
            writable: false,
            moved: false,
            copying: false,
        });
        Ok(Self { vol, slots, _token: core::marker::PhantomData })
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
    /// owning app exits or the capability is withdrawn. The capability is consumed, and its id is never reissued, on this or
    /// any other mount. A file with more than `COPY_MAX` still to copy stays as its last sync left it (nobody is there to
    /// ask again), which is `InProgress` here.
    pub fn revoke(&mut self, cap: Capability) -> Result<(), FsError> {
        let mut result = Ok(());
        for i in 0..FILES {
            if self.slots[i].owner == cap.id
                && let Some(file) = self.slots[i].file.take()
                && let Err(e) = self.close_now(file)
            {
                result = Err(e);
            }
        }
        result
    }

    /// One step of the backend's background work (see [`Backend::idle_step`]); call when no request is waiting.
    pub fn idle_step(&mut self) -> Result<bool, FsError> {
        self.vol.idle_step()
    }

    /// A change at `path` has to wait: see [`Backend::must_wait`].
    pub fn must_wait(&self, path: &str, takes: bool) -> bool {
        self.vol.must_wait(path, takes)
    }

    /// The same for a request on `h`, which `writes` or may finish what was written before.
    pub fn must_wait_file(&self, h: FileHandle, writes: bool) -> bool {
        match self.slots.get(usize::from(h.index)) {
            Some(Slot { file: Some(file), generation, .. }) if *generation == h.generation => {
                self.vol.must_wait_file(file, writes)
            }
            _ => false, // the request itself says what is wrong with it
        }
    }

    /// The same for a sync of everything that `cap` has open.
    pub fn must_wait_all(&self, cap: &Capability) -> bool {
        let own = self.slots.iter().filter(|s| s.owner == cap.id);
        own.filter_map(|s| s.file.as_ref()).any(|file| self.vol.must_wait_file(file, false))
    }

    /// One step of what they wait for.
    pub fn search_step(&mut self) -> Result<(), FsError> {
        self.vol.search_step()
    }

    /// Flushes file sizes and volume state; call before the card can be removed or power cut. Files with a long copy
    /// ahead (`COPY_MAX`) come last, when all others are durable: a power-off does not wait for ever (#981). An error
    /// of one file does not hold back the others; the first one is the answer.
    pub fn sync(&mut self) -> Result<(), FsError> {
        let (mut long, mut first) = ([false; FILES], Ok(()));
        for (s, long) in self.slots.iter().zip(&mut long) {
            let Some(file) = s.file.as_ref().filter(|_| s.writable) else { continue };
            *long = self.vol.rest(file).is_ok_and(|n| n > COPY_MAX);
            if !*long {
                first = first.and(self.vol.sync_file(file));
            }
        }
        first = first.and(self.vol.flush());
        if !long.contains(&true) {
            return first;
        }
        for (s, _) in self.slots.iter().zip(long).filter(|(_, long)| *long) {
            let Some(file) = &s.file else { continue };
            first = first.and(self.vol.sync_file(file));
        }
        first.and(self.vol.flush())
    }

    /// Makes what is closed durable: names, and the data behind them. On LittleFS a file that is open stays as its last
    /// sync left it; FAT writes in place, so there an open file is finished along with the rest, with nothing to copy.
    pub fn flush(&mut self) -> Result<(), FsError> {
        self.vol.flush()
    }

    /// Closes `file` without a long copy.
    fn close_now(&mut self, file: B::File) -> Result<(), FsError> {
        if self.vol.rest(&file).is_ok_and(|n| n > COPY_MAX) {
            return self.vol.abandon(file).and(Err(FsError::InProgress));
        }
        self.vol.close(file)
    }

    /// Before a request that ends the writing of the file in slot `i`: at most `COPY_MAX` bytes are left to copy, or one
    /// part of them is copied now and the request waits (`InProgress`).
    fn settled(&mut self, i: usize) -> Result<u64, FsError> {
        let s = &mut self.slots[i];
        let file = s.file.as_ref().ok_or(FsError::BadHandle)?;
        let rest = self.vol.rest(file)?;
        s.copying = rest > COPY_MAX;
        if s.copying {
            self.vol.settle(file, COPY_MAX)?;
            return Err(FsError::InProgress);
        }
        Ok(rest)
    }

    /// `sync` for a capability: its own files, one part of a long copy at a time, then what the volume itself holds back.
    /// Another's unfinished file is not its business and not its wait. Writing costs card wear, so it needs the right.
    pub fn sync_as(&mut self, cap: &Capability) -> Result<(), FsError> {
        if !cap.rights.write {
            return Err(FsError::Denied);
        }
        let mut copied = 0;
        for i in 0..FILES {
            if self.slots[i].file.is_none() || self.slots[i].owner != cap.id || !self.slots[i].writable {
                continue;
            }
            let file = self.slots[i].file.as_ref().ok_or(FsError::BadHandle)?;
            if copied > 0 && copied + self.vol.rest(file)? > COPY_MAX {
                return Err(FsError::InProgress); // the files before this one are done
            }
            copied += self.settled(i)?;
            let file = self.slots[i].file.as_ref().ok_or(FsError::BadHandle)?;
            self.vol.sync_file(file)?;
        }
        self.vol.flush()
    }

    /// `(free, total)` bytes of the volume holding `path` (readable by `cap`), from a known count; `None` while unknown.
    pub fn known_space(&mut self, cap: &Capability, path: &str) -> Result<Option<(u64, u64)>, FsError> {
        check::<B, FILES>(cap, path, false, false)?;
        self.vol.known_space(path)
    }

    /// Free space of the volume in bytes.
    pub fn free_space(&mut self) -> Result<u64, FsError> {
        self.vol.free_space()
    }

    /// Read-only walk of the whole volume (`deep`: reads every file through): the owner-run Check of #836. Not for the
    /// request path.
    pub fn check(&mut self, deep: bool) -> crate::CheckReport {
        crate::check_volume::<B, FILES>(&mut self.vol, deep)
    }

    /// See [`Backend::unclosed`].
    pub fn unclosed(&self) -> Option<bool> {
        self.vol.unclosed()
    }

    /// How many files `cap` has open.
    pub fn open_files(&self, cap: &Capability) -> usize {
        self.slots.iter().filter(|s| s.file.is_some() && s.owner == cap.id).count()
    }

    /// Gives the device back after writing everything.
    pub fn unmount(mut self) -> Result<B::Dev, FsError> {
        // The volume's own sync stops at the first file that fails, so every file gets its turn here. Its answer counts: it
        // tries again what failed.
        let _ = self.sync();
        self.vol.unmount()
    }

    pub fn stat(&mut self, cap: &Capability, path: &str) -> Result<Stat, FsError> {
        check::<B, FILES>(cap, path, false, false)?;
        self.vol.stat(path)
    }

    /// Lists up to `out.len()` entries of the directory at `path`, from `cursor` (0 = start).
    pub fn readdir(
        &mut self,
        cap: &Capability,
        path: &str,
        cursor: u64,
        out: &mut [DirEntry],
    ) -> Result<ReadDir, FsError> {
        self.readdir_from(cap, path, cursor, &mut Place::none(), out)
    }

    /// `readdir` of a listing that goes on: `place` is the one of its last call, `Place::none()` for the first.
    pub fn readdir_from(
        &mut self,
        cap: &Capability,
        path: &str,
        cursor: u64,
        place: &mut Place,
        out: &mut [DirEntry],
    ) -> Result<ReadDir, FsError> {
        check::<B, FILES>(cap, path, false, false)?;
        if out.is_empty() {
            return Err(FsError::Invalid);
        }
        self.vol.readdir_from(path, cursor, place, out)
    }

    pub fn mkdir(&mut self, cap: &Capability, path: &str) -> Result<(), FsError> {
        check::<B, FILES>(cap, path, true, true)?;
        self.vol.mkdir(path)
    }

    /// Removes a file or an empty directory.
    pub fn remove(&mut self, cap: &Capability, path: &str) -> Result<(), FsError> {
        check::<B, FILES>(cap, path, true, true)?;
        self.vol.remove(path)
    }

    /// Renames or moves within the capability: both ends must be inside it.
    pub fn rename(&mut self, cap: &Capability, from: &str, to: &str) -> Result<(), FsError> {
        check::<B, FILES>(cap, from, true, true)?;
        check::<B, FILES>(cap, to, true, true)?;
        self.vol.rename(from, to)
    }

    pub fn open(&mut self, cap: &Capability, path: &str, mode: OpenMode) -> Result<FileHandle, FsError> {
        let writes = mode != OpenMode::Read;
        let reads = matches!(mode, OpenMode::Read | OpenMode::Update);
        if reads && !cap.rights.read {
            return Err(FsError::Denied);
        }
        check::<B, FILES>(cap, path, writes, true)?;
        let index = self.slots.iter().position(|s| s.file.is_none()).ok_or(FsError::TooManyOpen)?;
        if mode == OpenMode::Create {
            // it may empty a file that another handle is far into
            self.slots.iter_mut().for_each(|s| s.moved = true);
        }
        let file = self.vol.open(path, mode)?;
        let s = &mut self.slots[index];
        s.generation = s.generation.wrapping_add(1);
        *s = Slot {
            file: Some(file),
            generation: s.generation,
            owner: cap.id,
            readable: reads,
            writable: writes,
            moved: false,
            copying: false,
        };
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
        self.settled(i)?;
        let file = self.slots[i].file.as_ref().ok_or(FsError::BadHandle)?;
        self.vol.read(file, buf)
    }

    pub fn write(&mut self, cap: &Capability, h: FileHandle, data: &[u8]) -> Result<usize, FsError> {
        let i = self.slot(cap, h)?;
        if !self.slots[i].writable || !cap.rights.write {
            return Err(FsError::Denied);
        }
        if self.slots[i].copying {
            self.settled(i)?;
        }
        let file = self.slots[i].file.as_ref().ok_or(FsError::BadHandle)?;
        // An append handle too: LittleFS fills the gap there as well. No look when something lies behind the position: there
        // is no gap then, and the look would copy all of that.
        if self.slots[i].moved && self.vol.rest(file)? == 0 {
            let at = self.vol.seek(file, SeekFrom::Current(0))?;
            let end = self.vol.seek(file, SeekFrom::End(0))?;
            self.vol.seek(file, SeekFrom::Start(at))?;
            if at.saturating_sub(end) > GAP_MAX {
                return Err(FsError::TooFar);
            }
        }
        let n = self.vol.write(file, data)?;
        self.slots[i].moved = false;
        Ok(n)
    }

    /// Moves the position, past the end too: that costs nothing until something is written there (`GAP_MAX`).
    pub fn seek(&mut self, cap: &Capability, h: FileHandle, to: SeekFrom) -> Result<u64, FsError> {
        let i = self.slot(cap, h)?;
        let file = self.slots[i].file.as_ref().ok_or(FsError::BadHandle)?;
        let at = self.vol.seek(file, SeekFrom::Current(0))?;
        // asking where the position is, or setting it where it is, ends no writing
        if matches!(to, SeekFrom::Current(0)) || matches!(to, SeekFrom::Start(n) if n == at) {
            return Ok(at);
        }
        self.settled(i)?;
        self.slots[i].moved = true;
        let file = self.slots[i].file.as_ref().ok_or(FsError::BadHandle)?;
        self.vol.seek(file, to)
    }

    /// Sets an open file's length. Not on the IPC protocol yet; the backend contract has it for #832.
    pub fn truncate(&mut self, cap: &Capability, h: FileHandle, len: u64) -> Result<(), FsError> {
        let i = self.slot(cap, h)?;
        if !self.slots[i].writable || !cap.rights.write {
            return Err(FsError::Denied);
        }
        self.slots.iter_mut().for_each(|s| s.moved = true);
        let file = self.slots[i].file.as_ref().ok_or(FsError::BadHandle)?;
        self.vol.truncate(file, len)
    }

    /// Writes what is left and gives the slot back; `InProgress` leaves the file open.
    pub fn close(&mut self, cap: &Capability, h: FileHandle) -> Result<(), FsError> {
        let i = self.slot(cap, h)?;
        let settled = self.settled(i);
        if settled == Err(FsError::InProgress) {
            return Err(FsError::InProgress);
        }
        let file = self.slots[i].file.take().ok_or(FsError::BadHandle)?;
        match settled {
            Ok(_) => self.vol.close(file),
            // the slot is free also after a copy that failed, and the copy is not begun again
            Err(e) => self.vol.abandon(file).and(Err(e)),
        }
    }
}

/// The scope gate, run before any volume access: path shape, then prefix, then rights. `below` demands a strict
/// descendant of the prefix (the capability's own root is never removed, renamed or recreated).
fn check<'m, B: Backend<'m, FILES>, const FILES: usize>(
    cap: &Capability,
    path: &str,
    write: bool,
    below: bool,
) -> Result<(), FsError> {
    validate(path)?;
    // The gate must fold names exactly as the volume does, or a path that differs only in case names another
    // directory on a case-sensitive volume while passing the prefix check.
    let exact = B::case_sensitive(cap.prefix.as_str());
    // A path that lies in another volume than the prefix (a mixed-case spelling of a LittleFS name routes to FAT) is out.
    if cap.prefix.as_str() != "/" && B::case_sensitive(path) != exact {
        return Err(FsError::Denied);
    }
    let inside = if below { cap.prefix.covers_below_with(path, exact) } else { cap.prefix.covers_with(path, exact) };
    let allowed = if write { cap.rights.write } else { cap.rights.read };
    if inside && allowed {
        Ok(())
    } else {
        Err(FsError::Denied)
    }
}

#[cfg(test)]
mod tests;
