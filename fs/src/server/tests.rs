extern crate std;

use super::*;
use crate::{BlockError, SECTOR};
use lichen_abi::msg::{encode, HEADER_LEN};
use lichen_abi::svc::fs::Volume;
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
    type Token = MountToken;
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

impl Ram {
    /// A card holding exactly `data` (a power cycle's leftovers).
    fn from_image(data: Vec<u8>) -> Ram {
        let r = card(false);
        r.disk.borrow_mut().data = data;
        r
    }
}

fn card(formatted: bool) -> Ram {
    let disk = Rc::new(RefCell::new(Disk { data: vec![0; SECTORS * SECTOR], fail_writes: None, faults: 0 }));
    if formatted {
        crate::format(Dev(disk.clone())).unwrap();
    }
    let state = CardState { present: true, sectors: SECTORS as u64, write_protected: false, generation: 1 };
    Ram { disk, state, attaches: 0, failures: 0 }
}

/// A policy from a table: pid -> scope.
struct Table(Vec<(u32, &'static str, Rights)>);
impl Policy for Table {
    fn scope(&self, c: &Peer) -> Option<(&'static str, Rights)> {
        self.0.iter().find(|e| e.0 == c.pid).map(|e| (e.1, e.2))
    }
}

/// Five files, as fs-svc.
type Svc<P> = Server<'static, Ram, P, 5>;

type Sys = SystemOnly;
const SYSTEM: Sys = SystemOnly;

fn svc() -> Svc<Sys> {
    Server::new(card(true), SYSTEM)
}

/// A system peer: connection `n`, process `pid` (the kernel attested `Origin::System`).
fn conn(pid: u32, n: u8) -> Peer {
    Peer { badge: 100 + n as u32, pid, caps: 0, system: true }
}

/// An SD app's connection: the same, without the system attestation.
fn app(pid: u32, n: u8) -> Peer {
    Peer { system: false, ..conn(pid, n) }
}

/// One request; the reply decoded into an owned form the test can compare.
fn call<P: Policy>(s: &mut Svc<P>, c: &Peer, r: Request) -> Result<Out, isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&r, 9, &mut buf).unwrap();
    let len = s.serve(c, &mut buf, n);
    let (h, p) = decode::<Reply>(&buf[..len]).unwrap();
    assert_eq!(h.txn, 9);
    match p {
        Ok(rep) => Ok(Out::of(rep)),
        Err(code) => Err(code as isize),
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

fn write_file<P: Policy>(s: &mut Svc<P>, c: &Peer, path: &str, data: &[u8]) {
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
    let mut s: Svc<Table> = Server::new(card(true), policy);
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
    // all but the kernel's own
    for _ in 0..4 {
        opened(call(&mut s, &a, Request::Open { path: "/sd/f", flags: open::READ }));
    }
    for _ in 0..DIRS {
        opened(call(&mut s, &a, Request::Open { path: "/sd", flags: open::DIR }));
    }
    assert_eq!(call(&mut s, &b, Request::Open { path: "/sd/f", flags: open::READ }), Err(err::EMFILE));
    assert_eq!(call(&mut s, &b, Request::Open { path: "/sd", flags: open::DIR }), Err(err::EMFILE));
    s.closed(a.badge);
    assert_eq!(s.clients(), 1);
    for _ in 0..4 {
        opened(call(&mut s, &b, Request::Open { path: "/sd/f", flags: open::READ }));
    }
    opened(call(&mut s, &b, Request::Open { path: "/sd", flags: open::DIR }));
    s.closed(9999); // a badge nobody holds: nothing happens
    assert_eq!(s.clients(), 1);
}

#[test]
fn no_card_is_enodev_and_reported_and_a_card_that_comes_later_mounts() {
    let mut ram = card(true);
    ram.state = CardState::default();
    let mut s: Svc<Sys> = Server::new(ram, SYSTEM);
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
    let mut s: Svc<Sys> = Server::new(card(false), SYSTEM);
    let a = conn(1, 0);
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd" }), Err(err::EIO));
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd" }), Err(err::EIO));
    assert_eq!(s.medium().attaches, 1, "the same card is not mounted again");
    crate::format(Dev(s.medium().disk.clone())).unwrap();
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
    s.medium().state.generation = 2; // the driver probed the card again: the old mount ends at the next request
    let g = opened(call(&mut s, &a, Request::Open { path: "/sd/f", flags: open::READ | open::WRITE }));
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
    let mut s: Svc<Sys> = Server::new(ram, SYSTEM);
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
    assert_eq!(
        call(&mut s, &a, Request::StatFs { path: "/sd" }),
        Err(err::EAGAIN),
        "not counted yet: never a scan in a request"
    );
    while s.idle() {}
    assert!(call(&mut s, &a, Request::StatFs { path: "/sd" }).is_ok(), "STATFS answers the free room (#877)");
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
fn malformed_requests_are_answered_with_an_error_not_dropped() {
    let mut s = svc();
    let a = conn(1, 0);
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&Request::Card, 7, &mut buf).unwrap();
    buf[2] = 9; // another protocol version
    let len = s.serve(&a, &mut buf, n);
    let (h, p) = decode::<Reply>(&buf[..len]).unwrap();
    assert_eq!((h.txn, p.err()), (7, Some(err::ENOTSUP as i32)), "the error reply carries the request's transaction");
    let mut junk = [0u8; MSG_MAX];
    for len in [0, HEADER_LEN, MSG_MAX + 1] {
        let n = s.serve(&a, &mut junk, len);
        assert!(n > 0, "an error reply even for junk (len {len})");
        let (_, p) = decode::<Reply>(&junk[..n]).unwrap();
        assert!(p.is_err());
    }
    assert_eq!(s.medium().attaches, 0, "nothing reached the card");
}

#[test]
#[allow(unsafe_code)]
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
    assert!(core::mem::size_of::<Svc<Sys>>() > 4096, "big enough that a 4 KB process stack must not hold it");
}

#[test]
fn only_attested_system_peers_get_the_card_and_everyone_else_is_refused() {
    let mut s: Svc<Sys> = Server::new(card(true), SYSTEM);
    let (sys, sd) = (conn(1, 0), app(2, 1));
    write_file(&mut s, &sys, "/sd/x", b"1");
    assert_eq!(call(&mut s, &sd, Request::Stat { path: "/sd/x" }), Err(err::EACCES), "an SD app gets nothing yet");
    assert_eq!(call(&mut s, &sd, Request::Open { path: "/sd/x", flags: open::READ }), Err(err::EACCES));
    assert_eq!(call(&mut s, &sd, Request::Remove { path: "/sd/x" }), Err(err::EACCES));
    // the pid, the caps word and a copied name change nothing: only the kernel's attestation counts
    let same_pid = Peer { pid: sys.pid, ..sd };
    let all_caps = Peer { caps: u32::MAX, ..sd };
    for p in [same_pid, all_caps] {
        assert_eq!(call(&mut s, &p, Request::Stat { path: "/sd/x" }), Err(err::EACCES));
    }
    assert_eq!(call(&mut s, &sys, Request::Stat { path: "/sd/x" }), Ok(Out::Stat(FileKind::File, 1)));
}

#[test]
fn a_failing_or_corrupt_card_is_an_error_answer_never_a_fault_of_the_server() {
    // garbage where the boot sector should be, a boot sector that claims absurd geometry, and a card of zero sectors
    for fill in [0xFFu8, 0xA5, 0x55] {
        let ram = card(false);
        ram.disk.borrow_mut().data.fill(fill);
        let mut s: Svc<Sys> = Server::new(ram, SYSTEM);
        let a = conn(1, 0);
        for _ in 0..3 {
            assert!(call(&mut s, &a, Request::Stat { path: "/sd" }).is_err());
        }
    }
    let mut ram = card(true);
    ram.state.sectors = 0;
    ram.disk.borrow_mut().data.clear();
    let mut s: Svc<Sys> = Server::new(ram, SYSTEM);
    assert!(call(&mut s, &conn(1, 0), Request::Stat { path: "/sd" }).is_err());
}

#[test]
fn a_lost_notice_fails_closed_and_a_live_client_starts_afresh() {
    let mut s = svc();
    let (a, b) = (conn(1, 0), conn(2, 1));
    write_file(&mut s, &a, "/sd/f", b"1");
    let f = opened(call(&mut s, &a, Request::Open { path: "/sd/f", flags: open::READ }));
    let g = opened(call(&mut s, &b, Request::Open { path: "/sd/f", flags: open::READ }));
    s.lost();
    assert_eq!(s.clients(), 0);
    assert_eq!(call(&mut s, &a, Request::Read { file: f, len: 1 }), Err(err::EBADF), "old ids are gone");
    assert_eq!(call(&mut s, &b, Request::Read { file: g, len: 1 }), Err(err::EBADF));
    // both clients carry on with fresh ids: nothing leaked, the four file slots are free again
    for _ in 0..4 {
        opened(call(&mut s, &a, Request::Open { path: "/sd/f", flags: open::READ }));
    }
}

#[test]
fn the_connection_table_is_full_at_conn_max_and_frees_on_close() {
    let mut s = svc();
    for n in 0..CONN_MAX as u8 {
        assert!(call(&mut s, &conn(1, n), Request::Stat { path: "/sd" }).is_ok());
    }
    assert_eq!(call(&mut s, &conn(1, CONN_MAX as u8), Request::Stat { path: "/sd" }), Err(err::EMFILE));
    s.closed(conn(1, 0).badge);
    assert!(call(&mut s, &conn(1, CONN_MAX as u8), Request::Stat { path: "/sd" }).is_ok());
}

#[test]
fn a_card_probed_again_ends_the_mount_without_asking_for_another_probe() {
    let mut s = svc();
    let a = conn(1, 0);
    write_file(&mut s, &a, "/sd/f", b"kept");
    let f = opened(call(&mut s, &a, Request::Open { path: "/sd/f", flags: open::READ }));
    s.medium().state.generation = 2;
    assert_eq!(call(&mut s, &a, Request::Read { file: f, len: 4 }), Err(err::EBADF), "ids of the old mount are gone");
    assert_eq!(s.medium().failures, 0, "a new generation is not a failure");
    assert_eq!(s.medium().attaches, 2, "mounted again on the new generation");
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd/f" }), Ok(Out::Stat(FileKind::File, 4)));
    // the card goes away: the mount ends, requests answer ENODEV, and it mounts again when a card is back
    s.medium().state.present = false;
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd/f" }), Err(err::ENODEV));
    assert!(!s.mounted());
    s.medium().state = CardState { present: true, generation: 3, ..s.medium().state };
    assert_eq!(call(&mut s, &a, Request::Stat { path: "/sd/f" }), Ok(Out::Stat(FileKind::File, 4)));
}

/// The one claim the GOOD gate leans on (ADR-001 section 10): whatever is on the card, the server answers every request and
/// never panics (a panic aborts the fs process, and a crash loop is the one thing that holds GOOD back). A formatted card with
/// a few files gets random bytes of its boot sector, FAT and root directory overwritten, and a fixed run of requests follows.
mod corrupt_card {
    use super::*;
    use proptest::prelude::*;

    /// Sectors from the start of the volume that hold its structures (boot sector, reserved, FATs, root directory).
    const METADATA_SECTORS: usize = 96;

    fn run(hits: &[(usize, u8)], wild: bool) {
        let ram = card(true);
        let mut s: Svc<Sys> = Server::new(ram, SYSTEM);
        let a = conn(1, 0);
        write_file(&mut s, &a, "/sd/one.txt", b"first");
        assert_eq!(call(&mut s, &a, Request::MkDir { path: "/sd/dir" }), Ok(Out::Done));
        write_file(&mut s, &a, "/sd/dir/two.txt", &[7; 200]);
        // a fresh server over the damaged card: nothing of the healthy mount survives
        let ram = {
            let d = s.medium().disk.clone();
            let mut b = d.borrow_mut();
            for &(at, v) in hits {
                let n = b.data.len();
                let limit = if wild { n } else { METADATA_SECTORS * SECTOR };
                b.data[at % limit] = v;
            }
            drop(b);
            Ram { disk: d, state: s.medium().state, attaches: 0, failures: 0 }
        };
        let mut s: Svc<Sys> = Server::new(ram, SYSTEM);
        let a = conn(1, 0);
        for p in ["/sd", "/sd/one.txt", "/sd/dir", "/sd/dir/two.txt", "/sd/none"] {
            let _ = call(&mut s, &a, Request::Stat { path: p });
        }
        if let Ok(Out::Opened(d)) = call(&mut s, &a, Request::Open { path: "/sd", flags: open::DIR }) {
            // a corrupt FAT chain can loop: the listing must end by itself or be cut by the caller; bound it here
            for _ in 0..64 {
                if !matches!(call(&mut s, &a, Request::ReadDir { dir: d }), Ok(Out::Entry(Some(_)))) {
                    break;
                }
            }
        }
        for p in ["/sd/one.txt", "/sd/dir/two.txt"] {
            if let Ok(Out::Opened(f)) = call(&mut s, &a, Request::Open { path: p, flags: open::READ }) {
                for _ in 0..8 {
                    if !matches!(call(&mut s, &a, Request::Read { file: f, len: 100 }), Ok(Out::Data(d)) if !d.is_empty())
                    {
                        break;
                    }
                }
                let _ = call(&mut s, &a, Request::Close { file: f });
            }
        }
        let _ = call(&mut s, &a, Request::MkDir { path: "/sd/new" });
        let f = call(&mut s, &a, Request::Open { path: "/sd/new/x", flags: RWC });
        if let Ok(Out::Opened(f)) = f {
            let _ = call(&mut s, &a, Request::Write { file: f, data: &[1; 200] });
            let _ = call(&mut s, &a, Request::Close { file: f });
        }
        let _ = call(&mut s, &a, Request::Remove { path: "/sd/one.txt" });
        let _ = call(&mut s, &a, Request::Rename { from: "/sd/dir", to: "/sd/dir2" });
        let _ = call(&mut s, &a, Request::Card);
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 400, failure_persistence: None, ..ProptestConfig::default() })]

        /// A few bytes of the boot sector, FATs and root directory overwritten.
        #[test]
        fn damaged_structures_answer_errors(hits in proptest::collection::vec((0usize..METADATA_SECTORS * SECTOR, any::<u8>()), 1..24)) {
            run(&hits, false);
        }

        /// Bytes anywhere on the card, including the data clusters and the tail.
        #[test]
        fn damage_anywhere_answers_errors(hits in proptest::collection::vec((0usize..SECTORS * SECTOR, any::<u8>()), 1..64)) {
            run(&hits, true);
        }
    }

    /// Absurd geometry: the boot sector's fields set to the extremes, one at a time.
    #[test]
    fn extreme_boot_sector_fields_answer_errors() {
        for field in [11usize, 13, 14, 16, 17, 19, 22, 32, 36, 44, 510] {
            for v in [0u8, 1, 0x7F, 0x80, 0xFF] {
                run(&[(field, v), (field + 1, v)], false);
            }
        }
    }
}

#[test]
fn a_refused_peer_takes_no_connection_slot() {
    // rev-630d L5: SD apps can connect (the router lets the FS bit through) and are refused by the policy; they must not
    // fill the table that serves the peers that are allowed
    let mut s = svc();
    for n in 0..4 * CONN_MAX as u8 {
        assert_eq!(call(&mut s, &app(100 + n as u32, n), Request::Stat { path: "/sd" }), Err(err::EACCES));
    }
    // ... and the Card op, which needs no scope, takes none either
    for n in 0..CONN_MAX as u8 {
        assert!(call(&mut s, &app(200 + n as u32, 100 + n), Request::Card).is_ok());
    }
    for n in 0..CONN_MAX as u8 {
        assert!(
            call(&mut s, &conn(1, n), Request::Stat { path: "/sd" }).is_ok(),
            "slot {n} is free for an allowed peer"
        );
    }
}

#[test]
fn sync_makes_a_write_durable_and_needs_the_write_right() {
    let policy = Table(vec![(1, "/", Rights::READ_WRITE), (2, "/", Rights::READ)]);
    let mut s: Svc<Table> = Server::new(card(true), policy);
    let (rw, ro) = (conn(1, 0), conn(2, 1));
    // An open file's size lives in the engine until a sync: the disk shows the entry only afterwards.
    let f = opened(call(&mut s, &rw, Request::Open { path: "/sd/log.txt", flags: RWC }));
    assert_eq!(call(&mut s, &rw, Request::Write { file: f, data: b"durable-bytes" }), Ok(Out::Written(13)));
    assert_eq!(call(&mut s, &ro, Request::Sync), Err(err::EACCES), "a read-only connection may not flush");
    assert_eq!(call(&mut s, &rw, Request::Sync), Ok(Out::Done));
    let after_sync = s.medium().disk.borrow().data.clone();
    // A power cut now: the card as it is remounts with the file and its full size.
    let mut remount: Svc<Table> = Server::new(Ram::from_image(after_sync), Table(vec![(1, "/", Rights::READ_WRITE)]));
    assert_eq!(call(&mut remount, &rw, Request::Stat { path: "/sd/log.txt" }), Ok(Out::Stat(FileKind::File, 13)));
}

#[test]
fn op_16_is_reserved_and_answers_enotsup() {
    // a bulk read through shared memory is a redesign (#877): the number is taken, nothing answers it
    let mut s = svc();
    let a = conn(1, 0);
    for body in [&[][..], &[0u8; 8][..]] {
        let mut buf = [0u8; MSG_MAX];
        let n = encode(&Request::Sync, 9, &mut buf).unwrap();
        buf[4..6].copy_from_slice(&16u16.to_le_bytes());
        buf[6..8].copy_from_slice(&(body.len() as u16).to_le_bytes());
        buf[n..n + body.len()].copy_from_slice(body);
        let len = s.serve(&a, &mut buf, n + body.len());
        let (h, p) = decode::<Reply>(&buf[..len]).unwrap();
        assert_eq!((h.txn, p.err()), (9, Some(err::ENOTSUP as _)));
    }
}

/// The badge's roles on the card, every one of them, and what each may read and change (#892). `/apps` is the kernel's to
/// change; a role without a line in `CoreRoles::allows` changes nothing.
#[test]
fn every_role_reads_what_it_needs_and_only_files_changes_anything() {
    use lichen_abi::manifest::cap;
    const REC: &str = "/sd/apps/x/app.rec";
    let mut s = rooted(
        &["/sd/apps", "/sd/apps/x", "/sd/apps/y", "/sd/data", "/sd/data/x", "/sd/packages"],
        &[
            ("/sd/packages/x.pkg", b"pkg"),
            (REC, b"installed"),
            ("/sd/apps/x/app.elf", b"elf-x"),
            ("/sd/data/x/secret", b"private"),
            ("/sd/a.txt", b"a"),
        ],
    );
    // (caps, reads /apps, reads the rest of the card, changes a user's file)
    let mut roles = vec![
        (cap::UPDATE | cap::SETTINGS_WRITE, true, false, false), // Apps
        (cap::UPDATE | cap::POWER, true, false, false),          // the Updater, had it the fs service
        (cap::SHELL | cap::SPAWN, true, false, false),           // Home
        (cap::SETTINGS_WRITE | cap::CARD_FORMAT, false, false, false), // Settings
        (cap::FILES, true, true, true),                          // Files
        (0, false, false, false),
    ];
    // and every single right, those of no role and those not yet given out included
    for bit in (0..32).map(|b| 1 << b) {
        let files = bit == cap::FILES;
        roles.push((bit, files || bit & (cap::UPDATE | cap::SPAWN | cap::SHELL) != 0, files, files));
    }
    let w = open::WRITE | open::CREATE | open::TRUNC;
    for (n, (caps, apps, card, files)) in roles.into_iter().enumerate() {
        let who = role(n as u32 + 1, 0, caps);
        let read = |s: &mut Svc<CoreRoles>, path| call(s, &who, Request::Stat { path }).is_ok();
        assert_eq!((read(&mut s, REC), read(&mut s, "/sd/apps/x/app.elf")), (apps, apps), "{caps:#x} reads /apps");
        assert_eq!((read(&mut s, "/sd/data/x/secret"), read(&mut s, "/sd/a.txt")), (card, card), "{caps:#x} reads");
        let listed = call(&mut s, &who, Request::Open { path: "/sd/apps", flags: open::DIR });
        assert_eq!(matches!(listed, Ok(Out::Opened(_))), apps, "{caps:#x} lists /apps");
        // the packages an owner put there (#985): Apps reads them, and only Files, whose place it is, changes them
        let packages = card || caps & cap::UPDATE != 0;
        assert_eq!(read(&mut s, "/sd/packages/x.pkg"), packages, "{caps:#x} reads the packages");
        if !files {
            for req in [
                Request::Open { path: "/sd/packages/x.pkg", flags: w },
                Request::Rename { from: "/sd/packages/x.pkg", to: "/sd/packages/y.pkg" },
                Request::Remove { path: "/sd/packages/x.pkg" },
                Request::MkDir { path: "/sd/packages/z" },
            ] {
                assert_eq!(call(&mut s, &who, req), Err(err::EACCES), "{caps:#x}: {req:?}");
            }
            for path in ["/sd/packagesx", "/sd/packages/../a.txt"] {
                let r = call(&mut s, &who, Request::Stat { path });
                assert!(matches!(r, Err(err::EACCES | err::EINVAL)), "{caps:#x} {path}: {r:?}");
            }
        }
        for req in [
            Request::Open { path: REC, flags: w },
            Request::Open { path: REC, flags: open::READ | open::WRITE },
            Request::Open { path: "/sd/apps/x/app.rec.tmp", flags: w },
            Request::Open { path: "/sd/apps/x/app.elf", flags: open::WRITE | open::APPEND },
            Request::Open { path: "/sd/apps/z", flags: w },
            Request::Open { path: "/sd/data/x/secret", flags: w },
            Request::Rename { from: "/sd/apps/x/app.rec.tmp", to: REC },
            Request::Rename { from: "/sd/apps/x", to: "/sd/apps/z" },
            Request::Rename { from: "/sd/a.txt", to: "/sd/apps/x/app.elf" },
            Request::Remove { path: REC },
            Request::Remove { path: "/sd/apps/x/app.elf" },
            Request::Remove { path: "/sd/apps/y" },
            Request::Remove { path: "/sd/data/x/secret" },
            Request::MkDir { path: "/sd/apps/z" },
        ] {
            assert_eq!(call(&mut s, &who, req), Err(err::EACCES), "{caps:#x}: {req:?}");
        }
        let made = call(&mut s, &who, Request::Open { path: "/sd/new.txt", flags: w });
        assert_eq!(matches!(made, Ok(Out::Opened(_))), files, "{caps:#x} writes a user's file: {made:?}");
        s.drop_mount(); // what this connection was granted ends with it
    }
    for (path, len) in [(REC, 9), ("/sd/apps/x/app.elf", 5), ("/sd/data/x/secret", 7)] {
        assert_eq!(
            call(&mut s, &role(99, 1, cap::FILES), Request::Stat { path }),
            Ok(Out::Stat(FileKind::File, len)),
            "{path} is as it was"
        );
    }
}

/// #891: the app-side clients name installed apps by the paths this server maps (`/sd/apps/...`), and their grant (a
/// system peer, `id::FS`) reads there. Their own tests use mocks, which once accepted `/apps/...`.
mod clients {
    use super::*;
    use lichen_abi::apprec::{AppRecord, Grants, Health, Phase, MAX_LEN};
    use lichen_abi::manifest::Limits;
    use lichen_abi::svc::id;
    use lichen_appmgr::platform::Platform as _;
    use lichen_home::platform::Platform as _;
    use lichen_sdk::apps::{self, AppInfo};
    use lichen_sdk::fs::Fs;
    use lichen_sdk::mock::{Answer, MockOs};
    use lichen_sdk::Error;

    /// The SDK's mock kernel with the real server behind `id::FS`: `peer` is the process the kernel attests.
    fn serve<P: Policy + 'static>(os: &MockOs, server: &Rc<RefCell<Svc<P>>>, peer: Peer) {
        let server = server.clone();
        os.serve(id::FS, move |_, bytes| {
            let mut buf = [0u8; MSG_MAX];
            buf[..bytes.len()].copy_from_slice(bytes);
            let len = server.borrow_mut().serve(&peer, &mut buf, bytes.len());
            Answer::from(buf[..len].to_vec())
        });
    }

    fn record(phase: Phase) -> Vec<u8> {
        let r = AppRecord {
            phase,
            publisher: [1; 8],
            elf_len: 10,
            elf_sha256: [2; 32],
            grants: Grants {
                caps: 0,
                services: 0,
                limits: Limits { heap_max: 1 << 20, shm_max: 1 << 18, handles: 16, cpu_permille: 500 },
                heap_block: 0,
            },
            floor: "1.0",
            version: "1.0",
            title: "Tetris",
        };
        let mut b = [0u8; MAX_LEN];
        let n = r.encode(&mut b).unwrap();
        b[..n].to_vec()
    }

    /// What the kernel's install leaves on the volume (`/apps/<id>/`), written by a whole-card peer before the roles
    /// take over; the server the core apps then see, under `CoreRoles`.
    fn installed() -> Rc<RefCell<Svc<CoreRoles>>> {
        let (os, seed) = (MockOs::new(), Rc::new(RefCell::new(svc())));
        serve(&os, &seed, conn(7, 1));
        let mut fs = Fs::connect(&os).unwrap();
        for dir in ["/sd/apps", "/sd/apps/tetris", "/sd/apps/hand"] {
            fs.mkdir(dir).unwrap();
        }
        fs.write_file("/sd/apps/tetris/app.elf", &[0; 10]).unwrap();
        fs.write_file("/sd/apps/tetris/app.rec", &record(Phase::Installed)).unwrap();
        fs.write_file("/sd/apps/hand/app.elf", &[0; 10]).unwrap();
        fs.sync().unwrap();
        let (disk, state) = {
            let mut s = seed.borrow_mut();
            (s.medium().disk.clone(), s.medium().state)
        };
        Rc::new(RefCell::new(Server::new(Ram { disk, state, attaches: 0, failures: 0 }, CoreRoles)))
    }

    #[test]
    fn the_sdk_home_and_the_apps_page_see_installed_apps_and_what_the_kernel_removed() {
        use lichen_abi::manifest::cap;
        let server = installed();
        let (home_os, up_os) = (MockOs::new(), MockOs::new());
        serve(&home_os, &server, role(1, 0, cap::SHELL | cap::SPAWN));
        serve(&up_os, &server, role(4, 1, cap::UPDATE | cap::POWER));
        let mut fs = Fs::connect(&home_os).unwrap();
        // the bug: a volume path is nothing to an app
        assert_eq!(fs.stat("/apps/tetris/app.elf").map(|_| ()), Err(Error::NOENT));

        let mut infos = [AppInfo::default(); 4];
        let n = apps::list(&mut fs, &mut infos).unwrap();
        let mut got: Vec<(&str, Health)> = infos[..n].iter().map(|a| (a.id(), a.health)).collect();
        got.sort_by_key(|g| g.0);
        assert_eq!(got, [("hand", Health::Unregistered), ("tetris", Health::Ready)]);

        let mut home = lichen_home::platform::SdkPlatform::connect(&home_os);
        let mut list = lichen_home::apps::AppList::new();
        home.list_apps(&mut list);
        let names: Vec<&str> = (0..list.len()).filter_map(|i| list.get(i)).collect();
        assert!(names.contains(&"tetris") && names.contains(&"hand"), "{names:?}");

        let mut page = lichen_appmgr::SdkPlatform::connect(&up_os);
        let mut listed = Vec::new();
        page.list(&mut listed).unwrap();
        assert_eq!(listed.len(), 2);
        // the kernel's jobs of a removal: the tombstone, then the image; an app without a record goes at once
        {
            let (mut s, tomb) = (server.borrow_mut(), record(Phase::Removed));
            let mut source = |at: u64, buf: &mut [u8]| {
                let rest = &tomb[at as usize..];
                let n = rest.len().min(buf.len());
                buf[..n].copy_from_slice(&rest[..n]);
                Ok(n)
            };
            s.put("/apps/tetris/app.rec", tomb.len() as u64, &mut source).unwrap();
            s.remove_path("/apps/tetris/app.elf").unwrap();
            s.remove_path("/apps/hand/app.elf").unwrap();
        }
        let mut up_fs = Fs::connect(&up_os).unwrap();
        assert_eq!(apps::info(&mut up_fs, "tetris").unwrap().health, Health::Removed);
        assert_eq!(apps::info(&mut up_fs, "hand").map(|_| ()), Err(Error::NOENT));
        listed.clear();
        page.list(&mut listed).unwrap();
        assert!(listed.is_empty());
    }

    /// The launch half of #891: Home offers only names the kernel's launch accepts (`sd_name_ok`), and the path it
    /// then builds fits the kernel's buffer.
    #[test]
    fn home_offers_only_names_the_kernel_launches() {
        use lichen_abi::manifest::cap;
        let server = installed();
        let os = MockOs::new();
        serve(&os, &server, role(1, 0, cap::SHELL | cap::SPAWN));
        let mut list = lichen_home::apps::AppList::new();
        lichen_home::platform::SdkPlatform::connect(&os).list_apps(&mut list);
        for n in (0..list.len()).filter_map(|i| list.get(i)) {
            let core = lichen_home::platform::CORE_APPS.iter().any(|c| c.eq_ignore_ascii_case(n));
            assert!(core || lichen_kcore::procman::sd_name_ok(n), "{n}");
        }
        for n in ["Hand", "a b", "", "ok-1.x_y", "ok.", &"x".repeat(33), &"x".repeat(32)] {
            assert_eq!(lichen_home::platform::launchable_name(n), lichen_kcore::procman::sd_name_ok(n), "{n:?}");
        }
        const { assert!(lichen_abi::svc::blk::APP_MAX >= lichen_abi::svc::proc::NAME_MAX) };
    }
}

/// A `CoreRoles` server over a card that holds `dirs` and `files`, put there by a whole-card system peer.
fn rooted(dirs: &[&str], files: &[(&str, &[u8])]) -> Svc<CoreRoles> {
    let mut seed: Svc<Sys> = svc();
    let owner = conn(9, 0);
    for d in dirs {
        assert_eq!(call(&mut seed, &owner, Request::MkDir { path: d }), Ok(Out::Done), "{d}");
    }
    for (p, data) in files {
        write_file(&mut seed, &owner, p, data);
    }
    assert_eq!(call(&mut seed, &owner, Request::Sync), Ok(Out::Done));
    let (disk, state) = (seed.medium().disk.clone(), seed.medium().state);
    Server::new(Ram { disk, state, attaches: 0, failures: 0 }, CoreRoles)
}

/// A system process as the kernel attests it, with the caps its manifest was granted.
fn role(pid: u32, n: u8, caps: u32) -> Peer {
    Peer { caps, ..conn(pid, n) }
}

#[test]
fn a_core_app_sees_only_what_its_role_needs() {
    use lichen_abi::manifest::cap;
    let mut s = rooted(
        &["/sd/apps", "/sd/apps/x", "/sd/data", "/sd/data/x"],
        &[("/sd/apps/x/app.rec", b"record"), ("/sd/data/x/secret", b"private")],
    );

    // Home, the launcher (SHELL and SPAWN): reads the installed apps, writes none of them, sees no app's data
    let home = role(1, 0, cap::SHELL | cap::SPAWN);
    let f = opened(call(&mut s, &home, Request::Open { path: "/sd/apps/x/app.rec", flags: open::READ }));
    assert_eq!(call(&mut s, &home, Request::Read { file: f, len: 16 }), Ok(Out::Data(b"record".to_vec())));
    assert!(matches!(call(&mut s, &home, Request::Open { path: "/sd/apps", flags: open::DIR }), Ok(Out::Opened(_))));
    let rw = open::WRITE | open::CREATE | open::TRUNC;
    assert_eq!(call(&mut s, &home, Request::Open { path: "/sd/apps/x/app.rec", flags: rw }), Err(err::EACCES));
    assert_eq!(call(&mut s, &home, Request::Remove { path: "/sd/apps/x/app.rec" }), Err(err::EACCES));
    assert_eq!(call(&mut s, &home, Request::Rename { from: "/sd/apps/x", to: "/sd/apps/y" }), Err(err::EACCES));
    for p in ["/sd/data/x/secret", "/sd", "/sd/data", "/sd/apps/../data/x/secret"] {
        let r = call(&mut s, &home, Request::Stat { path: p });
        assert!(matches!(r, Err(err::EACCES | err::EINVAL)), "{p}: {r:?}");
    }

    // a system process without that role (Status, Settings, a service): no path at all, only the card's state
    let status = role(2, 1, cap::POWER);
    assert_eq!(call(&mut s, &status, Request::Stat { path: "/sd/apps" }), Err(err::EACCES));
    assert_eq!(
        call(&mut s, &status, Request::Open { path: "/sd/apps/x/app.rec", flags: open::READ }),
        Err(err::EACCES)
    );
    assert!(matches!(call(&mut s, &status, Request::Card), Ok(Out::Card(_))));

    // destroying or walking the card is for `CARD_FORMAT` alone (maint/tests.rs) and the console's kernel job
    for who in [home, status, role(3, 2, !cap::CARD_FORMAT)] {
        assert_eq!(call(&mut s, &who, Request::Check { deep: false }), Err(err::EACCES));
        assert_eq!(call(&mut s, &who, Request::Provision { expect: Volume::Blank, generation: 1 }), Err(err::EACCES));
    }
}

/// #863: the Files core app (`cap::FILES`) browses and views the whole card and deletes a user's files, never the
/// system's own trees.
#[test]
fn the_files_role_changes_user_files_and_never_the_system_trees() {
    use lichen_abi::manifest::cap;
    let mut s = rooted(
        &["/sd/apps", "/sd/apps/x", "/sd/data", "/sd/sys", "/sd/music"],
        &[
            ("/sd/apps/x/app.rec", b"record"),
            ("/sd/data/state", b"d"),
            ("/sd/sys/k", b"k"),
            ("/sd/music/a.txt", b"hello"),
        ],
    );
    let files = role(1, 0, cap::FILES);
    let f = opened(call(&mut s, &files, Request::Open { path: "/sd/music/a.txt", flags: open::READ }));
    assert_eq!(call(&mut s, &files, Request::Read { file: f, len: 16 }), Ok(Out::Data(b"hello".to_vec())));
    assert_eq!(call(&mut s, &files, Request::Close { file: f }), Ok(Out::Done));
    assert_eq!(
        call(&mut s, &files, Request::Check { deep: false }),
        Err(err::EACCES),
        "a view of the card is no format"
    );
    assert_eq!(call(&mut s, &files, Request::Provision { expect: Volume::Blank, generation: 1 }), Err(err::EACCES));
    for p in ["/sd/apps/x/app.rec", "/sd/data/state", "/sd/sys/k"] {
        let r = call(&mut s, &files, Request::Open { path: p, flags: open::READ });
        assert!(matches!(r, Ok(Out::Opened(_))), "reads {p}: {r:?}");
        assert_eq!(call(&mut s, &files, Request::Remove { path: p }), Err(err::EACCES), "{p}");
    }
    assert_eq!(call(&mut s, &files, Request::Remove { path: "/sd/apps" }), Err(err::EACCES));
    assert_eq!(
        call(&mut s, &files, Request::Rename { from: "/sd/music/a.txt", to: "/sd/apps/a.txt" }),
        Err(err::EACCES)
    );
    assert_eq!(call(&mut s, &files, Request::Remove { path: "/sd/music/a.txt" }), Ok(Out::Done));
    assert!(call(&mut s, &files, Request::Stat { path: "/sd/music/a.txt" }).is_err(), "it is gone");
    let plain = role(2, 1, cap::POWER);
    assert_eq!(call(&mut s, &plain, Request::Stat { path: "/sd/music" }), Err(err::EACCES), "no FILES, no card");
}

/// A FAT-only card matches names without case, so `/APPS` is the system's `/apps` too; the root is nobody's to remove.
#[test]
fn the_files_role_matches_system_trees_without_case_and_never_touches_the_root() {
    use lichen_abi::manifest::cap;
    let mut s = rooted(&["/sd/apps", "/sd/apps/x"], &[("/sd/apps/x/app.rec", b"record"), ("/sd/mine.txt", b"m")]);
    let files = role(1, 0, cap::FILES);
    for p in [
        "/sd/APPS/x/app.rec",
        "/sd/Apps/x/app.rec",
        "/sd/SYS/k",
        "/sd/Data",
        "/sd/apps./x/app.rec",
        "/sd/APPS /x/app.rec",
        "/sd/sys./x",
        "/sd/data. .",
    ] {
        assert_eq!(call(&mut s, &files, Request::Remove { path: p }), Err(err::EACCES), "{p}");
    }
    assert_eq!(
        call(&mut s, &files, Request::Rename { from: "/sd/mine.txt", to: "/sd/APPS/mine.txt" }),
        Err(err::EACCES)
    );
    assert_eq!(call(&mut s, &files, Request::Rename { from: "/sd/APPS/x", to: "/sd/y" }), Err(err::EACCES));
    assert_eq!(call(&mut s, &files, Request::Remove { path: "/sd" }), Err(err::EACCES), "the root");
    assert_eq!(call(&mut s, &files, Request::Rename { from: "/sd", to: "/sd/z" }), Err(err::EACCES), "the root");
    let f = opened(call(&mut s, &files, Request::Open { path: "/sd/apps/x/app.rec", flags: open::READ }));
    assert_eq!(
        call(&mut s, &files, Request::Read { file: f, len: 16 }),
        Ok(Out::Data(b"record".to_vec())),
        "still there"
    );
    assert_eq!(call(&mut s, &files, Request::Remove { path: "/sd/mine.txt" }), Ok(Out::Done), "user files still go");
}

#[test]
fn the_launch_capability_gives_an_sd_app_nothing_of_apps() {
    use lichen_abi::manifest::cap;
    let mut s: Svc<CoreRoles> = Server::new(card(true), CoreRoles);
    let sd = Peer { caps: cap::SPAWN, ..app(5, 0) };
    assert_eq!(call(&mut s, &sd, Request::Stat { path: "/sd/apps" }), Err(err::EACCES), "not system: no role");
}

/// The fs service has a slot for every connection the apps may have together, and as many again for the system's own
/// processes, which have two at most.
const _: () = assert!(CONN_MAX >= 2 * lichen_kcore::objects::CONN_QUOTA.apps, "fs slots for apps and the system");

#[path = "packages_tests.rs"]
mod packages;
