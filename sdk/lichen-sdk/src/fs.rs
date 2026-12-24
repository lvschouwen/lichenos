//! The file system service (fs, service 3). A file is a `FileId` the server hands out; the server drops a client's open
//! files when its process ends (PEER_CLOSED), so a leaked id costs nothing past the app's life, but `close` is still the
//! polite way. Data moves at most `IO_MAX` bytes per call; `read_to_end` and `write_all` loop.
//!
//! `save_atomic` is the way an app keeps a file that must not be lost half written (a high score, a save game): the old
//! file stays whole until a complete new one has been synced and renamed over it. `space` tells how much the card has
//! left, so a full card is a clean `NOSPC` before anything is touched.
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::fs::{Reply, Request};
use crate::abi::svc::id;
use crate::client::Client;

use crate::os::{Error, Os, Result, Sys};

use crate::abi::svc::fs::{fit_name, DirEntry};
pub use crate::abi::svc::fs::{
    open, Card, FileKind, FsStat, Inspect, InspectState, Inspection, Stat, Volume, Whence, CARD_MIN_BYTES, IO_MAX,
    NAME_MAX, PATH_MAX,
};

/// How long `provision` waits: a format takes 35 to 40 s on a 30 GB card, more on a larger one.
pub const PROVISION_TIMEOUT_US: u32 = 1_800_000_000;

/// An open file or directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId(pub u32);

/// A directory entry, owned (the reply buffer is gone by the time the caller looks).
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    name: [u8; NAME_MAX],
    len: u8,
    pub kind: FileKind,
    pub size: u64,
    /// The name was longer than `NAME_MAX` and is cut.
    pub truncated: bool,
}

impl Entry {
    /// Copies a reply's entry; a name over `NAME_MAX` is cut at a character boundary and flagged.
    fn from_reply(e: &DirEntry<'_>) -> Self {
        let (name, cut) = fit_name(e.name);
        let mut buf = [0; NAME_MAX];
        buf[..name.len()].copy_from_slice(name.as_bytes());
        Entry { name: buf, len: name.len() as u8, kind: e.kind, size: e.size, truncated: e.truncated || cut }
    }
    pub fn name(&self) -> &str {
        // the server sends UTF-8 (the decoder checked it) and `from_reply` copies it whole
        core::str::from_utf8(&self.name[..self.len as usize]).unwrap_or("")
    }
}

/// What a volume has left, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Space {
    pub block_size: u32,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// `<path>.tmp` into `buf`.
fn temp_path<'a>(path: &str, buf: &'a mut [u8; PATH_MAX]) -> Result<&'a str> {
    const SUFFIX: &[u8] = b".tmp";
    let n = path.len();
    if path.is_empty() || n + SUFFIX.len() > PATH_MAX {
        return Err(Error::NAMETOOLONG);
    }
    buf[..n].copy_from_slice(path.as_bytes());
    buf[n..n + SUFFIX.len()].copy_from_slice(SUFFIX);
    core::str::from_utf8(&buf[..n + SUFFIX.len()]).map_err(|_| Error::INVAL)
}

macro_rules! expect {
    ($rep:expr, $pat:pat => $v:expr) => {
        match $rep {
            $pat => Ok($v),
            _ => Err(Error::PROTO),
        }
    };
}

#[derive(Debug)]
pub struct Fs<O: Os = Sys> {
    c: Client<O>,
}

impl<O: Os> Fs<O> {
    pub fn connect(os: O) -> Result<Self> {
        Ok(Fs { c: Client::connect(os, id::FS, None)? })
    }
    #[inline(always)] // as `Client::call_timeout`
    fn call<'b>(&mut self, req: &Request<'_>, buf: &'b mut [u8; MSG_MAX]) -> Result<Reply<'b>> {
        self.c.call_plain::<_, Reply>(req, buf)
    }
    /// Opens `path` with `open::*` flags (`open::DIR` for a directory to list).
    pub fn open(&mut self, path: &str, flags: u32) -> Result<FileId> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Open { path, flags }, &mut b)?, Reply::Opened { file } => FileId(file))
    }
    pub fn close(&mut self, f: FileId) -> Result<()> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Close { file: f.0 }, &mut b)?, Reply::Closed => ())
    }
    /// One read of at most `IO_MAX` bytes; 0 at end of file.
    pub fn read(&mut self, f: FileId, out: &mut [u8]) -> Result<usize> {
        let mut b = [0; MSG_MAX];
        let len = out.len().min(IO_MAX) as u16;
        let rep = self.call(&Request::Read { file: f.0, len }, &mut b)?;
        let Reply::Data { data } = rep else { return Err(Error::PROTO) };
        if data.len() > len as usize {
            return Err(Error::PROTO); // more than was asked, whatever room the caller has
        }
        out[..data.len()].copy_from_slice(data);
        Ok(data.len())
    }
    /// Reads until `out` is full or the file ends; returns the bytes read.
    pub fn read_to_end(&mut self, f: FileId, out: &mut [u8]) -> Result<usize> {
        let mut done = 0;
        while done < out.len() {
            match self.read(f, &mut out[done..])? {
                0 => break,
                n => done += n,
            }
        }
        Ok(done)
    }
    /// One write of at most `IO_MAX` bytes; returns how many the server took.
    pub fn write(&mut self, f: FileId, data: &[u8]) -> Result<usize> {
        let mut b = [0; MSG_MAX];
        let data = &data[..data.len().min(IO_MAX)];
        let Reply::Written { len } = self.call(&Request::Write { file: f.0, data }, &mut b)? else {
            return Err(Error::PROTO);
        };
        // a server cannot have taken more than it was sent
        if len as usize > data.len() {
            return Err(Error::PROTO);
        }
        Ok(len as usize)
    }
    pub fn write_all(&mut self, f: FileId, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            match self.write(f, data)? {
                0 => return Err(Error(crate::abi::err::EIO)),
                n => data = &data[n..],
            }
        }
        Ok(())
    }
    pub fn seek(&mut self, f: FileId, whence: Whence, offset: i64) -> Result<u64> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Seek { file: f.0, whence, offset }, &mut b)?, Reply::Sought { pos } => pos)
    }
    pub fn stat(&mut self, path: &str) -> Result<Stat> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Stat { path }, &mut b)?, Reply::Stat(s) => s)
    }
    /// The next entry of directory `d` (opened with `open::DIR`); None when there are no more.
    pub fn read_dir(&mut self, d: FileId) -> Result<Option<Entry>> {
        let mut b = [0; MSG_MAX];
        let Reply::Entry(e) = self.call(&Request::ReadDir { dir: d.0 }, &mut b)? else { return Err(Error::PROTO) };
        Ok(e.as_ref().map(Entry::from_reply))
    }
    pub fn mkdir(&mut self, path: &str) -> Result<()> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::MkDir { path }, &mut b)?, Reply::Made => ())
    }
    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Rename { from, to }, &mut b)?, Reply::Renamed => ())
    }
    pub fn remove(&mut self, path: &str) -> Result<()> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Remove { path }, &mut b)?, Reply::Removed => ())
    }
    pub fn statfs(&mut self, path: &str) -> Result<FsStat> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::StatFs { path }, &mut b)?, Reply::StatFs(s) => s)
    }
    /// Makes what this connection has written durable on the card: its open files, and everything it has closed, renamed or
    /// removed. What others have open is not touched. Needs a write-capable connection.
    pub fn sync(&mut self) -> Result<()> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Sync, &mut b)?, Reply::Synced => ())
    }
    pub fn card(&mut self) -> Result<Card> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Card, &mut b)?, Reply::Card(c) => c)
    }
    /// The structural check of the card's FAT volume (`cap::FILES`, system apps only). `Start` is answered at once; ask
    /// `Status` a few times a second until the state is no longer `Running`. Until then everything else on the card is
    /// EBUSY, and afterwards every file id is void. The check stops when this connection ends.
    pub fn inspect(&mut self, act: Inspect) -> Result<Inspection> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Inspect { act }, &mut b)?, Reply::Inspected(i) => i)
    }
    /// What is on the card, without reading its files through (`cap::CARD_FORMAT`, system apps only).
    pub fn volume(&mut self) -> Result<Volume> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Check { deep: false }, &mut b)?, Reply::Checked(c) => c.state)
    }
    /// Which card is in: the number changes each time a card comes up (`cap::CARD_FORMAT`, system apps only).
    pub fn card_generation(&mut self) -> Result<u32> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Generation, &mut b)?, Reply::Generation { generation } => generation)
    }
    /// **Erases the card** and lays it out afresh (`cap::CARD_FORMAT`, system apps only): ask the person first, naming
    /// the loss. `expect` and `generation` are what they were shown; a card that is something else or another one by
    /// now, or one that something else uses, is `BUSY` and untouched. It
    /// returns when the card is ready, or `TIMEDOUT` with the card's state unknown.
    pub fn provision(&mut self, expect: Volume, generation: u32) -> Result<()> {
        let mut b = [0; MSG_MAX];
        let rep = self.c.call_plain_timeout::<_, Reply>(
            &Request::Provision { expect, generation },
            &mut b,
            PROVISION_TIMEOUT_US,
        )?;
        expect!(rep, Reply::Provisioned => ())
    }
    /// Reads a whole small file into `out`; returns its length. Fails with E2BIG when it does not fit.
    pub fn read_file(&mut self, path: &str, out: &mut [u8]) -> Result<usize> {
        let f = self.open(path, open::READ)?;
        let r = self.read_to_end(f, out).and_then(|n| {
            // one more byte tells a file that fills `out` exactly from one that is longer
            let mut probe = [0u8; 1];
            if n == out.len() && self.read(f, &mut probe)? != 0 {
                return Err(Error::TOO_BIG);
            }
            Ok(n)
        });
        let _ = self.close(f);
        r
    }
    /// What the volume holding `path` has left (`FsStat` in bytes). `AGAIN`: not known for certain now, ask again later.
    pub fn space(&mut self, path: &str) -> Result<Space> {
        let s = self.statfs(path)?;
        let bs = u64::from(s.block_size);
        Ok(Space {
            block_size: s.block_size,
            free_bytes: s.free.saturating_mul(bs),
            total_bytes: s.blocks.saturating_mul(bs),
        })
    }

    /// Saves `data` as `path` so that a power cut or a full card leaves either the old file or the new one, never a
    /// mix: the new bytes go to `<path>.tmp`, are made durable (`sync`), and only then replace `path` (a rename over it;
    /// where the volume refuses that, the old file is removed first and `recover_atomic` finishes a cut in that gap).
    /// A card with less room than the data needs (plus one block of slack for the directory) answers `NOSPC` before
    /// anything is written. A stale `.tmp` of an earlier cut is replaced.
    pub fn save_atomic(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let mut tmp = [0u8; PATH_MAX];
        let tmp = temp_path(path, &mut tmp)?;
        // EAGAIN: the service has no certain number (not counted yet, or little is left and it has changed since; it counts
        // when idle): proceed, the write itself still fails cleanly with NOSPC on a full volume and the old file stays
        match self.space(path) {
            Ok(room) => {
                if room.free_bytes < (data.len() as u64).saturating_add(u64::from(room.block_size)) {
                    return Err(Error::NOSPC);
                }
            }
            Err(Error::AGAIN) => {}
            Err(e) => return Err(e),
        }
        self.write_file(tmp, data).inspect_err(|_| {
            let _ = self.remove(tmp); // a half-written temp is no use to anyone
        })?;
        self.sync()?;
        match self.rename(tmp, path) {
            Ok(()) => {}
            Err(_) => {
                // no replacing rename on this volume: the gap between these two is what `recover_atomic` closes
                match self.remove(path) {
                    Ok(()) | Err(Error::NOENT) => {}
                    Err(e) => return Err(e),
                }
                self.rename(tmp, path)?;
            }
        }
        self.sync()
    }

    /// At an app's start, for a file it saves with `save_atomic`: when `path` is missing but a complete `<path>.tmp`
    /// is there (a cut between the remove and the rename), the temp becomes the file. Whether it did.
    pub fn recover_atomic(&mut self, path: &str) -> Result<bool> {
        let mut tmp = [0u8; PATH_MAX];
        let tmp = temp_path(path, &mut tmp)?;
        match (self.stat(path), self.stat(tmp)) {
            (Err(Error::NOENT), Ok(t)) if t.kind == FileKind::File => {
                self.rename(tmp, path)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Creates or truncates `path` and writes `data`.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let f = self.open(path, open::WRITE | open::CREATE | open::TRUNC)?;
        let r = self.write_all(f, data);
        let c = self.close(f);
        r.and(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::abi::svc::fs::DirEntry;
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;
    use core::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::string::{String, ToString};
    use std::vec::Vec;

    /// An in-memory file server: files by path, open handles with a position.
    fn server(os: &MockOs, files: Rc<RefCell<BTreeMap<String, Vec<u8>>>>) {
        let mut open_files: Vec<(String, usize)> = Vec::new();
        os.serve(id::FS, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            let mut fs = files.borrow_mut();
            match req.unwrap() {
                Request::Open { flags, .. } if flags & open::DIR != 0 => {
                    open_files.push((String::new(), 0));
                    reply(&h, &Reply::Opened { file: open_files.len() as u32 }, None)
                }
                Request::Open { path, flags } => {
                    if !fs.contains_key(path) {
                        if flags & open::CREATE == 0 {
                            return error(&h, crate::abi::err::ENOENT);
                        }
                        fs.insert(path.to_string(), Vec::new());
                    }
                    if flags & open::TRUNC != 0 {
                        fs.get_mut(path).unwrap().clear();
                    }
                    open_files.push((path.to_string(), 0));
                    reply(&h, &Reply::Opened { file: open_files.len() as u32 }, None)
                }
                Request::Read { file, len } => {
                    let (p, pos) = &mut open_files[file as usize - 1];
                    let data = &fs[p.as_str()];
                    let end = (*pos + len as usize).min(data.len());
                    let chunk = &data[*pos..end];
                    *pos = end;
                    reply(&h, &Reply::Data { data: chunk }, None)
                }
                Request::Write { file, data } => {
                    let (p, _) = &open_files[file as usize - 1];
                    fs.get_mut(p.as_str()).unwrap().extend_from_slice(data);
                    reply(&h, &Reply::Written { len: data.len() as u16 }, None)
                }
                Request::Close { .. } => reply(&h, &Reply::Closed, None),
                Request::ReadDir { dir } => {
                    let (_, pos) = &mut open_files[dir as usize - 1];
                    let e = fs.iter().nth(*pos).map(|(n, d)| DirEntry {
                        name: n.as_str(),
                        kind: FileKind::File,
                        size: d.len() as u64,
                        truncated: false,
                    });
                    *pos += 1;
                    reply(&h, &Reply::Entry(e), None)
                }
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
    }

    #[test]
    fn a_check_is_started_followed_and_a_refusal_is_its_error() {
        let os = MockOs::new();
        let mut asked = 0;
        os.serve(id::FS, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            let Request::Inspect { act } = req.unwrap() else { return error(&h, crate::abi::err::ENOSYS) };
            asked += 1;
            let (state, permille) = match (act, asked) {
                (Inspect::Start, 1) => (InspectState::Running, 0),
                (Inspect::Status, 2) => (InspectState::Running, 400),
                (Inspect::Status, 3) => (InspectState::Clean, 0),
                _ => return error(&h, crate::abi::err::EBUSY),
            };
            reply(
                &h,
                &Reply::Inspected(Inspection { state, unclosed: asked < 3, permille, findings: 0, first: 0 }),
                None,
            )
        });
        let mut fs = Fs::connect(&os).unwrap();
        assert_eq!(fs.inspect(Inspect::Start).unwrap().state, InspectState::Running);
        assert_eq!(fs.inspect(Inspect::Status).unwrap().permille, 400);
        let end = fs.inspect(Inspect::Status).unwrap();
        assert_eq!((end.state, end.unclosed), (InspectState::Clean, false));
        assert_eq!(fs.inspect(Inspect::Start), Err(Error::BUSY));
    }

    #[test]
    fn preparing_a_card_names_what_was_seen_and_waits_long_enough() {
        let os = MockOs::new();
        os.serve(id::FS, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Check { deep: false } => {
                    let c =
                        crate::abi::svc::fs::Checked { state: Volume::Foreign, dirs: 0, files: 0, bytes: 0, errors: 0 };
                    reply(&h, &Reply::Checked(c), None)
                }
                Request::Provision { expect: Volume::Foreign, generation: 3 } => reply(&h, &Reply::Provisioned, None),
                _ => error(&h, crate::abi::err::EBUSY),
            }
        });
        let mut fs = Fs::connect(&os).unwrap();
        assert_eq!(fs.volume(), Ok(Volume::Foreign));
        assert_eq!(fs.provision(Volume::Foreign, 3), Ok(()));
        assert_eq!(os.last_timeout(), Some(PROVISION_TIMEOUT_US));
        assert_eq!(fs.provision(Volume::Blank, 3), Err(Error::BUSY));
    }

    #[test]
    fn write_then_read_a_file_across_chunks() {
        let os = MockOs::new();
        let files = Rc::new(RefCell::new(BTreeMap::new()));
        server(&os, files.clone());
        let mut fs = Fs::connect(&os).unwrap();
        let data: Vec<u8> = (0..600u32).map(|i| i as u8).collect(); // three chunks of IO_MAX
        fs.write_file("/sd/a.bin", &data).unwrap();
        assert_eq!(files.borrow()["/sd/a.bin"], data);
        let mut out = [0u8; 1024];
        let n = fs.read_file("/sd/a.bin", &mut out).unwrap();
        assert_eq!(&out[..n], &data[..]);
        // too small a buffer is E2BIG, not a silent cut
        let mut small = [0u8; 100];
        assert_eq!(fs.read_file("/sd/a.bin", &mut small), Err(Error::TOO_BIG));
        let mut exact = [0u8; 600];
        assert_eq!(fs.read_file("/sd/a.bin", &mut exact), Ok(600));
        assert_eq!(fs.open("/sd/none", open::READ), Err(Error::NOENT));
    }

    #[test]
    fn a_lying_server_cannot_panic_or_overfill_the_app() {
        let os = MockOs::new();
        os.serve(id::FS, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Write { .. } => reply(&h, &Reply::Written { len: 200 }, None), // for a 10-byte write
                Request::Read { .. } => reply(&h, &Reply::Data { data: &[7; 224] }, None), // for a 100-byte read
                Request::Open { .. } => reply(&h, &Reply::Opened { file: 1 }, None),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut fs = Fs::connect(&os).unwrap();
        let f = fs.open("/x", open::READ).unwrap();
        assert_eq!(fs.write(f, &[1; 10]), Err(Error::PROTO));
        assert_eq!(fs.write_all(f, &[1; 10]), Err(Error::PROTO), "an error, not a slice panic");
        // longer than asked, though it would fit the caller's buffer
        let mut big = [0u8; 500];
        assert_eq!(fs.read(f, &mut big[..100]), Err(Error::PROTO));
        assert_eq!(fs.read(f, &mut big), Ok(224), "exactly what was asked is fine");
    }

    #[test]
    fn long_names_are_cut_at_a_character_boundary_and_flagged() {
        let long = "\u{e9}".repeat(60); // 120 bytes of two-byte characters
        let (cut, truncated) = fit_name(&long);
        assert_eq!((cut.len(), truncated), (100, true));
        let fifty = "\u{e9}".repeat(50);
        let entry = DirEntry { name: &fifty, kind: FileKind::File, size: 1, truncated: false };
        let e = Entry::from_reply(&entry);
        assert_eq!((e.name().len(), e.truncated), (100, false));
        let odd = DirEntry { name: "a\u{e9}", ..entry };
        assert_eq!(Entry::from_reply(&odd).name(), "a\u{e9}");
    }

    #[test]
    fn directory_entries_are_owned_and_end_with_none() {
        let os = MockOs::new();
        let files = Rc::new(RefCell::new(BTreeMap::new()));
        files.borrow_mut().insert("a.txt".to_string(), std::vec![1, 2, 3]);
        server(&os, files);
        let mut fs = Fs::connect(&os).unwrap();
        let d = fs.open("/", open::DIR).unwrap();
        let e = fs.read_dir(d).unwrap().unwrap();
        assert_eq!((e.name(), e.size, e.kind), ("a.txt", 3, FileKind::File));
        assert!(fs.read_dir(d).unwrap().is_none());
    }

    /// A restartable one-file server: each life numbers its ids from 1 and knows nothing of the last one's.
    fn life(os: &MockOs) {
        let mut n = 0u32;
        os.serve(id::FS, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Open { .. } => {
                    n += 1;
                    reply(&h, &Reply::Opened { file: n }, None)
                }
                Request::Read { file, .. } if file <= n => reply(&h, &Reply::Data { data: b"ok" }, None),
                _ => error(&h, crate::abi::err::EBADF),
            }
        });
    }

    #[test]
    fn every_call_is_bounded_and_never_waits_for_ever() {
        let os = MockOs::new();
        life(&os);
        let mut fs = Fs::connect(&os).unwrap();
        fs.open("/sd/a", open::READ).unwrap();
        assert_eq!(os.last_timeout(), Some(crate::client::default_timeout_us(id::FS)));
        assert_ne!(os.last_timeout(), Some(crate::abi::calls::TIMEOUT_FOREVER));
    }

    #[test]
    fn a_dead_service_is_an_error_at_once_and_a_restarted_one_is_found_again() {
        let os = MockOs::new();
        life(&os);
        let mut fs = Fs::connect(&os).unwrap();
        let f = fs.open("/sd/a", open::READ).unwrap();
        let mut b = [0u8; 8];
        assert_eq!(fs.read(f, &mut b), Ok(2));
        let open_before = os.open_count();
        // the service ends: the call in flight answers EPIPE, and so does nothing else for ever
        os.fail_next_ipc(Error(crate::abi::err::EPIPE));
        assert_eq!(fs.read(f, &mut b), Err(Error(crate::abi::err::EPIPE)));
        assert!(os.open_count() < open_before, "the dead connection's handle is closed");
        os.unserve(id::FS);
        // down: every call is an error without a wait (the reconnect answers ENOENT), as often as it is asked
        for _ in 0..5 {
            assert_eq!(fs.open("/sd/a", open::READ), Err(Error::NOENT));
            assert_eq!(fs.stat("/sd/a").unwrap_err(), Error::NOENT);
        }
        // it comes back: the next call connects again and works; the old file id belongs to the old life
        life(&os);
        let g = fs.open("/sd/a", open::READ).unwrap();
        assert_eq!(fs.read(g, &mut b), Ok(2));
        assert_eq!(fs.read(FileId(7), &mut b), Err(Error::BADF), "an id of the old life is not valid");
        assert_eq!(os.open_count(), open_before, "one connection again, nothing leaked");
    }

    #[test]
    fn a_timeout_drops_the_connection_and_the_failed_call_is_not_repeated() {
        let os = MockOs::new();
        let calls = Rc::new(RefCell::new(0u32));
        let c2 = calls.clone();
        os.serve(id::FS, move |_, bytes| {
            let (h, _) = msg::decode::<Request>(bytes).unwrap();
            *c2.borrow_mut() += 1;
            reply(&h, &Reply::Written { len: 1 }, None)
        });
        let mut fs = Fs::connect(&os).unwrap();
        os.fail_next_ipc(Error::TIMEDOUT);
        assert_eq!(fs.write(FileId(1), b"x"), Err(Error::TIMEDOUT));
        assert_eq!(
            *calls.borrow(),
            0,
            "the server never saw the timed-out call, and it is not sent again behind the caller's back"
        );
        // the next call is a fresh connection
        assert_eq!(fs.write(FileId(1), b"x"), Ok(1));
        assert_eq!(*calls.borrow(), 1);
    }

    /// A file server with a volume that has `free` bytes in blocks of 512, optionally refusing a rename over an
    /// existing file, and a log of every mutating request in order.
    struct Vol {
        files: BTreeMap<String, Vec<u8>>,
        free: u64,
        no_replace: bool,
        log: Vec<String>,
    }

    fn vol_server(os: &MockOs, v: Rc<RefCell<Vol>>) {
        let mut open_files: Vec<String> = Vec::new();
        os.serve(id::FS, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            let mut v = v.borrow_mut();
            match req.unwrap() {
                Request::Open { path, flags } => {
                    if flags & open::CREATE != 0 && (flags & open::TRUNC != 0 || !v.files.contains_key(path)) {
                        v.files.insert(path.to_string(), Vec::new());
                        v.log.push(std::format!("create {path}"));
                    } else if !v.files.contains_key(path) {
                        return error(&h, crate::abi::err::ENOENT);
                    }
                    open_files.push(path.to_string());
                    reply(&h, &Reply::Opened { file: open_files.len() as u32 }, None)
                }
                Request::Write { file, data } => {
                    let p = open_files[file as usize - 1].clone();
                    v.files.get_mut(&p).unwrap().extend_from_slice(data);
                    v.log.push(std::format!("write {p} {}", data.len()));
                    reply(&h, &Reply::Written { len: data.len() as u16 }, None)
                }
                Request::Close { .. } => reply(&h, &Reply::Closed, None),
                Request::Sync => {
                    v.log.push("sync".into());
                    reply(&h, &Reply::Synced, None)
                }
                Request::Stat { path } => match v.files.get(path) {
                    Some(d) => {
                        reply(&h, &Reply::Stat(Stat { kind: FileKind::File, size: d.len() as u64, mtime: 0 }), None)
                    }
                    None => error(&h, crate::abi::err::ENOENT),
                },
                Request::StatFs { .. } => {
                    let free = v.free / 512;
                    reply(&h, &Reply::StatFs(FsStat { block_size: 512, blocks: 1000, free }), None)
                }
                Request::Remove { path } => {
                    v.log.push(std::format!("remove {path}"));
                    match v.files.remove(path) {
                        Some(_) => reply(&h, &Reply::Removed, None),
                        None => error(&h, crate::abi::err::ENOENT),
                    }
                }
                Request::Rename { from, to } => {
                    if v.no_replace && v.files.contains_key(to) {
                        return error(&h, crate::abi::err::EEXIST);
                    }
                    let Some(d) = v.files.remove(from) else { return error(&h, crate::abi::err::ENOENT) };
                    v.files.insert(to.to_string(), d);
                    v.log.push(std::format!("rename {from} {to}"));
                    reply(&h, &Reply::Renamed, None)
                }
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
    }

    fn vol(free: u64, no_replace: bool) -> Rc<RefCell<Vol>> {
        Rc::new(RefCell::new(Vol { files: BTreeMap::new(), free, no_replace, log: Vec::new() }))
    }

    #[test]
    fn save_atomic_writes_a_temp_syncs_then_renames_over_the_old_file() {
        let os = MockOs::new();
        let v = vol(1 << 20, false);
        v.borrow_mut().files.insert("/sd/hi.dat".into(), b"old".to_vec());
        vol_server(&os, v.clone());
        let mut fs = Fs::connect(&os).unwrap();
        fs.save_atomic("/sd/hi.dat", &[7u8; 500]).unwrap();
        let v = v.borrow();
        assert_eq!(v.files["/sd/hi.dat"], [7u8; 500]);
        assert!(!v.files.contains_key("/sd/hi.dat.tmp"));
        // the order is the guarantee: the new bytes are durable before they replace the old file
        let order: Vec<&str> = v.log.iter().map(String::as_str).collect();
        let sync_at = order.iter().position(|l| *l == "sync").unwrap();
        let rename_at = order.iter().position(|l| l.starts_with("rename")).unwrap();
        assert!(order[0] == "create /sd/hi.dat.tmp" && sync_at < rename_at, "{order:?}");
        assert!(
            !order[..rename_at].iter().any(|l| l.starts_with("remove /sd/hi.dat ")),
            "the old file stays until the rename"
        );
        assert_eq!(order.last(), Some(&"sync"));
    }

    #[test]
    fn a_volume_that_will_not_replace_gets_remove_then_rename_and_recovery_finishes_a_cut() {
        let os = MockOs::new();
        let v = vol(1 << 20, true);
        v.borrow_mut().files.insert("/sd/hi.dat".into(), b"old".to_vec());
        vol_server(&os, v.clone());
        let mut fs = Fs::connect(&os).unwrap();
        fs.save_atomic("/sd/hi.dat", b"new").unwrap();
        assert_eq!(v.borrow().files["/sd/hi.dat"], b"new");
        assert_eq!(v.borrow().files.len(), 1);
        // a cut between the remove and the rename: the file is gone, a whole temp is there
        {
            let mut v = v.borrow_mut();
            let d = v.files.remove("/sd/hi.dat").unwrap();
            v.files.insert("/sd/hi.dat.tmp".into(), d);
        }
        assert_eq!(fs.recover_atomic("/sd/hi.dat"), Ok(true));
        assert_eq!(v.borrow().files["/sd/hi.dat"], b"new");
        // nothing to recover when the file is there, or when neither is
        assert_eq!(fs.recover_atomic("/sd/hi.dat"), Ok(false));
        assert_eq!(fs.recover_atomic("/sd/none"), Ok(false));
    }

    #[test]
    fn a_full_card_is_nospc_before_anything_is_touched() {
        let os = MockOs::new();
        let v = vol(1000, false);
        v.borrow_mut().files.insert("/sd/hi.dat".into(), b"old".to_vec());
        vol_server(&os, v.clone());
        let mut fs = Fs::connect(&os).unwrap();
        assert_eq!(fs.space("/sd").unwrap(), Space { block_size: 512, free_bytes: 512, total_bytes: 512_000 });
        assert_eq!(fs.save_atomic("/sd/hi.dat", &[1u8; 600]), Err(Error::NOSPC));
        assert_eq!(v.borrow().files["/sd/hi.dat"], b"old", "the old file is whole");
        assert!(v.borrow().log.is_empty(), "no write at all");
    }

    /// #877: a service that has not counted its volume yet says EAGAIN; the save goes on to the write itself.
    #[test]
    fn an_uncounted_volume_does_not_stop_a_save() {
        let os = MockOs::new();
        os.serve(id::FS, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::StatFs { .. } => error(&h, crate::abi::err::EAGAIN),
                Request::Open { .. } => error(&h, crate::abi::err::EIO),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut fs = Fs::connect(&os).unwrap();
        assert_eq!(fs.space("/sd"), Err(Error::AGAIN));
        // the error is the write's own (the open), so the room check let it through
        assert_eq!(fs.save_atomic("/sd/hi.dat", b"new"), Err(Error(crate::abi::err::EIO)));
    }

    #[test]
    fn a_failed_write_removes_its_temp_and_a_long_path_is_refused() {
        let os = MockOs::new();
        os.serve(id::FS, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::StatFs { .. } => {
                    reply(&h, &Reply::StatFs(FsStat { block_size: 512, blocks: 9, free: 9 }), None)
                }
                Request::Open { .. } => reply(&h, &Reply::Opened { file: 1 }, None),
                Request::Write { .. } => error(&h, crate::abi::err::EIO),
                Request::Close { .. } => reply(&h, &Reply::Closed, None),
                Request::Remove { .. } => reply(&h, &Reply::Removed, None),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut fs = Fs::connect(&os).unwrap();
        assert_eq!(fs.save_atomic("/sd/x", b"data"), Err(Error(crate::abi::err::EIO)));
        let long = "/".to_string() + &"a".repeat(PATH_MAX);
        assert_eq!(fs.save_atomic(&long, b"x"), Err(Error::NAMETOOLONG));
        assert_eq!(fs.save_atomic("", b"x"), Err(Error::NAMETOOLONG));
    }
}
