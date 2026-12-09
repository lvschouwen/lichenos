//! The file system service (fs, service 3). A file is a `FileId` the server hands out; the server drops a client's open
//! files when its process ends (PEER_CLOSED), so a leaked id costs nothing past the app's life, but `close` is still the
//! polite way. Data moves at most `IO_MAX` bytes per call; `read_to_end` and `write_all` loop.
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::fs::{Reply, Request};
use crate::abi::svc::id;
use crate::client::Client;

/// The longest one fs call waits: a card transfer is bounded by the kernel at about 0.8 s, a request may need a few, and
/// the service answers in order (#630). Past it the call is `ETIMEDOUT`, the connection is dropped and the next call
/// connects again; open files are gone with it (`Client`). Unlike a generic client, which waits as long as its service
/// holds a call, fs never holds one.
pub const CALL_TIMEOUT_US: u32 = 8_000_000;
use crate::os::{Error, Os, Result, Sys};

use crate::abi::svc::fs::{fit_name, DirEntry};
pub use crate::abi::svc::fs::{open, Card, FileKind, FsStat, Stat, Whence, IO_MAX, NAME_MAX, PATH_MAX};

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
        let mut c = Client::connect(os, id::FS, None)?;
        c.set_timeout(CALL_TIMEOUT_US);
        Ok(Fs { c })
    }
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
    pub fn card(&mut self) -> Result<Card> {
        let mut b = [0; MSG_MAX];
        expect!(self.call(&Request::Card, &mut b)?, Reply::Card(c) => c)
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
        assert_eq!(os.last_timeout(), Some(CALL_TIMEOUT_US));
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
}
