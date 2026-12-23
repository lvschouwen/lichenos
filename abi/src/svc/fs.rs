//! The fs service, protocol version 1 (#624): files and directories on the SD card (and flash where the policy puts
//! them, #711). A `file` is the server's id for an open file or directory, valid only on the connection that opened
//! it (the server keys it on the IPC badge, so another app cannot use a guessed id). Data moves inline, at most
//! `IO_MAX` bytes per READ or WRITE; bulk transfers through shared memory are a later op.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
/// The oldest protocol version the server still answers (`msg::Payload` versioning).
pub const VERSION_MIN: u8 = 1;
/// Longest path in bytes. Two paths (RENAME) must fit one message.
pub const PATH_MAX: usize = 116;
/// Longest directory entry name in bytes.
pub const NAME_MAX: usize = 100;
/// Most bytes one READ or WRITE moves.
pub const IO_MAX: usize = 224;
/// The smallest card PROVISION takes: 1 MiB before a 1 GiB system partition, and 1 GiB for files at least (#836).
pub const CARD_MIN_BYTES: u64 = (1 << 20) + (2 << 30);

pub mod op {
    pub const OPEN: u16 = 1;
    pub const CLOSE: u16 = 2;
    pub const READ: u16 = 3;
    pub const WRITE: u16 = 4;
    pub const SEEK: u16 = 5;
    pub const STAT: u16 = 6;
    pub const READDIR: u16 = 7;
    pub const MKDIR: u16 = 8;
    pub const RENAME: u16 = 9;
    pub const REMOVE: u16 = 10;
    pub const STATFS: u16 = 11;
    pub const CARD: u16 = 12;
    /// Flush the volume's pending writes to the card (additive, #631: a power-off syncs first).
    pub const SYNC: u16 = 13;
    /// Format the card (#836). A kernel-attested system peer only, and only the volume state it names is destroyed.
    pub const PROVISION: u16 = 14;
    /// Walk the volume read-only and report (#836). A kernel-attested system peer only.
    pub const CHECK: u16 = 15;
    // 16 is reserved: a bulk read through shared memory (docs/abi.md)
    /// The structural check of the FAT volume, which may clear its "not closed" mark (#960): start it, ask how it is,
    /// stop it. A kernel-attested system peer that manages the card's files only.
    pub const INSPECT: u16 = 17;
    /// Which card is in (#836): it changes each time a card comes up. A kernel-attested system peer that may prepare it.
    pub const GENERATION: u16 = 18;
}

/// OPEN's flags (u32); other bits are refused.
pub mod open {
    pub const READ: u32 = 1 << 0;
    pub const WRITE: u32 = 1 << 1;
    pub const CREATE: u32 = 1 << 2;
    pub const TRUNC: u32 = 1 << 3;
    pub const APPEND: u32 = 1 << 4;
    /// Open a directory for READDIR.
    pub const DIR: u32 = 1 << 5;
    pub const ALL: u32 = (1 << 6) - 1;
}

wire_enum! {
    pub enum Whence {
        Set = 0,
        Cur = 1,
        End = 2,
    }
}

wire_enum! {
    pub enum FileKind {
        File = 1,
        Dir = 2,
    }
}

wire_enum! {
    /// What is on the card, as CHECK reports it and PROVISION names it.
    pub enum Volume {
        /// All-zero first sector.
        Blank = 1,
        /// Data of another format.
        Foreign = 2,
        /// Looks like ours but is damaged.
        Corrupt = 3,
        /// Mounted.
        Ok = 4,
        /// The device failed during the mount: never formatted.
        Failed = 5,
    }
}

/// CHECK's answer. Wire: state u8, dirs u32, files u32, bytes u64, errors u32 (the counts are 0 unless `Ok`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Checked {
    pub state: Volume,
    pub dirs: u32,
    pub files: u32,
    pub bytes: u64,
    pub errors: u32,
}

wire_enum! {
    /// What INSPECT is asked to do.
    pub enum Inspect {
        Status = 1,
        /// Answered at once; the check then runs on its own, and until it ends everything but this connection's INSPECT is
        /// answered with EBUSY.
        Start = 2,
        Stop = 3,
    }
}

wire_enum! {
    /// How the structural check stands, or ended.
    pub enum InspectState {
        /// None was made since this card came up.
        None = 1,
        Running = 2,
        /// Nothing is wrong, and the card is not marked "not closed" (any more).
        Clean = 3,
        /// Something is damaged; nothing was written.
        Found = 4,
        /// Nothing is wrong, but the mark could not be taken off: a write-protected card, or one that failed at that last
        /// step.
        Kept = 5,
        /// Stopped before the end; nothing was written.
        Stopped = 6,
        /// A read failed or the card changed; nothing was written.
        Failed = 7,
    }
}

/// INSPECT's answer. Wire: state u8, unclosed bool, permille u16, findings u32, first u16.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inspection {
    pub state: InspectState,
    /// The volume was marked "not closed" when it was mounted: the badge lost its power while it was written to.
    pub unclosed: bool,
    /// How far a running check is; 0 otherwise.
    pub permille: u16,
    /// Things found damaged.
    pub findings: u32,
    /// The first one's code (hadris-fat's `Detail`, listed in docs/abi.md), 0 for none.
    pub first: u16,
}

/// STAT's answer. Wire: kind u8, size u64, mtime u64 (seconds since 1970, 0 when unknown).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub kind: FileKind,
    pub size: u64,
    pub mtime: u64,
}

/// One READDIR entry. Wire: name (str), kind u8, size u64, truncated bool.
///
/// A name longer than NAME_MAX (FAT long names reach 765 UTF-8 bytes) is cut at a character boundary (`fit_name`)
/// and marked `truncated`, and READDIR still advances: an entry is never skipped silently and never repeats. An app
/// cannot open a truncated name; it shows it as is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntry<'a> {
    pub name: &'a str,
    pub kind: FileKind,
    pub size: u64,
    pub truncated: bool,
}

/// `name` cut to at most NAME_MAX bytes at a UTF-8 boundary, and whether it was cut.
pub fn fit_name(name: &str) -> (&str, bool) {
    if name.len() <= NAME_MAX {
        return (name, false);
    }
    let mut end = NAME_MAX;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    (&name[..end], true)
}

/// STATFS's answer. Wire: block_size u32, blocks u64, free u64 (in blocks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FsStat {
    pub block_size: u32,
    pub blocks: u64,
    pub free: u64,
}

/// CARD's answer. Wire: present, mounted, read_only (bool each), capacity u64 (bytes, 0 when absent).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Card {
    pub present: bool,
    pub mounted: bool,
    pub read_only: bool,
    pub capacity: u64,
}

/// Requests. Wire per op, after the header: the fields in the order shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Open {
        path: &'a str,
        flags: u32,
    },
    Close {
        file: u32,
    },
    /// Up to `len` (<= IO_MAX) bytes from the file position.
    Read {
        file: u32,
        len: u16,
    },
    Write {
        file: u32,
        data: &'a [u8],
    },
    Seek {
        file: u32,
        whence: Whence,
        offset: i64,
    },
    Stat {
        path: &'a str,
    },
    /// The next entry of a directory opened with `open::DIR`.
    ReadDir {
        dir: u32,
    },
    MkDir {
        path: &'a str,
    },
    Rename {
        from: &'a str,
        to: &'a str,
    },
    Remove {
        path: &'a str,
    },
    StatFs {
        path: &'a str,
    },
    Card,
    /// Make every write so far durable (needs a write-capable connection).
    Sync,
    /// Destroy the volume that is `expect` and lay the card out afresh.
    Provision {
        expect: Volume,
        /// The card they looked at (GENERATION): another one is left alone.
        generation: u32,
    },
    /// Which card is in (#836).
    Generation,
    /// `deep` reads every file through.
    Check {
        deep: bool,
    },
    Inspect {
        act: Inspect,
    },
}

impl<'a> Request<'a> {
    #[inline(always)]
    fn op_of(&self) -> u16 {
        match self {
            Request::Open { .. } => op::OPEN,
            Request::Close { .. } => op::CLOSE,
            Request::Read { .. } => op::READ,
            Request::Write { .. } => op::WRITE,
            Request::Seek { .. } => op::SEEK,
            Request::Stat { .. } => op::STAT,
            Request::ReadDir { .. } => op::READDIR,
            Request::MkDir { .. } => op::MKDIR,
            Request::Rename { .. } => op::RENAME,
            Request::Remove { .. } => op::REMOVE,
            Request::StatFs { .. } => op::STATFS,
            Request::Card => op::CARD,
            Request::Sync => op::SYNC,
            Request::Provision { .. } => op::PROVISION,
            Request::Generation => op::GENERATION,
            Request::Check { .. } => op::CHECK,
            Request::Inspect { .. } => op::INSPECT,
        }
    }
    #[inline(always)]
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Open { path, flags } => {
                w.str(path, PATH_MAX)?;
                w.flags(flags, open::ALL)
            }
            Request::Close { file } | Request::ReadDir { dir: file } => w.u32(file),
            Request::Read { file, len } => {
                if len as usize > IO_MAX {
                    return Err(WireError::TooLong);
                }
                w.u32(file)?;
                w.u16(len)
            }
            Request::Write { file, data } => {
                w.u32(file)?;
                w.bytes(data, IO_MAX)
            }
            Request::Seek { file, whence, offset } => {
                w.u32(file)?;
                whence.put(w)?;
                w.i64(offset)
            }
            Request::Stat { path } | Request::MkDir { path } | Request::Remove { path } | Request::StatFs { path } => {
                w.str(path, PATH_MAX)
            }
            Request::Rename { from, to } => {
                w.str(from, PATH_MAX)?;
                w.str(to, PATH_MAX)
            }
            Request::Card | Request::Sync => Ok(()),
            Request::Provision { expect, generation } => {
                expect.put(w)?;
                w.u32(generation)
            }
            Request::Generation => Ok(()),
            Request::Check { deep } => w.bool(deep),
            Request::Inspect { act } => act.put(w),
        }
    }
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::OPEN => Request::Open { path: r.str(PATH_MAX)?, flags: r.flags(open::ALL)? },
            op::CLOSE => Request::Close { file: r.u32()? },
            op::READ => {
                let file = r.u32()?;
                let len = r.u16()?;
                if len as usize > IO_MAX {
                    return Err(WireError::TooLong);
                }
                Request::Read { file, len }
            }
            op::WRITE => Request::Write { file: r.u32()?, data: r.bytes(IO_MAX)? },
            op::SEEK => Request::Seek { file: r.u32()?, whence: Whence::get(r)?, offset: r.i64()? },
            op::STAT => Request::Stat { path: r.str(PATH_MAX)? },
            op::READDIR => Request::ReadDir { dir: r.u32()? },
            op::MKDIR => Request::MkDir { path: r.str(PATH_MAX)? },
            op::RENAME => Request::Rename { from: r.str(PATH_MAX)?, to: r.str(PATH_MAX)? },
            op::REMOVE => Request::Remove { path: r.str(PATH_MAX)? },
            op::STATFS => Request::StatFs { path: r.str(PATH_MAX)? },
            op::CARD => Request::Card,
            op::SYNC => Request::Sync,
            op::PROVISION => Request::Provision { expect: Volume::get(r)?, generation: r.u32()? },
            op::GENERATION => Request::Generation,
            op::CHECK => Request::Check { deep: r.bool()? },
            op::INSPECT => Request::Inspect { act: Inspect::get(r)? },
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Request<'a>, id::FS, VERSION_MIN, VERSION, Kind::Request);

/// Replies (success; a failure is an error reply with a status and no payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply<'a> {
    Opened {
        file: u32,
    },
    Closed,
    /// Fewer bytes than asked means end of file; none means at end of file.
    Data {
        data: &'a [u8],
    },
    Written {
        len: u16,
    },
    Sought {
        pos: u64,
    },
    Stat(Stat),
    /// None: the directory has no more entries.
    Entry(Option<DirEntry<'a>>),
    Made,
    Renamed,
    Removed,
    StatFs(FsStat),
    Card(Card),
    Synced,
    Provisioned,
    Checked(Checked),
    Generation {
        generation: u32,
    },
    Inspected(Inspection),
}

impl<'a> Reply<'a> {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Opened { .. } => op::OPEN,
            Reply::Closed => op::CLOSE,
            Reply::Data { .. } => op::READ,
            Reply::Written { .. } => op::WRITE,
            Reply::Sought { .. } => op::SEEK,
            Reply::Stat(_) => op::STAT,
            Reply::Entry(_) => op::READDIR,
            Reply::Made => op::MKDIR,
            Reply::Renamed => op::RENAME,
            Reply::Removed => op::REMOVE,
            Reply::StatFs(_) => op::STATFS,
            Reply::Card(_) => op::CARD,
            Reply::Synced => op::SYNC,
            Reply::Provisioned => op::PROVISION,
            Reply::Checked(_) => op::CHECK,
            Reply::Generation { .. } => op::GENERATION,
            Reply::Inspected(_) => op::INSPECT,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Opened { file } => w.u32(file),
            Reply::Closed | Reply::Made | Reply::Renamed | Reply::Removed | Reply::Synced | Reply::Provisioned => {
                Ok(())
            }
            Reply::Generation { generation } => w.u32(generation),
            Reply::Checked(c) => {
                c.state.put(w)?;
                w.u32(c.dirs)?;
                w.u32(c.files)?;
                w.u64(c.bytes)?;
                w.u32(c.errors)
            }
            Reply::Inspected(i) => {
                i.state.put(w)?;
                w.bool(i.unclosed)?;
                w.u16(i.permille)?;
                w.u32(i.findings)?;
                w.u16(i.first)
            }
            Reply::Data { data } => w.bytes(data, IO_MAX),
            Reply::Written { len } => {
                if len as usize > IO_MAX {
                    return Err(WireError::TooLong);
                }
                w.u16(len)
            }
            Reply::Sought { pos } => w.u64(pos),
            Reply::Stat(s) => {
                s.kind.put(w)?;
                w.u64(s.size)?;
                w.u64(s.mtime)
            }
            Reply::Entry(None) => w.bool(false),
            Reply::Entry(Some(e)) => {
                w.bool(true)?;
                w.str(e.name, NAME_MAX)?;
                e.kind.put(w)?;
                w.u64(e.size)?;
                w.bool(e.truncated)
            }
            Reply::StatFs(s) => {
                w.u32(s.block_size)?;
                w.u64(s.blocks)?;
                w.u64(s.free)
            }
            Reply::Card(c) => {
                w.bool(c.present)?;
                w.bool(c.mounted)?;
                w.bool(c.read_only)?;
                w.u64(c.capacity)
            }
        }
    }
    #[inline(always)]
    fn get_body(op: u16, r: &mut Reader<'a>) -> WireResult<Self> {
        Ok(match op {
            op::OPEN => Reply::Opened { file: r.u32()? },
            op::CLOSE => Reply::Closed,
            op::READ => Reply::Data { data: r.bytes(IO_MAX)? },
            op::WRITE => {
                let len = r.u16()?;
                if len as usize > IO_MAX {
                    return Err(WireError::TooLong);
                }
                Reply::Written { len }
            }
            op::SEEK => Reply::Sought { pos: r.u64()? },
            op::STAT => Reply::Stat(Stat { kind: FileKind::get(r)?, size: r.u64()?, mtime: r.u64()? }),
            op::READDIR => Reply::Entry(match r.bool()? {
                false => None,
                true => Some(DirEntry {
                    name: r.str(NAME_MAX)?,
                    kind: FileKind::get(r)?,
                    size: r.u64()?,
                    truncated: r.bool()?,
                }),
            }),
            op::MKDIR => Reply::Made,
            op::RENAME => Reply::Renamed,
            op::REMOVE => Reply::Removed,
            op::SYNC => Reply::Synced,
            op::PROVISION => Reply::Provisioned,
            op::GENERATION => Reply::Generation { generation: r.u32()? },
            op::CHECK => Reply::Checked(Checked {
                state: Volume::get(r)?,
                dirs: r.u32()?,
                files: r.u32()?,
                bytes: r.u64()?,
                errors: r.u32()?,
            }),
            op::INSPECT => Reply::Inspected(Inspection {
                state: InspectState::get(r)?,
                unclosed: r.bool()?,
                permille: r.u16()?,
                findings: r.u32()?,
                first: r.u16()?,
            }),
            op::STATFS => Reply::StatFs(FsStat { block_size: r.u32()?, blocks: r.u64()?, free: r.u64()? }),
            op::CARD => {
                Reply::Card(Card { present: r.bool()?, mounted: r.bool()?, read_only: r.bool()?, capacity: r.u64()? })
            }
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply<'a>, id::FS, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::{decode, encode, encode_error, Header, MSG_MAX};
    use crate::testkit::check_payload;
    use crate::{err, wire::WireError};

    const LONG: &str = "/sd/apps/a-rather-long-directory-name/with-another-level/and-a-file-name-that-fills-the-limit-xxxxxxxxxxxxxxxxxxxxxx";

    fn requests() -> [Request<'static>; 18] {
        [
            Request::Sync,
            Request::Provision { expect: Volume::Foreign, generation: 3 },
            Request::Generation,
            Request::Check { deep: true },
            Request::Inspect { act: Inspect::Start },
            Request::Open { path: "/sd/notes.txt", flags: open::READ | open::WRITE | open::CREATE },
            Request::Close { file: 3 },
            Request::Read { file: 3, len: IO_MAX as u16 },
            Request::Write { file: 3, data: &[0xAB; IO_MAX] },
            Request::Seek { file: 3, whence: Whence::End, offset: -12 },
            Request::Stat { path: "/sd" },
            Request::ReadDir { dir: 4 },
            Request::MkDir { path: "/sd/new" },
            Request::Rename { from: LONG, to: LONG },
            Request::Remove { path: "/sd/ünïcode" },
            Request::StatFs { path: "/sd" },
            Request::Card,
            Request::Open { path: "", flags: 0 },
        ]
    }

    fn replies() -> [Reply<'static>; 18] {
        [
            Reply::Provisioned,
            Reply::Generation { generation: 3 },
            Reply::Checked(Checked { state: Volume::Ok, dirs: 3, files: 1, bytes: 9, errors: 0 }),
            Reply::Inspected(Inspection {
                state: InspectState::Found,
                unclosed: true,
                permille: 0,
                findings: 3,
                first: 12,
            }),
            Reply::Opened { file: 7 },
            Reply::Closed,
            Reply::Data { data: b"hello" },
            Reply::Written { len: 5 },
            Reply::Sought { pos: u64::MAX },
            Reply::Stat(Stat { kind: FileKind::Dir, size: 0, mtime: 1_765_000_000 }),
            Reply::Entry(Some(DirEntry { name: "doom.wad", kind: FileKind::File, size: 4_196_020, truncated: false })),
            Reply::Entry(None),
            Reply::Made,
            Reply::Renamed,
            Reply::Removed,
            Reply::Synced,
            Reply::StatFs(FsStat { block_size: 32768, blocks: 1_000_000, free: 12 }),
            Reply::Card(Card { present: true, mounted: false, read_only: true, capacity: 64 << 30 }),
        ]
    }

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(Request, &requests());
        assert!(
            (op::OPEN..=op::CHECK).chain([op::INSPECT, op::GENERATION]).all(|o| ops[o as usize]),
            "every op has a sample"
        );
    }

    #[test]
    fn fuzz_replies() {
        let ops = check_payload!(Reply, &replies());
        assert!(
            (op::OPEN..=op::CHECK).chain([op::INSPECT, op::GENERATION]).all(|o| ops[o as usize]),
            "every op has a sample"
        );
    }

    #[test]
    fn long_names_are_cut_and_marked() {
        let long = "ö".repeat(60); // 120 bytes, two per character
        let (name, cut) = fit_name(&long);
        assert!(cut && name.len() == NAME_MAX && name.chars().all(|c| c == 'ö'));
        let odd = ["x", &long].concat(); // the limit falls inside a character
        let (name, cut) = fit_name(&odd);
        assert!(cut && name.len() == NAME_MAX - 1);
        assert_eq!(fit_name("short"), ("short", false));
        let mut buf = [0u8; MSG_MAX];
        let e = DirEntry { name, kind: FileKind::File, size: 1, truncated: cut };
        assert!(encode(&Reply::Entry(Some(e)), 1, &mut buf).is_ok());
    }

    #[test]
    fn rename_of_two_longest_paths_fits() {
        assert_eq!(LONG.len(), PATH_MAX);
        let mut buf = [0u8; MSG_MAX];
        assert!(encode(&Request::Rename { from: LONG, to: LONG }, 1, &mut buf).is_ok());
    }

    #[test]
    fn open_layout() {
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&Request::Open { path: "/a", flags: open::READ }, 0x0102_0304, &mut buf).unwrap();
        assert_eq!(&buf[..n], &[3, 0, 1, 1, 1, 0, 8, 0, 4, 3, 2, 1, 0, 0, 0, 0, 2, 0, b'/', b'a', 1, 0, 0, 0]);
    }

    /// Ops are added, never changed: what a client built before INSPECT sends and reads is byte for byte the same.
    #[test]
    fn inspect_is_added_beside_check() {
        let mut buf = [0u8; MSG_MAX];
        let c = Checked { state: Volume::Ok, dirs: 3, files: 1, bytes: 9, errors: 0 };
        let n = encode(&Reply::Checked(c), 1, &mut buf).unwrap();
        assert_eq!(&buf[..8], &[3, 0, 1, 2, 15, 0, 21, 0]);
        assert_eq!(&buf[16..n], &[4, 3, 0, 0, 0, 1, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let i = Inspection { state: InspectState::Running, unclosed: true, permille: 258, findings: 0, first: 0 };
        let n = encode(&Reply::Inspected(i), 1, &mut buf).unwrap();
        assert_eq!((buf[4], &buf[16..n]), (17, &[2, 1, 2, 1, 0, 0, 0, 0, 0, 0][..]));
        // the reserved op is still nobody's: ENOTSUP
        let n = encode(&Request::Inspect { act: Inspect::Status }, 1, &mut buf).unwrap();
        buf[4] = 16;
        assert_eq!(decode::<Request>(&buf[..n]).map(|_| ()), Err(WireError::UnknownOp));
    }

    #[test]
    fn rejects() {
        let mut buf = [0u8; MSG_MAX];
        let too_long = core::str::from_utf8(&[b'a'; PATH_MAX + 1]).unwrap();
        assert_eq!(encode(&Request::Stat { path: too_long }, 1, &mut buf), Err(WireError::TooLong));
        assert_eq!(encode(&Request::Read { file: 1, len: IO_MAX as u16 + 1 }, 1, &mut buf), Err(WireError::TooLong));
        assert_eq!(encode(&Request::Open { path: "/a", flags: 1 << 6 }, 1, &mut buf), Err(WireError::BadValue));
        // a request decoded as a reply, and an unknown op
        let n = encode(&Request::Card, 1, &mut buf).unwrap();
        assert_eq!(decode::<Reply>(&buf[..n]).map(|_| ()), Err(WireError::Header));
        buf[4] = 99;
        assert_eq!(decode::<Request>(&buf[..n]).map(|_| ()), Err(WireError::UnknownOp));
        // another protocol version: ENOTSUP, not a malformed message
        buf[4] = op::CARD as u8;
        buf[2] = 2;
        assert_eq!(decode::<Request>(&buf[..n]).map(|_| ()), Err(WireError::Version));
        assert_eq!(WireError::Version.errno(), err::ENOTSUP);
    }

    #[test]
    fn error_reply() {
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&Request::Stat { path: "/nope" }, 42, &mut buf).unwrap();
        let req = Header::peek(&buf[..n]).unwrap();
        let mut out = [0u8; MSG_MAX];
        let m = encode_error(&req, err::ENOENT, &mut out).unwrap();
        let (h, body) = decode::<Reply>(&out[..m]).unwrap();
        assert_eq!((h.txn, h.op, body), (42, op::STAT, Err(err::ENOENT as i32)));
        assert_eq!(encode_error(&req, 0, &mut out), Err(WireError::BadValue));
    }
}
