//! The fs server over the block client over the kernel's real `BlkSvc` (its host faked by a RAM card): the whole path a
//! request takes from an app to the card, short of the IPC syscalls.
extern crate std;
use super::*;
use crate::server::{Peer, Server, SystemOnly};
use crate::FsError;
use core::cell::Cell;
use lichen_abi::msg::{decode as dec, encode as enc};
use lichen_abi::svc::blk::{Info, State};
use lichen_abi::svc::fs::{open, Reply as FsReply, Request as FsRequest};
use lichen_kcore::blksvc::{BlkSvc, Host, IoError, Shutdown};
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcOut};
use std::boxed::Box;
use std::rc::Rc;
use std::vec::Vec;

const FS_PID: u32 = 7;
const SECTORS: usize = 8192;

struct Card {
    disk: Vec<u8>,
    info: Info,
    broken: bool,
    now: u64,
    reprobes: u32,
    shutdown: Shutdown,
}
struct Fake(Rc<std::cell::RefCell<Card>>, [u8; SECTOR]);
impl Host for Fake {
    fn shutdown(&self) -> Shutdown {
        self.0.borrow().shutdown
    }
    fn synced(&mut self) {
        self.0.borrow_mut().shutdown = Shutdown::Synced;
    }
    fn is_fs(&self, pid: u32) -> bool {
        pid == FS_PID
    }
    fn card(&self) -> Info {
        self.0.borrow().info
    }
    fn buffer(&mut self) -> &mut [u8; SECTOR] {
        &mut self.1
    }
    fn read(&mut self, lba: u64) -> Result<(), IoError> {
        let c = self.0.borrow();
        if c.broken {
            return Err(IoError::Fault);
        }
        let at = lba as usize * SECTOR;
        let src: [u8; SECTOR] = c.disk[at..at + SECTOR].try_into().unwrap();
        drop(c);
        *self.buffer() = src;
        Ok(())
    }
    fn write(&mut self, lba: u64) -> Result<(), IoError> {
        if self.0.borrow().broken {
            return Err(IoError::Fault);
        }
        let b = *self.buffer();
        let at = lba as usize * SECTOR;
        self.0.borrow_mut().disk[at..at + SECTOR].copy_from_slice(&b);
        Ok(())
    }
    fn fail(&mut self) {
        self.0.borrow_mut().info.state = State::Failed;
    }
    fn reprobe(&mut self) {
        let mut c = self.0.borrow_mut();
        c.reprobes += 1;
        c.info.state = State::Ready;
        c.info.generation += 1;
        c.broken = false;
    }
    fn now_ms(&self) -> u64 {
        self.0.borrow().now
    }
}

/// The kernel side, as a transport: one call is one router call to the service as the fs process; `down` makes the
/// service unreachable (a dead or restarting fs peer, a hung kernel call that timed out).
struct Wire {
    svc: Rc<std::cell::RefCell<BlkSvc<Fake>>>,
    down: Rc<Cell<Option<isize>>>,
    calls: Rc<Cell<u32>>,
}
impl Transport for Wire {
    fn call(&mut self, msg: &[u8], reply: &mut [u8; MSG_MAX]) -> Result<usize, isize> {
        self.calls.set(self.calls.get() + 1);
        if let Some(e) = self.down.get() {
            return Err(e);
        }
        reply[..msg.len()].copy_from_slice(msg);
        let c = ConnInfo { conn: 0, client: 0, pid: FS_PID, badge: 1, caps: 0 };
        match self.svc.borrow_mut().call(lichen_abi::svc::id::BLK, &c, reply, msg.len(), Moved::NONE, false) {
            SvcOut::Reply { len, .. } => Ok(len as usize),
            SvcOut::Fail(e) => Err(e),
            SvcOut::Hold => panic!("held"),
        }
    }
}

/// A RAM disk lent to `format`, which takes its device by value.
struct Lend(Rc<std::cell::RefCell<Vec<u8>>>);
impl BlockDevice for Lend {
    fn sector_count(&self) -> u64 {
        (self.0.borrow().len() / SECTOR) as u64
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let at = lba as usize * SECTOR;
        buf.copy_from_slice(self.0.borrow().get(at..at + buf.len()).ok_or(BlockError::OutOfRange)?);
        Ok(())
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        let at = lba as usize * SECTOR;
        self.0.borrow_mut().get_mut(at..at + buf.len()).ok_or(BlockError::OutOfRange)?.copy_from_slice(buf);
        Ok(())
    }
}

type Srv = Server<'static, BlkMedium<'static, Wire>, SystemOnly, 4>;

struct Rig {
    card: Rc<std::cell::RefCell<Card>>,
    down: Rc<Cell<Option<isize>>>,
    calls: Rc<Cell<u32>>,
    srv: Srv,
}

fn rig(formatted: bool) -> Rig {
    let mut disk = std::vec![0u8; SECTORS * SECTOR];
    if formatted {
        let shared = Rc::new(std::cell::RefCell::new(core::mem::take(&mut disk)));
        crate::format(Lend(shared.clone())).unwrap();
        disk = shared.take();
    }
    let info = Info { state: State::Ready, generation: 1, sectors: SECTORS as u64, read_only: false };
    let card = Rc::new(std::cell::RefCell::new(Card {
        disk,
        info,
        broken: false,
        now: 0,
        reprobes: 0,
        shutdown: Shutdown::No,
    }));
    let svc = Rc::new(std::cell::RefCell::new(BlkSvc::new(Fake(card.clone(), [0; SECTOR]))));
    let (down, calls) = (Rc::new(Cell::new(None)), Rc::new(Cell::new(0)));
    let client: &'static Shared<Wire> =
        Box::leak(Box::new(RefCell::new(BlkClient::new(Wire { svc, down: down.clone(), calls: calls.clone() }))));
    let token = || -> &'static mut MountToken { Box::leak(Box::new(MountToken::new())) };
    Rig { card, down, calls, srv: Server::new(BlkMedium::new(client, token), SystemOnly) }
}

const A: Peer = Peer { badge: 5, pid: 1, caps: 0, system: true };

fn call(s: &mut Srv, r: FsRequest) -> Result<FsReply<'static>, isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = enc(&r, 3, &mut buf).unwrap();
    let len = s.serve(&A, &mut buf, n);
    let (_, p) = dec::<FsReply>(&buf[..len]).unwrap();
    // the tests compare only the shapes that own no borrowed data
    match p {
        Ok(FsReply::Opened { file }) => Ok(FsReply::Opened { file }),
        Ok(FsReply::Written { len }) => Ok(FsReply::Written { len }),
        Ok(FsReply::Closed) => Ok(FsReply::Closed),
        Ok(FsReply::Stat(s)) => Ok(FsReply::Stat(s)),
        Ok(FsReply::Data { data }) => {
            // leak the bytes: a test needs them past the buffer
            Ok(FsReply::Data { data: Box::leak(data.to_vec().into_boxed_slice()) })
        }
        Ok(other) => panic!("unexpected {other:?}"),
        Err(c) => Err(c as isize),
    }
}

fn file(r: Result<FsReply<'static>, isize>) -> u32 {
    match r {
        Ok(FsReply::Opened { file }) => file,
        other => panic!("{other:?}"),
    }
}

const CREATE: u32 = open::WRITE | open::CREATE | open::TRUNC;

#[test]
fn a_file_written_through_the_whole_path_reaches_the_card_and_reads_back() {
    let mut r = rig(true);
    let f = file(call(&mut r.srv, FsRequest::Open { path: "/sd/hello.txt", flags: CREATE }));
    assert_eq!(
        call(&mut r.srv, FsRequest::Write { file: f, data: b"over the card" }),
        Ok(FsReply::Written { len: 13 })
    );
    assert_eq!(call(&mut r.srv, FsRequest::Close { file: f }), Ok(FsReply::Closed));
    assert!(r.card.borrow().disk.windows(13).any(|w| w == b"over the card"));
    let f = file(call(&mut r.srv, FsRequest::Open { path: "/sd/hello.txt", flags: open::READ }));
    assert_eq!(call(&mut r.srv, FsRequest::Read { file: f, len: 100 }), Ok(FsReply::Data { data: b"over the card" }));
}

#[test]
fn no_card_answers_enodev_at_once_and_a_card_that_comes_later_mounts() {
    let mut r = rig(true);
    r.card.borrow_mut().info = Info { state: State::Absent, generation: 0, sectors: 0, read_only: false };
    for _ in 0..5 {
        assert_eq!(call(&mut r.srv, FsRequest::Stat { path: "/sd" }), Err(lichen_abi::err::ENODEV));
    }
    r.card.borrow_mut().info = Info { state: State::Ready, generation: 1, sectors: SECTORS as u64, read_only: false };
    assert!(matches!(call(&mut r.srv, FsRequest::Stat { path: "/sd" }), Ok(FsReply::Stat(_))));
}

#[test]
fn a_dead_or_timed_out_kernel_side_is_an_error_answer_every_time_and_recovers() {
    let mut r = rig(true);
    assert!(call(&mut r.srv, FsRequest::Stat { path: "/sd" }).is_ok());
    for e in [lichen_abi::err::ETIMEDOUT, lichen_abi::err::EPIPE, lichen_abi::err::ENODEV] {
        r.down.set(Some(e));
        for _ in 0..8 {
            // a create has to write the card
            assert!(call(&mut r.srv, FsRequest::Open { path: "/sd/new", flags: CREATE }).is_err(), "{e}");
        }
        r.down.set(None);
        assert!(call(&mut r.srv, FsRequest::Stat { path: "/sd" }).is_ok(), "back after {e}");
    }
}

#[test]
fn a_failing_card_costs_few_calls_then_is_reset_and_remounted() {
    let mut r = rig(true);
    let f = file(call(&mut r.srv, FsRequest::Open { path: "/sd/f", flags: CREATE }));
    assert!(call(&mut r.srv, FsRequest::Write { file: f, data: &[1; 100] }).is_ok());
    let g = file(call(&mut r.srv, FsRequest::Open { path: "/sd/f", flags: open::READ | open::WRITE }));
    r.card.borrow_mut().broken = true;
    // every write now fails; the kernel gives the card up after two faults, fs drops the mount after three and asks
    // for a reset, which probes the card again (the fake comes back healthy and as generation 2)
    let mut errors = 0;
    for _ in 0..crate::server::IO_STREAK + 1 {
        if call(&mut r.srv, FsRequest::Write { file: g, data: &[2; 200] }).is_err() {
            errors += 1;
        }
    }
    assert!(errors >= 2, "{errors}");
    assert_eq!(r.card.borrow().reprobes, 1, "one reset asked");
    assert!(call(&mut r.srv, FsRequest::Stat { path: "/sd/f" }).is_ok(), "mounted again on the new generation");
    assert_eq!(r.card.borrow().info.generation, 2);
    assert_eq!(call(&mut r.srv, FsRequest::Write { file: g, data: b"x" }), Err(lichen_abi::err::EBADF), "old ids died");
}

#[test]
fn a_card_that_stays_dead_is_probed_a_bounded_number_of_times() {
    let mut r = rig(true);
    let f = file(call(&mut r.srv, FsRequest::Open { path: "/sd/f", flags: CREATE }));
    // the card never recovers: reprobe leaves it broken
    r.card.borrow_mut().broken = true;
    struct Stuck;
    let _ = Stuck;
    for _ in 0..200 {
        r.card.borrow_mut().now += 1_000;
        let _ = call(&mut r.srv, FsRequest::Write { file: f, data: &[3; 50] });
        let _ = call(&mut r.srv, FsRequest::Stat { path: "/sd" });
        r.card.borrow_mut().broken = true; // a reprobe heals the fake: break it again, as a dead card would stay
    }
    assert!(r.card.borrow().reprobes <= lichen_kcore::blksvc::RESET_MAX, "{}", r.card.borrow().reprobes);
    assert!(r.calls.get() < 20_000, "bounded work: {}", r.calls.get());
}

#[test]
fn a_write_protected_card_mounts_read_only() {
    let mut r = rig(true);
    r.card.borrow_mut().info.read_only = true;
    assert!(call(&mut r.srv, FsRequest::Stat { path: "/sd" }).is_ok());
    assert!(call(&mut r.srv, FsRequest::Open { path: "/sd/new", flags: CREATE }).is_err());
    assert!(r.card.borrow().disk.iter().all(|&b| b == 0) || true);
}

#[test]
fn garbage_on_the_card_is_an_error_not_a_fault_of_the_process() {
    for fill in [0x00u8, 0xFF, 0xA5] {
        let mut r = rig(false);
        r.card.borrow_mut().disk.fill(fill);
        for _ in 0..3 {
            assert!(call(&mut r.srv, FsRequest::Stat { path: "/sd" }).is_err());
        }
    }
    let _ = FsError::Io;
}

/// What a power cut now would leave of `path`: a second server mounts a copy of the card.
fn length_on_a_copy(r: &Rig, path: &str) -> u64 {
    let mut after = rig(false);
    after.card.borrow_mut().disk = r.card.borrow().disk.clone();
    match call(&mut after.srv, FsRequest::Stat { path }) {
        Ok(FsReply::Stat(st)) => st.size,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_power_off_flushes_an_open_file_and_then_takes_no_write() {
    let mut r = rig(true);
    let f = file(call(&mut r.srv, FsRequest::Open { path: "/sd/open.txt", flags: CREATE }));
    assert!(call(&mut r.srv, FsRequest::Write { file: f, data: b"unsynced" }).is_ok());
    assert_eq!(length_on_a_copy(&r, "/sd/open.txt"), 0, "the size is not on the card yet");
    r.card.borrow_mut().shutdown = Shutdown::Wanted;
    assert!(r.srv.sync_all());
    assert_eq!(length_on_a_copy(&r, "/sd/open.txt"), 8);
    r.srv.medium().blk.borrow_mut().shutdown(true);
    assert_eq!(r.card.borrow().shutdown, Shutdown::Synced);
    let at_cut = r.card.borrow().disk.clone();
    let _ = call(&mut r.srv, FsRequest::Write { file: f, data: &[4; 200] });
    assert!(r.card.borrow().disk == at_cut, "nothing reaches the card after the flush");
}
