//! The fs service on the IPC router (#630, `svc::id::FS`): lichen-fs's `FsService` behind `ipc::Services`, on core 0.
//!
//! - **Who may use it.** The router admits a process only with the FS bit in its services mask (SVC_CONNECT is
//!   refused otherwise, deny by default). Inside, a `Policy` maps each connection to a lichen-fs `Capability`: a path
//!   prefix and read/write rights, or none (every request EACCES). The capability is granted at the connection's first
//!   request and revoked when it closes (its open files are closed then), so one app never reaches another's files.
//! - **Paths.** Apps see the card under `/sd` (`MOUNT`); `/sd/x` is the volume's `/x`. Anything else is ENOENT.
//! - **The card.** A `Medium` (the kernel's SD driver, a RAM disk in the tests) reports the card and hands out a
//!   device when one is ready. The volume is mounted at the first request that needs it, never in a serve pass of its
//!   own. No card is ENODEV, never a fault. A card whose mount failed is not tried again until the medium reports a
//!   new card (`CardState::generation`).
//! - **Who gets which scope.** `ByOrigin`: a process the kernel loaded from its own image (`Origin::System`, from the
//!   kernel's books, never from the app) gets the whole card; any other process nothing (an SD app's
//!   `/lichen/apps/<id>` comes with #634's manifests). Deny by default: a pid the kernel cannot place is refused too.
//! - **Remount (rev-630 L5).** Only a failing device clears the engine's held slots: when `IO_STREAK` requests in a
//!   row fail with `Io` *and* the medium counted block-layer faults during each (`Medium::faults`), the service drops
//!   the volume and every capability, file and directory with it, tells the medium (`Medium::failed`, which
//!   re-probes), and mounts anew at the next request. A single fault fails only its caller; engine-level refusals
//!   (`ReadOnly`, `Corrupt`, ...) never tear down. At most one remount per card generation and `REMOUNT_MAX` per boot,
//!   so a dead card cannot drive a remount loop.
//! - **Replies** go out at the request's version; a malformed request is answered with the wire error's errno (EPROTO,
//!   ENOTSUP for another version). A call that carries a handle, or a oneway SEND, is refused (as `inputipc`).
//!
//! Directories are read one entry per READDIR from a directory id (`open::DIR`), whose path and cursor live here
//! (`DIRS` slots for all connections). File ids are lichen-fs handles (`FileHandle::to_raw`, below 2^24); directory
//! ids carry `DIR_BIT`. Both are checked against the connection on every use.
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, CONN_MAX, MSG_MAX};
use lichen_abi::err;
use lichen_abi::manifest::Origin;
use lichen_abi::msg::{decode, encode_at};
use lichen_abi::svc::fs::{self, open, Card, DirEntry, FileKind, Reply, Request, Stat, Whence, IO_MAX, PATH_MAX};
use lichen_abi::svc::id;
/// What a `Medium` implements and hands over, so the kernel needs no lichen-fs dependency of its own.
pub use lichen_fs::{BlockDevice, BlockError, MountToken, Rights};
use lichen_fs::{Capability, FileHandle, FsError, FsService, OpenMode, SeekFrom};

/// Where apps see the card.
pub const MOUNT: &str = "/sd";
/// Directory ids: this bit, the slot's generation << 8 and its index.
pub const DIR_BIT: u32 = 1 << 31;
/// Directories open at once, over all connections.
pub const DIRS: usize = 4;

/// The card as its driver knows it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CardState {
    /// A card answered and came up.
    pub present: bool,
    /// 512-byte sectors (0 when absent).
    pub sectors: u64,
    pub write_protected: bool,
    /// Bumped by the driver each time a card comes up: a new card (or the same one re-probed) may be mounted again.
    pub generation: u32,
}

/// The block device's side: the card's state, and a device plus a mount token while a card is ready.
pub trait Medium<'m> {
    type Dev: BlockDevice;
    fn card(&self) -> CardState;
    /// A device for the card that is up now, and a token for its mount. Called only while nothing is mounted (the
    /// previous mount's service and files are gone, so a token may be reused).
    fn attach(&mut self) -> Option<(Self::Dev, &'m mut MountToken)>;
    /// The mounted volume failed for good (repeated device faults): the driver may re-probe the card.
    fn failed(&mut self);
    /// Block transfers that failed in the device (not refusals such as a write-protected card or an out-of-range
    /// block), counted since boot; only its change matters.
    fn faults(&self) -> u32;
}

/// What a connection may do on the card: a prefix of the volume (`/` = all of it) and rights, or None.
pub trait Policy {
    fn scope(&self, c: &ConnInfo) -> Option<(&'static str, Rights)>;
}

/// The kernel's policy: `origin(pid)` is where the kernel loaded that process from (its own books; None for a pid it
/// cannot place). System processes get the whole card, read and write; SD processes and unknown pids nothing, until
/// #634 gives an SD app its own prefix.
#[derive(Clone, Copy, Debug)]
pub struct ByOrigin<F>(pub F);
impl<F: Fn(u32) -> Option<Origin>> Policy for ByOrigin<F> {
    fn scope(&self, c: &ConnInfo) -> Option<(&'static str, Rights)> {
        match (self.0)(c.pid)? {
            Origin::System => Some(("/", Rights::READ_WRITE)),
            Origin::Sd => None,
        }
    }
}

/// Requests in a row that must fail with a device fault before the volume is dropped and mounted again.
pub const IO_STREAK: u32 = 3;
/// Remounts per boot at most (and one per card generation).
pub const REMOUNT_MAX: u32 = 4;

/// One connection's state: its process and its capability on the current mount (None: not granted yet).
struct Conn {
    used: bool,
    pid: u32,
    /// The mount this capability was granted on (`FsIpc::mounts`).
    mount: u32,
    cap: Option<Capability>,
}
const CONN0: Conn = Conn { used: false, pid: 0, mount: 0, cap: None };

/// An open directory: its volume path, where the listing is, and its owner.
#[derive(Clone, Copy)]
struct DirSlot {
    conn: u8,
    gen: u8,
    path: [u8; PATH_MAX],
    len: u8,
    cursor: Option<u64>,
}

/// Request-local buffers the reply borrows (the request buffer itself is the reply's destination). On core 0's
/// stack for one call: IO_MAX bytes and one entry.
struct Scratch {
    data: [u8; IO_MAX],
    entry: [lichen_fs::DirEntry; 1],
}
impl Scratch {
    const fn new() -> Self {
        Self { data: [0; IO_MAX], entry: [lichen_fs::DirEntry::EMPTY] }
    }
}

pub struct FsIpc<'m, M: Medium<'m>, P: Policy, const FILES: usize> {
    medium: M,
    policy: P,
    vol: Option<FsService<'m, M::Dev, FILES>>,
    /// Mounts so far: a capability of an earlier mount is never used on a later one.
    mounts: u32,
    /// The card generation whose mount failed (no retry until the driver reports another).
    refused: Option<(u32, FsError)>,
    /// Requests in a row that failed with a device fault.
    io_streak: u32,
    /// The card generation of the last remount, and remounts so far.
    remounted: Option<u32>,
    remounts: u32,
    conns: [Conn; CONN_MAX],
    dirs: [Option<DirSlot>; DIRS],
    dir_gen: u8,
}

impl<'m, M: Medium<'m>, P: Policy, const FILES: usize> FsIpc<'m, M, P, FILES> {
    pub fn new(medium: M, policy: P) -> Self {
        Self {
            medium,
            policy,
            vol: None,
            mounts: 0,
            refused: None,
            io_streak: 0,
            remounted: None,
            remounts: 0,
            conns: [CONN0; CONN_MAX],
            dirs: [None; DIRS],
            dir_gen: 0,
        }
    }

    /// `new`, built in place at `p` field by field: the service is about 6 KB (16 connections' capabilities, the
    /// mounted engine), more than core 0's 16 KB stack should carry for a moment, so the kernel never builds it by value.
    ///
    /// # Safety
    /// `p` is valid for writes of `Self` and aligned, and nothing refers into it (as `Router::init_at`).
    pub unsafe fn init_at(p: *mut Self, medium: M, policy: P) {
        use core::ptr::addr_of_mut;
        // SAFETY: the caller's contract; each field is written once, before anything reads it.
        unsafe {
            addr_of_mut!((*p).medium).write(medium);
            addr_of_mut!((*p).policy).write(policy);
            addr_of_mut!((*p).vol).write(None);
            addr_of_mut!((*p).mounts).write(0);
            addr_of_mut!((*p).refused).write(None);
            addr_of_mut!((*p).io_streak).write(0);
            addr_of_mut!((*p).remounted).write(None);
            addr_of_mut!((*p).remounts).write(0);
            let conns = addr_of_mut!((*p).conns) as *mut Conn;
            for i in 0..CONN_MAX {
                conns.add(i).write(CONN0);
            }
            let dirs = addr_of_mut!((*p).dirs) as *mut Option<DirSlot>;
            for i in 0..DIRS {
                dirs.add(i).write(None);
            }
            addr_of_mut!((*p).dir_gen).write(0);
        }
    }

    pub fn medium(&mut self) -> &mut M {
        &mut self.medium
    }
    pub fn mounted(&self) -> bool {
        self.vol.is_some()
    }
    /// Connections that hold a capability on the current mount.
    pub fn clients(&self) -> usize {
        self.conns.iter().filter(|c| c.used && c.cap.is_some()).count()
    }

    /// The volume, mounting it when a card is up and was not refused already.
    fn volume(&mut self) -> Result<&mut FsService<'m, M::Dev, FILES>, isize> {
        if self.vol.is_none() {
            let card = self.medium.card();
            if !card.present {
                return Err(err::ENODEV);
            }
            if let Some((g, e)) = self.refused {
                if g == card.generation {
                    return Err(errno(e));
                }
            }
            let (dev, token) = self.medium.attach().ok_or(err::ENODEV)?;
            match FsService::mount(dev, token) {
                Ok(v) => {
                    self.vol = Some(v);
                    self.mounts = self.mounts.wrapping_add(1);
                    self.refused = None;
                }
                Err(e) => {
                    self.refused = Some((card.generation, e));
                    return Err(errno(e));
                }
            }
        }
        self.vol.as_mut().ok_or(err::ENODEV)
    }

    /// Drop the volume and everything granted on it, flushing what it can, and let the driver re-probe.
    fn teardown(&mut self) {
        if let Some(v) = self.vol.take() {
            let _ = v.unmount();
        }
        for c in self.conns.iter_mut() {
            c.cap = None;
        }
        self.dirs = [None; DIRS];
        self.medium.failed();
    }

    /// The connection's slot, taken at its first request; its capability on the current mount, granted now if needed.
    fn cap(&mut self, c: &ConnInfo) -> Result<usize, isize> {
        let i = c.conn as usize;
        let slot = self.conns.get_mut(i).ok_or(err::EINVAL)?;
        if !slot.used || slot.pid != c.pid {
            *slot = Conn { used: true, pid: c.pid, mount: 0, cap: None };
        }
        let (prefix, rights) = self.policy.scope(c).ok_or(err::EACCES)?;
        let mounts = self.mounts;
        if self.conns[i].cap.is_none() || self.conns[i].mount != mounts {
            let v = self.volume()?;
            let cap = v.grant(prefix, rights).map_err(errno)?;
            let mounts = self.mounts;
            self.conns[i].cap = Some(cap);
            self.conns[i].mount = mounts;
        } else {
            self.volume()?;
        }
        Ok(i)
    }

    /// One decoded request: the reply borrows only `scratch`.
    fn handle<'s>(&mut self, c: &ConnInfo, req: Request<'_>, scratch: &'s mut Scratch) -> Result<Reply<'s>, isize> {
        if let Request::Card = req {
            let card = self.medium.card();
            return Ok(Reply::Card(Card {
                present: card.present,
                mounted: self.vol.is_some(),
                read_only: card.write_protected,
                capacity: card.sectors.saturating_mul(512),
            }));
        }
        lichen_abi::manifest::permits(c.caps, id::FS, op_of(&req), None)?;
        let i = self.cap(c)?;
        let faults = self.medium.faults();
        let r = self.op(i, req, scratch);
        self.note(r.as_ref().err().copied(), faults);
        r.map_err(|e| match e {
            Fail::Fs(e) => errno(e),
            Fail::Errno(n) => n,
        })
    }

    /// Book a request's outcome (`faults`: the medium's count before it): `IO_STREAK` device faults in a row drop the
    /// volume, within the remount limits; anything else ends the streak.
    fn note(&mut self, e: Option<Fail>, faults: u32) {
        let device = e == Some(Fail::Fs(FsError::Io)) && self.medium.faults() != faults;
        if !device {
            self.io_streak = 0;
            return;
        }
        self.io_streak += 1;
        let generation = self.medium.card().generation;
        if self.io_streak >= IO_STREAK && self.remounted != Some(generation) && self.remounts < REMOUNT_MAX {
            self.io_streak = 0;
            self.remounted = Some(generation);
            self.remounts += 1;
            self.teardown();
        }
    }

    fn op<'s>(&mut self, i: usize, req: Request<'_>, s: &'s mut Scratch) -> Result<Reply<'s>, Fail> {
        let cap = self.conns[i].cap.as_ref().ok_or(Fail::Errno(err::EACCES))?;
        let v = self.vol.as_mut().ok_or(Fail::Errno(err::ENODEV))?;
        Ok(match req {
            Request::Open { path, flags } if flags & open::DIR != 0 => {
                let p = volume_path(path)?;
                if flags & !(open::DIR | open::READ) != 0 {
                    return Err(Fail::Errno(err::EINVAL));
                }
                if v.stat(cap, p)?.kind != lichen_fs::FileKind::Dir {
                    return Err(Fail::Errno(err::ENOTDIR));
                }
                let id = dir_open(&mut self.dirs, &mut self.dir_gen, i as u8, p)?;
                Reply::Opened { file: id }
            }
            Request::Open { path, flags } => {
                let h = v.open(cap, volume_path(path)?, open_mode(flags)?)?;
                Reply::Opened { file: h.to_raw() }
            }
            Request::Close { file } if file & DIR_BIT != 0 => {
                let d = dir_slot(&self.dirs, i, file)?;
                self.dirs[d] = None;
                Reply::Closed
            }
            Request::Close { file } => {
                v.close(cap, handle(file)?)?;
                Reply::Closed
            }
            Request::Read { file, len } => {
                let buf = &mut s.data[..len as usize];
                let n = v.read(cap, handle(file)?, buf)?;
                Reply::Data { data: &s.data[..n] }
            }
            Request::Write { file, data } => {
                let n = v.write(cap, handle(file)?, data)?;
                Reply::Written { len: n as u16 }
            }
            Request::Seek { file, whence, offset } => {
                let to = match whence {
                    Whence::Set => SeekFrom::Start(u64::try_from(offset).map_err(|_| Fail::Errno(err::EINVAL))?),
                    Whence::Cur => SeekFrom::Current(offset),
                    Whence::End => SeekFrom::End(offset),
                };
                Reply::Sought { pos: v.seek(cap, handle(file)?, to)? }
            }
            Request::Stat { path } => {
                let st = v.stat(cap, volume_path(path)?)?;
                let kind = if st.kind == lichen_fs::FileKind::Dir { FileKind::Dir } else { FileKind::File };
                Reply::Stat(Stat { kind, size: st.size, mtime: 0 })
            }
            Request::ReadDir { dir } => {
                let d = dir_slot(&self.dirs, i, dir)?;
                let Some(slot) = self.dirs[d].as_mut() else { return Err(Fail::Errno(err::EBADF)) };
                let Some(cursor) = slot.cursor else { return Ok(Reply::Entry(None)) };
                let path = core::str::from_utf8(&slot.path[..slot.len as usize]).map_err(|_| Fail::Errno(err::EIO))?;
                let got = v.readdir(cap, path, cursor, &mut s.entry)?;
                slot.cursor = got.next;
                if got.count == 0 {
                    slot.cursor = None;
                    return Ok(Reply::Entry(None));
                }
                let e = &s.entry[0];
                let (name, truncated) = fs::fit_name(e.name());
                let kind = if e.kind == lichen_fs::FileKind::Dir { FileKind::Dir } else { FileKind::File };
                Reply::Entry(Some(DirEntry { name, kind, size: e.size, truncated }))
            }
            Request::MkDir { path } => {
                v.mkdir(cap, volume_path(path)?)?;
                Reply::Made
            }
            Request::Rename { from, to } => {
                v.rename(cap, volume_path(from)?, volume_path(to)?)?;
                Reply::Renamed
            }
            Request::Remove { path } => {
                v.remove(cap, volume_path(path)?)?;
                Reply::Removed
            }
            // The free count needs FSInfo or a walk of the whole FAT, which core 0 must not do in a request (v2
            // #473: a full walk starved it for seconds). Later with a stepped count.
            Request::StatFs { .. } | Request::Card => return Err(Fail::Errno(err::ENOTSUP)),
        })
    }
}

/// An op's failure: the engine's, or a protocol errno.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fail {
    Fs(FsError),
    Errno(isize),
}
impl From<FsError> for Fail {
    fn from(e: FsError) -> Self {
        Fail::Fs(e)
    }
}

fn op_of(r: &Request) -> u16 {
    match r {
        Request::Open { .. } => fs::op::OPEN,
        Request::Close { .. } => fs::op::CLOSE,
        Request::Read { .. } => fs::op::READ,
        Request::Write { .. } => fs::op::WRITE,
        Request::Seek { .. } => fs::op::SEEK,
        Request::Stat { .. } => fs::op::STAT,
        Request::ReadDir { .. } => fs::op::READDIR,
        Request::MkDir { .. } => fs::op::MKDIR,
        Request::Rename { .. } => fs::op::RENAME,
        Request::Remove { .. } => fs::op::REMOVE,
        Request::StatFs { .. } => fs::op::STATFS,
        Request::Card => fs::op::CARD,
    }
}

/// The volume path of an app path under `MOUNT`.
fn volume_path(p: &str) -> Result<&str, Fail> {
    match p.strip_prefix(MOUNT) {
        Some("") => Ok("/"),
        Some(rest) if rest.starts_with('/') => Ok(rest),
        _ => Err(Fail::Errno(err::ENOENT)),
    }
}

/// OPEN's flags as a lichen-fs mode. The combinations the engine has: READ; READ|WRITE (existing, no truncation);
/// WRITE|CREATE|TRUNC; WRITE|CREATE|APPEND (APPEND alone implies CREATE in the engine, so it needs CREATE here). Any
/// other combination is EINVAL rather than a mode the app did not ask for.
fn open_mode(flags: u32) -> Result<OpenMode, Fail> {
    const R: u32 = open::READ;
    const W: u32 = open::WRITE;
    const C: u32 = open::CREATE;
    const T: u32 = open::TRUNC;
    const A: u32 = open::APPEND;
    match flags {
        R => Ok(OpenMode::Read),
        f if f == R | W => Ok(OpenMode::Update),
        f if f == W | C | T => Ok(OpenMode::Create),
        f if f == W | C | A => Ok(OpenMode::Append),
        _ => Err(Fail::Errno(err::EINVAL)),
    }
}

fn handle(file: u32) -> Result<FileHandle, Fail> {
    FileHandle::from_raw(file).ok_or(Fail::Errno(err::EBADF))
}

fn dir_open(dirs: &mut [Option<DirSlot>; DIRS], gen: &mut u8, conn: u8, path: &str) -> Result<u32, Fail> {
    let d = dirs.iter().position(|s| s.is_none()).ok_or(Fail::Errno(err::EMFILE))?;
    *gen = gen.wrapping_add(1);
    let mut slot = DirSlot { conn, gen: *gen, path: [0; PATH_MAX], len: path.len() as u8, cursor: Some(0) };
    slot.path.get_mut(..path.len()).ok_or(Fail::Errno(err::ENAMETOOLONG))?.copy_from_slice(path.as_bytes());
    dirs[d] = Some(slot);
    Ok(DIR_BIT | (*gen as u32) << 8 | d as u32)
}

fn dir_slot(dirs: &[Option<DirSlot>; DIRS], conn: usize, id: u32) -> Result<usize, Fail> {
    let d = (id & 0xFF) as usize;
    match dirs.get(d) {
        Some(Some(s)) if id & DIR_BIT != 0 && id >> 8 & 0xFF == s.gen as u32 && s.conn as usize == conn => Ok(d),
        _ => Err(Fail::Errno(err::EBADF)),
    }
}

/// lichen-fs's refusals as errnos (Linux numbers, `lichen_abi::err`).
pub const fn errno(e: FsError) -> isize {
    match e {
        FsError::Denied => err::EACCES,
        FsError::BadPath | FsError::Invalid => err::EINVAL,
        FsError::NotFound => err::ENOENT,
        FsError::Exists => err::EEXIST,
        FsError::NotADirectory => err::ENOTDIR,
        FsError::IsADirectory => err::EISDIR,
        FsError::NotEmpty => err::ENOTEMPTY,
        FsError::NoSpace => err::ENOSPC,
        FsError::ReadOnly => err::EROFS,
        FsError::NameTooLong => err::ENAMETOOLONG,
        FsError::TooManyOpen => err::EMFILE,
        FsError::BadHandle => err::EBADF,
        FsError::Corrupt | FsError::Io => err::EIO,
        FsError::Unsupported => err::ENOTSUP,
    }
}

impl<'m, M: Medium<'m>, P: Policy, const FILES: usize> Services for FsIpc<'m, M, P, FILES> {
    fn exists(&self, service: u16) -> bool {
        service == id::FS
    }

    fn call(
        &mut self,
        _svc: u16,
        c: &ConnInfo,
        buf: &mut [u8; MSG_MAX],
        len: usize,
        moved: Moved,
        oneway: bool,
    ) -> SvcOut {
        if oneway {
            return SvcOut::Fail(err::ENOTSUP);
        }
        if moved.is_some() {
            return SvcOut::Fail(err::EINVAL);
        }
        self.call_in(c, buf, len, &mut Scratch::new())
    }

    fn cancel(&mut self, _svc: u16, _p: usize) -> Moved {
        Moved::NONE
    }

    fn closed(&mut self, _svc: u16, c: &ConnInfo) {
        let i = c.conn as usize;
        let Some(slot) = self.conns.get_mut(i) else { return };
        if !slot.used || slot.pid != c.pid {
            return;
        }
        let cap = slot.cap.take();
        *slot = CONN0;
        for d in self.dirs.iter_mut() {
            if d.is_some_and(|s| s.conn as usize == i) {
                *d = None;
            }
        }
        if let (Some(cap), Some(v)) = (cap, self.vol.as_mut()) {
            // A failed close leaves its slot to the engine's next sync (lichen-fs `reclaim`); a failing device shows
            // in the callers' requests, which `note` books.
            let _ = v.revoke(cap);
        }
    }

    fn rejected(&mut self, _svc: u16, _give: Moved) {}

    fn poll(&mut self, _each: &mut dyn FnMut(u16, SvcEvent)) {}
}

impl<'m, M: Medium<'m>, P: Policy, const FILES: usize> FsIpc<'m, M, P, FILES> {
    fn call_in(&mut self, c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize, s: &mut Scratch) -> SvcOut {
        let Some(msg) = buf.get(..len) else { return SvcOut::Fail(err::EINVAL) };
        let (h, req) = match decode::<Request>(msg) {
            Ok((h, Ok(r))) => (h, r),
            Ok(_) => return SvcOut::Fail(err::EPROTO),
            Err(e) => return SvcOut::Fail(e.errno()),
        };
        let reply = match self.handle(c, req, s) {
            Ok(r) => r,
            Err(e) => return SvcOut::Fail(e),
        };
        match encode_at(&reply, h.version, h.txn, buf) {
            Ok(n) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
            Err(e) => SvcOut::Fail(e.errno()),
        }
    }
}

#[cfg(test)]
mod tests;
