extern crate std;

use super::*;
use lichen_abi::manifest::Origin;
use lichen_abi::msg::{encode, HEADER_LEN};
use lichen_fs::{BlockError, SECTOR};
use std::boxed::Box;
use std::cell::RefCell;
use std::rc::Rc;
use std::string::String;
use std::vec;
use std::vec::Vec;

/// The RAM disk behind every device handle, and what the test does to it.
struct Disk {
    data: Vec<u8>,
    /// Every write fails with this from now on.
    fail_writes: Option<BlockError>,
    /// Writes that failed with `Io` (the device's fault count).
    faults: u32,
}

#[derive(Clone)]
struct Dev(Rc<RefCell<Disk>>);
impl BlockDevice for Dev {
    fn sector_count(&self) -> u64 {
        (self.0.borrow().data.len() / SECTOR) as u64
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let d = self.0.borrow();
        let at = lba as usize * SECTOR;
        buf.copy_from_slice(d.data.get(at..at + buf.len()).ok_or(BlockError::OutOfRange)?);
        Ok(())
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        let mut d = self.0.borrow_mut();
        if let Some(e) = d.fail_writes {
            if e == BlockError::Io {
                d.faults += 1;
            }
            return Err(e);
        }
        let at = lba as usize * SECTOR;
        d.data.get_mut(at..at + buf.len()).ok_or(BlockError::OutOfRange)?.copy_from_slice(buf);
        Ok(())
    }
}

/// The medium: a card that is present or not, the attaches and re-probes it saw.
struct Ram {
    disk: Rc<RefCell<Disk>>,
    state: CardState,
    attaches: u32,
    failures: u32,
}
impl Medium<'static> for Ram {
    type Dev = Dev;
    fn card(&self) -> CardState {
        self.state
    }
    fn attach(&mut self) -> Option<(Dev, &'static mut MountToken)> {
        if !self.state.present {
            return None;
        }
        self.attaches += 1;
        Some((Dev(self.disk.clone()), Box::leak(Box::new(MountToken::new()))))
    }
    fn failed(&mut self) {
        self.failures += 1;
    }
    fn faults(&self) -> u32 {
        self.disk.borrow().faults
    }
}

const SECTORS: usize = 8192; // 4 MiB: FAT16

fn card(formatted: bool) -> Ram {
    let disk = Rc::new(RefCell::new(Disk { data: vec![0; SECTORS * SECTOR], fail_writes: None, faults: 0 }));
    if formatted {
        lichen_fs::format(Dev(disk.clone())).unwrap();
    }
    let state = CardState { present: true, sectors: SECTORS as u64, write_protected: false, generation: 1 };
    Ram { disk, state, attaches: 0, failures: 0 }
}

/// A policy from a table: pid -> scope.
struct Table(Vec<(u32, &'static str, Rights)>);
impl Policy for Table {
    fn scope(&self, c: &ConnInfo) -> Option<(&'static str, Rights)> {
        self.0.iter().find(|e| e.0 == c.pid).map(|e| (e.1, e.2))
    }
}

type Svc<P> = FsIpc<'static, Ram, P, 4>;

/// The kernel's policy with every pid a system process.
type Sys = ByOrigin<fn(u32) -> Option<Origin>>;
const SYSTEM: Sys = ByOrigin(|_| Some(Origin::System));

fn svc() -> Svc<Sys> {
    FsIpc::new(card(true), SYSTEM)
}

fn conn(pid: u32, n: u8) -> ConnInfo {
    ConnInfo { conn: n, client: 0, pid, badge: 0, caps: 0 }
}

/// One request; the reply decoded into an owned form the test can compare.
fn call<P: Policy>(s: &mut Svc<P>, c: &ConnInfo, r: Request) -> Result<Out, isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&r, 9, &mut buf).unwrap();
    match s.call(id::FS, c, &mut buf, n, Moved::NONE, false) {
        SvcOut::Reply { len, give } => {
            assert_eq!(give, Moved::NONE);
            let (h, p) = decode::<Reply>(&buf[..len as usize]).unwrap();
            assert_eq!(h.txn, 9);
            Ok(Out::of(p.unwrap()))
        }
        SvcOut::Fail(e) => Err(e),
        SvcOut::Hold => panic!("the fs service never holds a call"),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Out {
    Opened(u32),
    Data(Vec<u8>),
    Written(u16),
    Entry(Option<(String, bool)>),
    Stat(FileKind, u64),
    Card(Card),
    Pos(u64),
    Done,
}
impl Out {
    fn of(r: Reply) -> Out {
        match r {
            Reply::Opened { file } => Out::Opened(file),
            Reply::Data { data } => Out::Data(data.to_vec()),
            Reply::Written { len } => Out::Written(len),
            Reply::Entry(e) => Out::Entry(e.map(|e| (String::from(e.name), e.truncated))),
            Reply::Stat(s) => Out::Stat(s.kind, s.size),
            Reply::Card(c) => Out::Card(c),
            Reply::Sought { pos } => Out::Pos(pos),
            _ => Out::Done,
        }
    }
}

fn opened(o: Result<Out, isize>) -> u32 {
    match o {
        Ok(Out::Opened(f)) => f,
        other => panic!("not opened: {other:?}"),
    }
}

const RWC: u32 = open::WRITE | open::CREATE | open::TRUNC;

fn write_file<P: Policy>(s: &mut Svc<P>, c: &ConnInfo, path: &str, data: &[u8]) {
    let f = opened(call(s, c, Request::Open { path, flags: RWC }));
    assert_eq!(call(s, c, Request::Write { file: f, data }), Ok(Out::Written(data.len() as u16)));
    assert_eq!(call(s, c, Request::Close { file: f }), Ok(Out::Done));
}

#[test]
fn a_file_written_through_the_service_reads_back_lists_and_stats() {
    let mut s = svc();
    let a = conn(0x101, 0);
    assert_eq!(call(&mut s, &a, Request::MkDir { path: "/sd/notes" }), Ok(Out::Done));
    write_file(&mut s, &a, "/sd/notes/hello.txt", b"hello, card");
    let f = opened(call(&mut s, &a, Request::Open { path: "/sd/notes/hello.txt", flags: open::READ }));
    assert_eq!(call(&mut s, &a, Request::Read { file: f, len: 5 }), Ok(Out::Data(b"hello".to_vec())));
    assert_eq!(call(&mut s, &a, Request::Seek { file: f, whence: Whence::End, offset: -4 }), Ok(Out::Pos(7)));
    assert_eq!(call(&mut s, &a, Request::Read { file: f, len: 100 }), Ok(Out::Data(b"card".to_vec())));
    assert_eq!(call(&mut s, &a, Request::Read { file: f, len: 100 }), Ok(Out::Data(Vec::new())), "end of file");
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd/notes/hello.txt" }), Ok(Out::Stat(FileKind::File, 11)));
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd" }), Ok(Out::Stat(FileKind::Dir, 0)));
    let d = opened(call(&mut s, &a, Request::Open { path: "/sd/notes", flags: open::DIR }));
    assert_ne!(d & DIR_BIT, 0);
    assert_eq!(call(&mut s, &a, Request::ReadDir { dir: d }), Ok(Out::Entry(Some(("hello.txt".into(), false)))));
    assert_eq!(call(&mut s, &a, Request::ReadDir { dir: d }), Ok(Out::Entry(None)));
    assert_eq!(call(&mut s, &a, Request::ReadDir { dir: d }), Ok(Out::Entry(None)), "stays at the end");
    assert_eq!(call(&mut s, &a, Request::Close { file: d }), Ok(Out::Done));
    assert_eq!(
        call(&mut s, &a, Request::Rename { from: "/sd/notes/hello.txt", to: "/sd/notes/hi.txt" }),
        Ok(Out::Done)
    );
    assert_eq!(call(&mut s, &a, Request::Close { file: f }), Ok(Out::Done));
    assert_eq!(call(&mut s, &a, Request::Remove { path: "/sd/notes/hi.txt" }), Ok(Out::Done));
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd/notes/hi.txt" }), Err(err::ENOENT));
    assert_eq!(s.medium().attaches, 1, "mounted once, at the first request");
}

#[test]
fn a_connection_without_rights_is_refused_and_a_read_only_one_cannot_write() {
    let policy = Table(vec![(1, "/", Rights::READ_WRITE), (2, "/", Rights::READ), (3, "/apps/x", Rights::READ_WRITE)]);
    let mut s: Svc<Table> = FsIpc::new(card(true), policy);
    let (rw, ro, scoped, none) = (conn(1, 0), conn(2, 1), conn(3, 2), conn(4, 3));
    write_file(&mut s, &rw, "/sd/a.txt", b"x");
    assert_eq!(call(&mut s, &none, Request::Stat { path: "/sd/a.txt" }), Err(err::EACCES), "no scope: refused");
    assert_eq!(call(&mut s, &ro, Request::Open { path: "/sd/a.txt", flags: RWC }), Err(err::EACCES));
    assert_eq!(call(&mut s, &ro, Request::Remove { path: "/sd/a.txt" }), Err(err::EACCES));
    let f = opened(call(&mut s, &ro, Request::Open { path: "/sd/a.txt", flags: open::READ }));
    assert_eq!(call(&mut s, &ro, Request::Write { file: f, data: b"y" }), Err(err::EACCES));
    assert_eq!(call(&mut s, &scoped, Request::Stat { path: "/sd/a.txt" }), Err(err::EACCES), "outside its prefix");
    assert_eq!(call(&mut s, &scoped, Request::MkDir { path: "/sd/apps" }), Err(err::EACCES));
    assert_eq!(call(&mut s, &rw, Request::MkDir { path: "/sd/apps" }), Ok(Out::Done));
    assert_eq!(call(&mut s, &rw, Request::MkDir { path: "/sd/apps/x" }), Ok(Out::Done));
    write_file(&mut s, &scoped, "/sd/apps/x/state", b"mine");
    assert!(s.medium().disk.borrow().data.windows(4).any(|w| w == b"mine"), "it reached the disk");
}

#[test]
fn another_connection_cannot_use_a_file_or_directory_id() {
    let mut s = svc();
    let (a, b) = (conn(1, 0), conn(2, 1));
    write_file(&mut s, &a, "/sd/f", b"secret");
    let f = opened(call(&mut s, &a, Request::Open { path: "/sd/f", flags: open::READ }));
    let d = opened(call(&mut s, &a, Request::Open { path: "/sd", flags: open::DIR }));
    assert_eq!(call(&mut s, &b, Request::Read { file: f, len: 6 }), Err(err::EBADF));
    assert_eq!(call(&mut s, &b, Request::Close { file: f }), Err(err::EBADF));
    assert_eq!(call(&mut s, &b, Request::ReadDir { dir: d }), Err(err::EBADF));
    assert_eq!(call(&mut s, &b, Request::Close { file: d }), Err(err::EBADF));
    assert_eq!(call(&mut s, &a, Request::Read { file: 0xFFFF_FFFF >> 1, len: 1 }), Err(err::EBADF), "forged id");
    assert_eq!(call(&mut s, &a, Request::Read { file: f, len: 6 }), Ok(Out::Data(b"secret".to_vec())));
}

#[test]
fn a_closed_connection_gives_its_files_and_directories_back() {
    let mut s = svc();
    let (a, b) = (conn(1, 0), conn(2, 1));
    write_file(&mut s, &a, "/sd/f", b"1");
    for _ in 0..4 {
        opened(call(&mut s, &a, Request::Open { path: "/sd/f", flags: open::READ }));
    }
    for _ in 0..DIRS {
        opened(call(&mut s, &a, Request::Open { path: "/sd", flags: open::DIR }));
    }
    assert_eq!(call(&mut s, &b, Request::Open { path: "/sd/f", flags: open::READ }), Err(err::EMFILE));
    assert_eq!(call(&mut s, &b, Request::Open { path: "/sd", flags: open::DIR }), Err(err::EMFILE));
    s.closed(id::FS, &a);
    assert_eq!(s.clients(), 1);
    for _ in 0..4 {
        opened(call(&mut s, &b, Request::Open { path: "/sd/f", flags: open::READ }));
    }
    opened(call(&mut s, &b, Request::Open { path: "/sd", flags: open::DIR }));
    s.closed(id::FS, &conn(9, 1)); // another pid on that index: not b's close
    assert_eq!(s.clients(), 1);
}

#[test]
fn no_card_is_enodev_and_reported_and_a_card_that_comes_later_mounts() {
    let mut ram = card(true);
    ram.state = CardState::default();
    let mut s: Svc<Sys> = FsIpc::new(ram, SYSTEM);
    let a = conn(1, 0);
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd" }), Err(err::ENODEV));
    let absent = Card { present: false, mounted: false, read_only: false, capacity: 0 };
    assert_eq!(call(&mut s, &a, Request::Card), Ok(Out::Card(absent)));
    s.medium().state = CardState { present: true, sectors: SECTORS as u64, write_protected: false, generation: 1 };
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd" }), Ok(Out::Stat(FileKind::Dir, 0)));
    let up = Card { present: true, mounted: true, read_only: false, capacity: SECTORS as u64 * 512 };
    assert_eq!(call(&mut s, &a, Request::Card), Ok(Out::Card(up)));
}

#[test]
fn an_unformatted_card_is_eio_once_per_card_generation() {
    let mut s: Svc<Sys> = FsIpc::new(card(false), SYSTEM);
    let a = conn(1, 0);
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd" }), Err(err::EIO));
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd" }), Err(err::EIO));
    assert_eq!(s.medium().attaches, 1, "the same card is not mounted again");
    lichen_fs::format(Dev(s.medium().disk.clone())).unwrap();
    s.medium().state.generation = 2;
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd" }), Ok(Out::Stat(FileKind::Dir, 0)));
    assert_eq!(s.medium().attaches, 2);
}

#[test]
fn one_device_fault_fails_its_caller_and_leaves_the_mount() {
    let mut s = svc();
    let (a, b) = (conn(1, 0), conn(2, 1));
    write_file(&mut s, &a, "/sd/f", b"before");
    let f = opened(call(&mut s, &a, Request::Open { path: "/sd/f", flags: open::READ | open::WRITE }));
    let g = opened(call(&mut s, &b, Request::Open { path: "/sd/f", flags: open::READ }));
    s.medium().disk.borrow_mut().fail_writes = Some(BlockError::Io);
    assert_eq!(call(&mut s, &a, Request::Write { file: f, data: &[b'z'; 200] }), Err(err::EIO));
    s.medium().disk.borrow_mut().fail_writes = None;
    assert!(s.mounted() && s.medium().failures == 0, "one fault is the caller's, not a remount");
    assert_eq!(call(&mut s, &b, Request::Read { file: g, len: 6 }), Ok(Out::Data(b"before".to_vec())));
}

#[test]
fn repeated_device_faults_remount_once_per_card_and_never_loop() {
    let mut s = svc();
    let a = conn(1, 0);
    write_file(&mut s, &a, "/sd/f", b"before");
    let f = opened(call(&mut s, &a, Request::Open { path: "/sd/f", flags: open::READ | open::WRITE }));
    s.medium().disk.borrow_mut().fail_writes = Some(BlockError::Io);
    for _ in 0..IO_STREAK {
        assert_eq!(call(&mut s, &a, Request::Write { file: f, data: &[b'z'; 200] }), Err(err::EIO));
    }
    assert!(s.medium().failures == 1 && !s.mounted(), "the volume was dropped and the driver told");
    assert_eq!(call(&mut s, &a, Request::Read { file: f, len: 1 }), Err(err::EBADF), "old ids die with the mount");
    let g = opened(call(&mut s, &a, Request::Open { path: "/sd/f", flags: open::READ | open::WRITE }));
    for _ in 0..4 * IO_STREAK {
        assert_eq!(call(&mut s, &a, Request::Write { file: g, data: &[b'z'; 200] }), Err(err::EIO));
    }
    assert_eq!((s.medium().failures, s.medium().attaches), (1, 2), "the same card is not remounted again");
    s.medium().state.generation = 2; // the driver probed the card again
    for _ in 0..IO_STREAK {
        let _ = call(&mut s, &a, Request::Write { file: g, data: &[b'z'; 200] });
    }
    assert_eq!(s.medium().failures, 2, "a new card generation may be remounted once");
    s.medium().disk.borrow_mut().fail_writes = None;
    let h = opened(call(&mut s, &a, Request::Open { path: "/sd/f", flags: open::READ }));
    assert!(matches!(call(&mut s, &a, Request::Read { file: h, len: 6 }), Ok(Out::Data(_))));
}

#[test]
fn an_engine_read_only_refusal_never_tears_down_another_clients_handle() {
    let mut s = svc();
    let (a, b) = (conn(1, 0), conn(2, 1));
    write_file(&mut s, &a, "/sd/f", b"kept");
    let g = opened(call(&mut s, &b, Request::Open { path: "/sd/f", flags: open::READ }));
    // The device refuses writes as read-only (a write-protect that tripped), the card state still says writable.
    s.medium().disk.borrow_mut().fail_writes = Some(BlockError::ReadOnly);
    for _ in 0..2 * IO_STREAK {
        assert!(call(&mut s, &a, Request::MkDir { path: "/sd/d" }).is_err());
    }
    assert!(s.mounted() && s.medium().failures == 0);
    assert_eq!(call(&mut s, &b, Request::Read { file: g, len: 4 }), Ok(Out::Data(b"kept".to_vec())));
}

#[test]
fn a_write_protected_card_refuses_writes_but_stays_mounted() {
    let mut ram = card(true);
    ram.state.write_protected = true;
    ram.disk.borrow_mut().fail_writes = Some(BlockError::ReadOnly);
    let mut s: Svc<Sys> = FsIpc::new(ram, SYSTEM);
    let a = conn(1, 0);
    assert!(call(&mut s, &a, Request::MkDir { path: "/sd/d" }).is_err());
    assert_eq!(s.medium().failures, 0, "read-only on a protected card is not a failure");
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd" }), Ok(Out::Stat(FileKind::Dir, 0)));
}

#[test]
fn paths_live_under_sd_and_open_flags_are_the_engines_combinations() {
    let mut s = svc();
    let a = conn(1, 0);
    for p in ["/", "/sdcard", "sd/x", "/sdx/y", "/flash/x"] {
        assert_eq!(call(&mut s, &a, Request::Stat { path: p }), Err(err::ENOENT), "{p}");
    }
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd/../x" }), Err(err::EINVAL));
    for flags in [0, open::WRITE, open::READ | open::CREATE, open::WRITE | open::APPEND, open::DIR | open::WRITE] {
        assert_eq!(call(&mut s, &a, Request::Open { path: "/sd/n", flags }), Err(err::EINVAL), "{flags:#x}");
    }
    opened(call(&mut s, &a, Request::Open { path: "/sd/n", flags: open::WRITE | open::CREATE | open::APPEND }));
    write_file(&mut s, &a, "/sd/file", b"1");
    assert_eq!(call(&mut s, &a, Request::Open { path: "/sd/file", flags: open::DIR }), Err(err::ENOTDIR));
    assert_eq!(call(&mut s, &a, Request::StatFs { path: "/sd" }), Err(err::ENOTSUP));
}

#[test]
fn a_long_name_is_cut_and_marked_not_skipped() {
    let mut s = svc();
    let a = conn(1, 0);
    let name: String = core::iter::repeat_n('n', 110).collect();
    let path = std::format!("/sd/{name}");
    write_file(&mut s, &a, &path, b"");
    let d = opened(call(&mut s, &a, Request::Open { path: "/sd", flags: open::DIR }));
    let Ok(Out::Entry(Some((got, true)))) = call(&mut s, &a, Request::ReadDir { dir: d }) else { panic!() };
    assert_eq!(got.len(), fs::NAME_MAX);
}

#[test]
fn malformed_oneway_or_handle_carrying_calls_are_refused() {
    let mut s = svc();
    let a = conn(1, 0);
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&Request::Card, 1, &mut buf).unwrap();
    assert_eq!(s.call(id::FS, &a, &mut buf, n, Moved::NONE, true), SvcOut::Fail(err::ENOTSUP));
    let moved = Moved { kind: 1, object: 3, rights: 1 };
    assert_eq!(s.call(id::FS, &a, &mut buf, n, moved, false), SvcOut::Fail(err::EINVAL));
    buf[2] = 9; // another protocol version
    assert_eq!(s.call(id::FS, &a, &mut buf, n, Moved::NONE, false), SvcOut::Fail(err::ENOTSUP));
    let mut junk = [0u8; MSG_MAX];
    assert!(matches!(s.call(id::FS, &a, &mut junk, HEADER_LEN, Moved::NONE, false), SvcOut::Fail(_)));
    assert!(matches!(s.call(id::FS, &a, &mut junk, MSG_MAX + 1, Moved::NONE, false), SvcOut::Fail(_)));
    assert!(s.exists(id::FS) && !s.exists(id::INPUT));
    assert_eq!(s.medium().attaches, 0, "nothing reached the card");
}

#[test]
fn a_service_built_in_place_works_as_one_built_by_value() {
    let mut slot: Box<core::mem::MaybeUninit<Svc<Sys>>> = Box::new(core::mem::MaybeUninit::uninit());
    // SAFETY: the box is valid for writes, aligned, and nothing refers into it.
    let s = unsafe {
        Svc::init_at(slot.as_mut_ptr(), card(true), SYSTEM);
        slot.assume_init_mut()
    };
    let a = conn(1, 0);
    assert!(!s.mounted() && s.clients() == 0);
    write_file(s, &a, "/sd/x", b"in place");
    assert_eq!(call(s, &a, Request::Stat { path: "/sd/x" }), Ok(Out::Stat(FileKind::File, 8)));
    assert!(core::mem::size_of::<Svc<Sys>>() > 4096, "big enough that core 0's stack must not hold it");
}

#[test]
fn only_system_processes_get_the_card_and_sd_or_unknown_ones_are_refused() {
    fn origin(pid: u32) -> Option<Origin> {
        match pid {
            1 => Some(Origin::System),
            2 => Some(Origin::Sd),
            _ => None,
        }
    }
    let mut s: Svc<Sys> = FsIpc::new(card(true), ByOrigin(origin));
    let (sys, sd, unknown) = (conn(1, 0), conn(2, 1), conn(3, 2));
    write_file(&mut s, &sys, "/sd/x", b"1");
    assert_eq!(call(&mut s, &sd, Request::Stat { path: "/sd/x" }), Err(err::EACCES), "an SD app gets nothing yet");
    assert_eq!(call(&mut s, &sd, Request::Open { path: "/sd/x", flags: open::READ }), Err(err::EACCES));
    assert_eq!(call(&mut s, &unknown, Request::Stat { path: "/sd" }), Err(err::EACCES), "deny by default");
    // the caps word the app's grant carries changes nothing: the origin comes from the kernel's books
    let sd_caps = ConnInfo { caps: u32::MAX, ..sd };
    assert_eq!(call(&mut s, &sd_caps, Request::Stat { path: "/sd/x" }), Err(err::EACCES));
}
