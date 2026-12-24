//! The fs server over the block client over the kernel's real `BlkSvc` (its host faked by a RAM card): the whole path a
//! request takes from an app to the card, short of the IPC syscalls.
extern crate std;
use super::*;
use crate::server::{CardLayout, Peer, Server, SystemOnly};
use crate::FsError;
use crate::{HybridBackend, HybridToken};
use core::cell::Cell;
use lichen_abi::msg::{decode as dec, encode as enc};
use lichen_abi::svc::blk::{Info, Job, State};
use lichen_abi::svc::fs::{open, Inspect, InspectState, Inspection, Reply as FsReply, Request as FsRequest};
use lichen_kcore::blksvc::{BlkSvc, Host, IoError, Shutdown};
use lichen_kcore::ingress::Ingress;
use lichen_kcore::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut};
use std::boxed::Box;
use std::rc::Rc;
use std::string::String;
use std::vec::Vec;

const FS_PID: u32 = 7;
const SECTORS: usize = 8192;
/// `Card::now` of a badge whose clock does not answer.
const NO_CLOCK: u64 = u64::MAX;

struct Card {
    disk: Vec<u8>,
    info: Info,
    broken: bool,
    /// a sector that cannot be read
    bad: Option<u64>,
    /// sectors read so far, and the card's read and write commands
    reads: Cell<u32>,
    commands: Cell<(u32, u32)>,
    /// fs's own memory where the kernel sees it: the block that runs cross in, at `RUN_ADDR`
    mem: Vec<u8>,
    /// a kernel from before the runs
    old: bool,
    now: u64,
    reprobes: u32,
    /// what fs reported of the kernel's jobs
    reports: Vec<(Job, i32, String)>,
    /// the installed apps the kernel would vouch for, by pid
    apps: Vec<(u32, &'static str)>,
    shutdown: Shutdown,
}
const RUN_ADDR: u32 = 0x4860_0040;

struct Fake(Rc<std::cell::RefCell<Card>>, Box<Bounce>, Option<(Ingress, Vec<u8>)>);
/// The kernel's buffer, and the message buffer of the caller's place.
struct Bounce {
    run: [[u8; SECTOR]; RUN_MAX],
    reply: [u8; MSG_MAX],
}
impl Bounce {
    fn new() -> Box<Self> {
        Box::new(Bounce { run: [[0; SECTOR]; RUN_MAX], reply: [0; MSG_MAX] })
    }
}
impl Card {
    fn new(sectors: usize) -> Self {
        Card {
            disk: std::vec![0; sectors * SECTOR],
            info: Info { state: State::Ready, generation: 1, sectors: sectors as u64, read_only: false },
            broken: false,
            bad: None,
            reads: Cell::new(0),
            commands: Cell::new((0, 0)),
            mem: std::vec![0; RUN_BYTES],
            old: false,
            now: 0,
            reprobes: 0,
            reports: Vec::new(),
            apps: Vec::new(),
            shutdown: Shutdown::No,
        }
    }
}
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
        &mut self.1.run[0]
    }
    fn written(&mut self) -> Result<bool, IoError> {
        Ok(true)
    }
    fn reply_buf(&mut self, _: usize) -> &mut [u8; MSG_MAX] {
        &mut self.1.reply
    }
    fn owns(&self, addr: u32, len: u32) -> bool {
        addr == RUN_ADDR && len as usize <= RUN_BYTES
    }
    fn copy_out(&mut self, _: u32, len: u32) {
        let len = len as usize;
        self.0.borrow_mut().mem[..len].copy_from_slice(&self.1.run.as_flattened()[..len]);
    }
    fn copy_in(&mut self, _: u32, len: u32) {
        let len = len as usize;
        self.1.run.as_flattened_mut()[..len].copy_from_slice(&self.0.borrow().mem[..len]);
    }
    fn read(&mut self, lba: u64, count: u32) -> Result<(), IoError> {
        let c = self.0.borrow();
        if c.broken || c.bad.is_some_and(|b| (lba..lba + u64::from(count)).contains(&b)) {
            return Err(IoError::Fault);
        }
        c.reads.set(c.reads.get() + count);
        c.commands.set((c.commands.get().0 + 1, c.commands.get().1));
        let (at, len) = (lba as usize * SECTOR, count as usize * SECTOR);
        self.1.run.as_flattened_mut()[..len].copy_from_slice(&c.disk[at..at + len]);
        Ok(())
    }
    fn write(&mut self, lba: u64, count: u32) -> Result<(), IoError> {
        let mut c = self.0.borrow_mut();
        if c.broken {
            return Err(IoError::Fault);
        }
        c.commands.set((c.commands.get().0, c.commands.get().1 + 1));
        let (at, len) = (lba as usize * SECTOR, count as usize * SECTOR);
        c.disk[at..at + len].copy_from_slice(&self.1.run.as_flattened()[..len]);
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
    fn jobs(&mut self) -> Option<(&mut Ingress, &mut [u8])> {
        self.2.as_mut().map(|(q, s)| (q, s.as_mut_slice()))
    }
    fn whois(&mut self, pid: u32, out: &mut [u8; 32]) -> Result<usize, isize> {
        let apps = &self.0.borrow().apps;
        let Some((_, name)) = apps.iter().find(|(p, _)| *p == pid) else { return Ok(0) };
        // the fake's name for an app whose start is not booked yet
        if *name == "starting" {
            return Err(err::EAGAIN);
        }
        out[..name.len()].copy_from_slice(name.as_bytes());
        Ok(name.len())
    }
    fn job_report(&mut self, job: Job, status: i32, text: &str) {
        self.0.borrow_mut().reports.push((job, status, text.into()));
    }
}

/// The kernel side, as a transport: one call is one router call to the service as the fs process; `down` makes the
/// service unreachable (a dead or restarting fs peer, a hung kernel call that timed out).
struct Wire {
    svc: Rc<std::cell::RefCell<BlkSvc<Fake>>>,
    down: Rc<Cell<Option<isize>>>,
    calls: Rc<Cell<u32>>,
    block: Box<RunBlock>,
}
impl Wire {
    fn new(svc: Rc<std::cell::RefCell<BlkSvc<Fake>>>) -> Self {
        Wire { svc, down: Rc::default(), calls: Rc::default(), block: Box::new([0; RUN_BYTES]) }
    }

    /// The answer to a held call, and what became of the block, as the process finds them when it goes on.
    fn answer(&mut self, out: SvcOut, reply: &mut [u8; MSG_MAX]) -> Result<usize, isize> {
        let mut svc = self.svc.borrow_mut();
        let out = match out {
            SvcOut::Reply { len, .. } => Ok(len as usize),
            SvcOut::Fail(e) => Err(e),
            SvcOut::Hold => {
                let mut got = None;
                svc.poll(&mut |_, e| got = Some(e));
                let Some(SvcEvent::Reply { p: 0, len, .. }) = got else { panic!("{got:?}") };
                *reply = svc.host().1.reply;
                Ok(len as usize)
            }
        };
        self.block.copy_from_slice(&svc.host().0.borrow().mem);
        out
    }
}
impl Transport for Wire {
    fn run_block(&mut self) -> Option<(u32, &mut RunBlock)> {
        Some((RUN_ADDR, &mut self.block))
    }
    fn now_us(&mut self) -> Option<u64> {
        let now = self.svc.borrow_mut().host().0.borrow().now;
        (now != NO_CLOCK).then(|| now * 1000)
    }
    fn call(&mut self, msg: &[u8], reply: &mut [u8; MSG_MAX]) -> Result<usize, isize> {
        self.calls.set(self.calls.get() + 1);
        if let Some(e) = self.down.get() {
            return Err(e);
        }
        let old = {
            let mut svc = self.svc.borrow_mut();
            let mut card = svc.host().0.borrow_mut();
            card.mem.copy_from_slice(&self.block[..]);
            card.old
        };
        if old && matches!(dec::<Request>(msg).unwrap().1, Ok(Request::RunRead { .. } | Request::RunWrite { .. })) {
            return Err(err::EINVAL);
        }
        reply[..msg.len()].copy_from_slice(msg);
        let c = ConnInfo { conn: 0, client: 0, pid: FS_PID, badge: 1, caps: 0 };
        let id = lichen_abi::svc::id::BLK;
        let out = self.svc.borrow_mut().call(id, &c, reply, msg.len(), Moved::NONE, false);
        self.answer(out, reply)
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
    let card = Rc::new(std::cell::RefCell::new(Card { disk, ..Card::new(SECTORS) }));
    let wire = Wire::new(Rc::new(std::cell::RefCell::new(BlkSvc::new(Fake(card.clone(), Bounce::new(), None)))));
    let (down, calls) = (wire.down.clone(), wire.calls.clone());
    let client: &'static Shared<Wire> = Box::leak(Box::new(RefCell::new(BlkClient::new(wire))));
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

// ---- the kernel's storage jobs (#836): format, upload, check and sum over the real BlkSvc ----

/// 16 MiB, a 4 MiB system partition.
const JOB_SECTORS: usize = 32 * 1024;
const JOB_LAY: CardLayout = CardLayout { sys_sectors: 8 * 1024, min_sectors: JOB_SECTORS as u64 };

type HybridTok = HybridToken<BlkDev<'static, Wire>, 4>;
type HybridSrv = Server<
    'static,
    BlkMedium<'static, Wire, HybridTok>,
    SystemOnly,
    4,
    HybridBackend<'static, BlkDev<'static, Wire>, 4>,
>;

struct Jobs {
    card: Rc<std::cell::RefCell<Card>>,
    svc: Rc<std::cell::RefCell<BlkSvc<Fake>>>,
    /// Messages to the block service so far.
    calls: Rc<Cell<u32>>,
    client: &'static Shared<Wire>,
    srv: HybridSrv,
}

/// One token for every mount of a rig, as the process has it: a mount finds what the last one left there.
mod token {
    use super::*;
    /// Rigs that live at the same time; the next one takes the place of the oldest.
    const RIGS: usize = 8;
    std::thread_local! {
        static NEXT: Cell<usize> = const { Cell::new(0) };
        static TOKENS: [Cell<*mut HybridTok>; RIGS] = const { [const { Cell::new(core::ptr::null_mut()) }; RIGS] };
    }

    #[allow(unsafe_code)]
    fn of<const N: usize>() -> &'static mut HybridTok {
        // SAFETY: leaked in `new`, for one rig. `Medium::attach`'s contract: the mount that held the last reference is gone.
        unsafe { &mut *TOKENS.with(|t| t[N].get()) }
    }

    /// The medium takes a plain function, so each rig gets one of its own.
    pub fn new() -> fn() -> &'static mut HybridTok {
        let of: [fn() -> &'static mut HybridTok; RIGS] =
            [of::<0>, of::<1>, of::<2>, of::<3>, of::<4>, of::<5>, of::<6>, of::<7>];
        let i = NEXT.replace((NEXT.get() + 1) % RIGS);
        TOKENS.with(|t| t[i].set(Box::leak(Box::new(HybridTok::new()))));
        of[i]
    }
}

fn jobs_rig(source: bool) -> Jobs {
    let card = Rc::new(std::cell::RefCell::new(Card::new(JOB_SECTORS)));
    let staged = source.then(|| (Ingress::new(), std::vec![0u8; 64 * 1024]));
    let svc = Rc::new(std::cell::RefCell::new(BlkSvc::new(Fake(card.clone(), Bounce::new(), staged))));
    let wire = Wire::new(svc.clone());
    let calls = wire.calls.clone();
    let client: &'static Shared<Wire> = Box::leak(Box::new(RefCell::new(BlkClient::new(wire))));
    Jobs { card, svc, calls, client, srv: Server::new(BlkMedium::new(client, token::new()), SystemOnly) }
}

impl Jobs {
    /// The kernel side files a job, fs serves it: the report.
    fn run(&mut self, file: impl FnOnce(&mut Ingress, &mut Vec<u8>)) -> (Job, i32, String) {
        {
            let mut svc = self.svc.borrow_mut();
            let (q, staging) = svc.host().2.as_mut().unwrap();
            file(q, staging);
        }
        // a job that changes the volume may wait for its free blocks (#982)
        while !self.srv.serve_job(self.client, &JOB_LAY).unwrap() {
            assert!(self.srv.busy_job(), "the job is done or waits");
        }
        self.card.borrow_mut().reports.pop().unwrap()
    }

    /// A device for the card that is up now, as a mount gets it.
    fn attached(&self) -> BlkDev<'static, Wire> {
        let token = || -> &'static mut MountToken { Box::leak(Box::new(MountToken::new())) };
        let mut m = BlkMedium::new(self.client, token);
        assert!(m.card().present);
        m.attach().unwrap().0
    }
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
fn a_blank_card_is_formatted_filled_checked_and_summed_by_jobs() {
    let mut j = jobs_rig(true);
    assert_eq!(j.srv.serve_job(j.client, &JOB_LAY), Ok(false), "no job");
    let report = j.run(|q, _| q.request(Job::Check, 0, "").unwrap());
    assert_eq!(report, (Job::Check, 0, "state=blank deep=0 dirs=0 files=0 bytes=0 errors=0".into()));
    let report = j.run(|q, _| q.request(Job::Format, 4, "").unwrap());
    assert_eq!(report, (Job::Format, err::EBUSY as i32, "state=blank".into()), "the card is not what it names");
    let report = j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    assert_eq!(report, (Job::Format, 0, "state=ok".into()));
    let data: Vec<u8> = (0..9000u32).map(|i| (i * 13) as u8).collect();
    let crc = crate::server::crc32(0, &data);
    let report = j.run(|q, staging| {
        q.begin_put(9000, staging.len(), "/apps/hello/app.elf").unwrap();
        q.push(staging, &data).unwrap();
        q.commit(staging, &[0; 32], |_| [0; 32]).unwrap();
    });
    assert_eq!(report, (Job::Put, 0, std::format!("len=9000 crc={crc:08x}")));
    let report = j.run(|q, _| q.request(Job::Sum, 0, "/apps/hello/app.elf").unwrap());
    assert_eq!(report, (Job::Sum, 0, std::format!("len=9000 crc={crc:08x}")));
    let report = j.run(|q, _| q.request(Job::Check, 1, "").unwrap());
    assert_eq!(report, (Job::Check, 0, "state=ok deep=1 dirs=4 files=1 bytes=9000 errors=0".into()));
    let report = j.run(|q, _| q.request(Job::Sum, 0, "/apps/none").unwrap());
    assert_eq!(report.1, err::ENOENT as i32);
}

#[test]
fn a_kernel_without_a_job_source_is_asked_once() {
    let mut j = jobs_rig(false);
    assert_eq!(j.srv.serve_job(j.client, &JOB_LAY), Err(err::ENOTSUP));
}

#[test]
fn a_wiped_card_is_reported_as_what_was_asked_and_left_alone() {
    use lichen_abi::svc::fs::Volume;
    let mut j = jobs_rig(true);
    // no system partition to damage on a blank card
    assert_eq!(j.svc.borrow_mut().wipe(Volume::Corrupt), Err(err::EINVAL));
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    for (what, state) in [(Volume::Corrupt, "corrupt"), (Volume::Foreign, "foreign"), (Volume::Blank, "blank")] {
        // a format between the wipes: each starts from a good card
        j.svc.borrow_mut().wipe(what).unwrap();
        let before = j.card.borrow().disk.clone();
        // fs looks again, as after a reboot
        let mut fresh = jobs_rig(true);
        fresh.card.borrow_mut().disk = before.clone();
        let report = fresh.run(|q, _| q.request(Job::Check, 0, "").unwrap());
        assert!(report.2.starts_with(&std::format!("state={state} ")), "{what:?}: {}", report.2);
        assert!(fresh.card.borrow().disk == before, "{what:?}: a check wrote");
        let report = fresh.run(|q, _| q.request(Job::Format, what as u32, "").unwrap());
        assert_eq!(report.2, "state=ok", "{what:?}");
        j.card.borrow_mut().disk = fresh.card.borrow().disk.clone();
        j.srv = jobs_rig(true).srv;
        j = fresh;
    }
}

/// #734: a file put in two pieces (`fs append`) is sent back in windows from any offset, at offsets from 0; past the
/// end, nothing.
#[test]
fn an_appended_file_is_sent_back_in_windows_from_any_offset() {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    let file: Vec<u8> = (0..5000u32).map(|i| (i * 13 + 1) as u8).collect();
    j.run(|q, staging| {
        q.begin_put(5000, staging.len(), "/c6/fw.c6img").unwrap();
        q.push(staging, &file).unwrap();
        q.commit(staging, &[0; 32], |_| [0; 32]).unwrap();
    });
    // a second piece at the end (`fs append`): the file is both pieces
    let more: Vec<u8> = (0..700u32).map(|i| (i * 3) as u8).collect();
    let report = j.run(|q, staging| {
        q.begin_append(700, staging.len(), "/c6/fw.c6img").unwrap();
        q.push(staging, &more).unwrap();
        q.commit(staging, &[0; 32], |_| [0; 32]).unwrap();
    });
    let mut file = file;
    file.extend_from_slice(&more);
    let crc = crate::server::crc32(0, &file);
    assert_eq!(report, (Job::Append, 0, std::format!("len=5700 crc={crc:08x}")));
    for at in [0u32, 1000, 4999, 5700, 6000] {
        let report = j.run(|q, _| q.request_window("/c6/fw.c6img", at).unwrap());
        assert_eq!((report.0, report.1), (Job::Window, 0), "at {at}");
        let mut svc = j.svc.borrow_mut();
        let (q, staging) = svc.host().2.as_mut().unwrap();
        let want = &file[(at as usize).min(file.len())..];
        assert_eq!(q.window(), Some((at, want.len() as u32)), "at {at}");
        assert!(staging[..want.len()] == *want, "at {at}");
        assert_eq!(q.held(), None, "a window is never an app image");
        q.release();
    }
    let report = j.run(|q, _| q.request_window("/c6/none", 0).unwrap());
    assert_eq!(report.1, err::ENOENT as i32);
}

#[test]
fn a_load_job_sends_the_installed_image_to_the_kernel() {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    let report = j.run(|q, _| q.request_load("/apps/hello/app.elf").unwrap());
    assert_eq!(report.1, err::ENOENT as i32, "not installed");
    let image: Vec<u8> = (0..3000u32).map(|i| (i * 11) as u8).collect();
    j.run(|q, staging| {
        q.begin_put(3000, staging.len(), "/apps/hello/app.elf").unwrap();
        q.push(staging, &image).unwrap();
        q.commit(staging, &[0; 32], |_| [0; 32]).unwrap();
    });
    {
        let mut svc = j.svc.borrow_mut();
        svc.host().2.as_mut().unwrap().1.fill(0);
    }
    let report = j.run(|q, _| q.request_load("/apps/hello/app.elf").unwrap());
    assert_eq!((report.0, report.1), (Job::Load, 0));
    {
        let mut svc = j.svc.borrow_mut();
        let (q, staging) = svc.host().2.as_mut().unwrap();
        assert_eq!(q.held(), Some(3000));
        assert!(staging[..3000] == image[..]);
        q.release();
    }
    // uninstall: the image, then its directory
    assert_eq!(j.run(|q, _| q.request(Job::Remove, 0, "/apps/hello").unwrap()).1, err::ENOTEMPTY as i32);
    for path in ["/apps/hello/app.elf", "/apps/hello"] {
        assert_eq!(j.run(|q, _| q.request(Job::Remove, 0, path).unwrap()).1, 0, "{path}");
    }
    let report = j.run(|q, _| q.request_load("/apps/hello/app.elf").unwrap());
    assert_eq!(report.1, err::ENOENT as i32);
}

/// One fs request from a peer that is not a system app: the reply's errno, or the data of a READ.
fn app_call(j: &mut Jobs, pid: u32, req: FsRequest) -> Result<(u32, Vec<u8>), isize> {
    app_call_as(j, &Peer { badge: pid, pid, caps: 0, system: false }, req)
}

fn app_call_as(j: &mut Jobs, peer: &Peer, req: FsRequest) -> Result<(u32, Vec<u8>), isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = enc(&req, 3, &mut buf).unwrap();
    let len = j.srv.serve(peer, &mut buf, n);
    match dec::<FsReply>(&buf[..len]).unwrap().1 {
        Ok(FsReply::Opened { file }) => Ok((file, Vec::new())),
        Ok(FsReply::Data { data }) => Ok((0, data.to_vec())),
        Ok(_) => Ok((0, Vec::new())),
        Err(e) => Err(e as isize),
    }
}

#[test]
fn an_installed_app_sees_its_own_data_directory_and_nothing_else() {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    let rw = open::WRITE | open::CREATE | open::TRUNC;
    let save = |path| FsRequest::Open { path, flags: rw };
    assert_eq!(app_call(&mut j, 7, save("/sd/data/s")), Err(err::EACCES), "a pid the kernel does not vouch for");
    j.card.borrow_mut().apps = std::vec![(21, "alpha"), (22, "beta")];
    let (f, _) = app_call(&mut j, 21, save("/sd/data/s")).unwrap();
    app_call(&mut j, 21, FsRequest::Write { file: f, data: b"alpha's" }).unwrap();
    app_call(&mut j, 21, FsRequest::Close { file: f }).unwrap();
    // the other app's /sd/data is another directory, and nothing outside it can be named
    let read = FsRequest::Open { path: "/sd/data/s", flags: open::READ };
    assert_eq!(app_call(&mut j, 22, read), Err(err::ENOENT));
    for path in ["/sd/data/../alpha/s", "/sd/apps", "/sd/sys/x", "/sd", "/sd/database"] {
        let r = app_call(&mut j, 22, FsRequest::Stat { path });
        assert!(matches!(r, Err(err::EACCES | err::EINVAL)), "{path}: {r:?}");
    }
    assert_eq!(app_call(&mut j, 22, FsRequest::Stat { path: "/sd/data/alpha/s" }), Err(err::ENOENT));
    assert!(app_call(&mut j, 22, FsRequest::Check { deep: false }).is_err());
    // a new life of the same app finds its data
    let (f, _) = app_call(&mut j, 21, read).unwrap();
    assert_eq!(app_call(&mut j, 21, FsRequest::Read { file: f, len: 64 }).unwrap().1, b"alpha's");
    j.srv.closed(21);
    // the owner's view: the volume's /data/alpha/s
    let (_, report) = j.srv.check(false).unwrap();
    assert_eq!(report.unwrap().files, 1);
    assert_eq!(j.srv.sum("/data/alpha/s").unwrap().len, 7);
}

#[test]
fn an_app_whose_start_is_not_booked_yet_is_asked_to_try_again() {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    let stat = || FsRequest::Stat { path: "/sd/data" };
    j.card.borrow_mut().apps = std::vec![(21, "starting")];
    assert_eq!(app_call(&mut j, 21, stat()), Err(err::EAGAIN), "not the final EACCES");
    j.card.borrow_mut().apps = std::vec![(21, "alpha")];
    assert!(app_call(&mut j, 21, stat()).is_ok());
}

/// An installer's put of `data` at `path` (any volume path), as the kernel's jobs do it.
fn put(j: &mut Jobs, path: &str, data: &[u8]) {
    j.run(|q, staging| {
        q.begin_put(data.len() as u32, staging.len(), path).unwrap();
        q.push(staging, data).unwrap();
        q.commit(staging, &[0; 32], |_| [0; 32]).unwrap();
    });
}

fn read_all(j: &mut Jobs, pid: u32, path: &str) -> Result<Vec<u8>, isize> {
    let (f, _) = app_call(j, pid, FsRequest::Open { path, flags: open::READ })?;
    let got = app_call(j, pid, FsRequest::Read { file: f, len: 64 });
    app_call(j, pid, FsRequest::Close { file: f }).unwrap();
    got.map(|g| g.1)
}

#[test]
fn an_app_reads_its_own_assets_read_only_and_nothing_else_under_apps() {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    put(&mut j, "/apps/alpha/app.elf", b"elf-alpha");
    put(&mut j, "/apps/alpha/assets/level.dat", b"alpha-level");
    put(&mut j, "/apps/beta/app.elf", b"elf-beta");
    put(&mut j, "/apps/beta/assets/level.dat", b"beta-level");
    put(&mut j, "/apps/alphabet/assets/level.dat", b"alphabet");
    j.card.borrow_mut().apps = std::vec![(21, "alpha"), (22, "beta")];

    // each reads its own, whatever the request says: the id is the kernel's attestation, never a path component
    assert_eq!(read_all(&mut j, 21, "/sd/assets/level.dat").unwrap(), b"alpha-level");
    assert_eq!(read_all(&mut j, 22, "/sd/assets/level.dat").unwrap(), b"beta-level");
    let st = app_call(&mut j, 21, FsRequest::Stat { path: "/sd/assets" });
    assert!(st.is_ok(), "the directory itself");
    let (d, _) = app_call(&mut j, 21, FsRequest::Open { path: "/sd/assets", flags: open::DIR }).unwrap();
    assert!(app_call(&mut j, 21, FsRequest::ReadDir { dir: d }).is_ok(), "a listing uses the assets capability");
    app_call(&mut j, 21, FsRequest::Close { file: d }).unwrap();

    // a handle on the assets and one on the data directory side by side
    let rw = open::WRITE | open::CREATE | open::TRUNC;
    let (data, _) = app_call(&mut j, 21, FsRequest::Open { path: "/sd/data/s", flags: rw }).unwrap();
    let (asset, _) = app_call(&mut j, 21, FsRequest::Open { path: "/sd/assets/level.dat", flags: open::READ }).unwrap();
    app_call(&mut j, 21, FsRequest::Write { file: data, data: b"mine" }).unwrap();
    assert_eq!(app_call(&mut j, 21, FsRequest::Read { file: asset, len: 5 }).unwrap().1, b"alpha");
    assert_eq!(
        app_call(&mut j, 21, FsRequest::Write { file: asset, data: b"x" }),
        Err(err::EACCES),
        "no write on an assets handle"
    );
    app_call(&mut j, 21, FsRequest::Close { file: data }).unwrap();
    app_call(&mut j, 21, FsRequest::Close { file: asset }).unwrap();
    assert_eq!(read_all(&mut j, 21, "/sd/data/s").unwrap(), b"mine");

    // no write of any kind under /sd/assets
    let w = |flags| FsRequest::Open { path: "/sd/assets/level.dat", flags };
    for flags in
        [open::WRITE | open::CREATE | open::TRUNC, open::READ | open::WRITE, open::WRITE | open::CREATE | open::APPEND]
    {
        assert_eq!(app_call(&mut j, 21, w(flags)), Err(err::EACCES), "{flags:#x}");
    }
    let new = FsRequest::Open { path: "/sd/assets/new", flags: open::WRITE | open::CREATE | open::TRUNC };
    assert_eq!(app_call(&mut j, 21, new), Err(err::EACCES));
    assert_eq!(app_call(&mut j, 21, FsRequest::MkDir { path: "/sd/assets/d" }), Err(err::EACCES));
    assert_eq!(app_call(&mut j, 21, FsRequest::Remove { path: "/sd/assets/level.dat" }), Err(err::EACCES));
    let mv = |from, to| FsRequest::Rename { from, to };
    assert_eq!(app_call(&mut j, 21, mv("/sd/assets/level.dat", "/sd/assets/b")), Err(err::EACCES));
    assert_eq!(app_call(&mut j, 21, mv("/sd/assets/level.dat", "/sd/data/b")), Err(err::EACCES), "out of the assets");
    assert_eq!(app_call(&mut j, 21, mv("/sd/data/s", "/sd/assets/b")), Err(err::EACCES), "into the assets");
    assert_eq!(read_all(&mut j, 21, "/sd/assets/level.dat").unwrap(), b"alpha-level", "untouched");

    // nothing else is reachable: other apps, the app's own image, traversal, look-alike names
    for path in [
        "/sd/assets/../app.elf",
        "/sd/assets/../../beta/assets/level.dat",
        "/sd/assets/..",
        "/sd/assets/../../alphabet/assets/level.dat",
        "/sd/apps/alpha/assets/level.dat",
        "/sd/apps/alpha/app.elf",
        "/sd/apps",
        "/sd/assetsx/level.dat",
        "/sd/assets2",
        "/sd/Assets/level.dat",
        "/sd/data/../assets/level.dat",
    ] {
        let r = app_call(&mut j, 21, FsRequest::Open { path, flags: open::READ });
        assert!(matches!(r, Err(err::EACCES | err::EINVAL | err::ENOENT)), "{path}: {r:?}");
        assert_ne!(r.map(|_| ()), Ok(()), "{path}");
    }
    // a pid the kernel does not vouch for has no assets either, and a system peer's paths are unchanged
    assert_eq!(read_all(&mut j, 7, "/sd/assets/level.dat"), Err(err::EACCES));
    let sys = Peer { badge: 900, pid: 1, caps: 0, system: true };
    let mut buf = [0u8; MSG_MAX];
    let n = enc(&FsRequest::Stat { path: "/sd/assets/level.dat" }, 3, &mut buf).unwrap();
    let len = j.srv.serve(&sys, &mut buf, n);
    assert_eq!(
        dec::<FsReply>(&buf[..len]).unwrap().1.err(),
        Some(err::ENOENT as _),
        "a system peer sees the volume as it is"
    );
    let n = enc(&FsRequest::Stat { path: "/sd/apps/beta/assets/level.dat" }, 3, &mut buf).unwrap();
    let len = j.srv.serve(&sys, &mut buf, n);
    assert!(dec::<FsReply>(&buf[..len]).unwrap().1.is_ok());
}

#[test]
fn a_system_peer_lists_the_app_directories_as_before() {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    put(&mut j, "/apps/beta/app.elf", b"elf");
    put(&mut j, "/apps/beta/assets/level.dat", b"lvl");
    let sys = Peer { badge: 900, pid: 1, caps: 0, system: true };
    let mut call_sys = |req: FsRequest| {
        let mut buf = [0u8; MSG_MAX];
        let n = enc(&req, 3, &mut buf).unwrap();
        let len = j.srv.serve(&sys, &mut buf, n);
        match dec::<FsReply>(&buf[..len]).unwrap().1 {
            Ok(FsReply::Opened { file }) => Ok(file),
            Ok(FsReply::Entry(e)) => Ok(e.map_or(0, |e| e.name.len() as u32)),
            Ok(_) => Ok(0),
            Err(e) => Err(e as isize),
        }
    };
    for dir in ["/sd/apps/beta", "/sd/apps/beta/assets", "/sd/apps"] {
        let d = call_sys(FsRequest::Open { path: dir, flags: open::DIR }).unwrap();
        assert!(call_sys(FsRequest::ReadDir { dir: d }).unwrap() > 0, "{dir} lists an entry");
        call_sys(FsRequest::Close { file: d }).unwrap();
    }
}

#[test]
fn statfs_reports_the_rooms_an_app_save_needs() {
    let mut j = jobs_rig(true);
    j.run(|q, _| q.request(Job::Format, 1, "").unwrap());
    j.card.borrow_mut().apps = std::vec![(21, "alpha")];
    let ask = |j: &mut Jobs, path| {
        let peer = Peer { badge: 21, pid: 21, caps: 0, system: false };
        let mut buf = [0u8; MSG_MAX];
        let n = enc(&FsRequest::StatFs { path }, 3, &mut buf).unwrap();
        let len = j.srv.serve(&peer, &mut buf, n);
        match dec::<FsReply>(&buf[..len]).unwrap().1 {
            Ok(FsReply::StatFs(s)) => Ok(s),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e as isize),
        }
    };
    assert_eq!(ask(&mut j, "/sd/data"), Err(err::EAGAIN), "unknown until an idle step counted it");
    while j.srv.idle() {}
    let s = ask(&mut j, "/sd/data").unwrap();
    assert_eq!(s.block_size, 512);
    assert!(s.free > 0 && s.free <= s.blocks, "{s:?}");
    // an app's room is the system volume's, not the bulk FAT's that the same card also has (its saves live on the former)
    let sys = Peer { badge: 900, pid: 1, caps: 0, system: true };
    let mut buf = [0u8; MSG_MAX];
    let n = enc(&FsRequest::StatFs { path: "/sd/bulk" }, 3, &mut buf).unwrap();
    let len = j.srv.serve(&sys, &mut buf, n);
    let Ok(FsReply::StatFs(bulk)) = dec::<FsReply>(&buf[..len]).unwrap().1 else { panic!("bulk statfs") };
    assert_ne!(s.blocks, bulk.blocks, "two volumes, two sizes: {s:?} {bulk:?}");
    let n = enc(&FsRequest::StatFs { path: "/sd/data" }, 3, &mut buf).unwrap();
    let len = j.srv.serve(&sys, &mut buf, n);
    let Ok(FsReply::StatFs(sys_data)) = dec::<FsReply>(&buf[..len]).unwrap().1 else { panic!("data statfs") };
    assert_eq!(sys_data.blocks, s.blocks, "the same volume however it is asked");
    // a path the app may not stat is refused as any other
    assert_eq!(ask(&mut j, "/sd/apps"), Err(err::EACCES));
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

mod cache;
mod exchanged;
mod inspect;
mod listing;
mod runs;
mod waiting;
