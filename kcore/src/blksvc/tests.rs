use super::*;
use crate::ingress::Ingress;
use lichen_abi::msg::{decode, encode};
extern crate std;
use std::string::String;
use std::vec::Vec;

const FS: u32 = 42;
const SECTORS: u64 = 64;
/// The fs process's data block, a little more than one run, and the canary the tests fill it with.
const MEM: u32 = 0x4810_0000;
const MEM_LEN: usize = RUN_MAX * SECTOR + 4096;
const CANARY: u8 = 0xC5;
/// The place fs's calls come from.
const PLACE: usize = 5;

struct Fake {
    disk: Vec<u8>,
    buf: [[u8; SECTOR]; RUN_MAX],
    /// fs's memory, and every copy to or from it: (address, length)
    mem: Vec<u8>,
    copies: Vec<(u32, u32)>,
    /// How many looks a written card programs for, whether that fails, and the looks so far. `None`: it is not programming.
    programs: Option<u32>,
    lasts: u32,
    spoils: bool,
    looks: u32,
    /// Milliseconds that pass per look.
    pace: u64,
    replies: [u8; MSG_MAX],
    info: Info,
    /// transfers fail while this is set
    broken: bool,
    /// hardware accesses (reads and writes that reached the "card")
    io: u32,
    reprobes: u32,
    now: u64,
    /// the storage job slot (a dev kernel), what was reported and the jobs that were lost
    jobs: Option<(Ingress, Vec<u8>)>,
    reports: Vec<(Job, i32, String)>,
    lost: Vec<Job>,
    shutdown: Shutdown,
}

impl Fake {
    fn new() -> Self {
        let mut disk = std::vec![0u8; SECTORS as usize * SECTOR];
        for (i, b) in disk.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        Fake {
            disk,
            buf: [[0; SECTOR]; RUN_MAX],
            mem: std::vec![CANARY; MEM_LEN],
            copies: Vec::new(),
            programs: None,
            lasts: 0,
            spoils: false,
            looks: 0,
            pace: 1,
            replies: [0; MSG_MAX],
            info: Info { state: State::Ready, generation: 1, sectors: SECTORS, read_only: false },
            broken: false,
            io: 0,
            reprobes: 0,
            now: 0,
            jobs: None,
            reports: Vec::new(),
            lost: Vec::new(),
            shutdown: Shutdown::No,
        }
    }
}

impl Host for Fake {
    fn shutdown(&self) -> Shutdown {
        self.shutdown
    }
    fn synced(&mut self) {
        self.shutdown = Shutdown::Synced;
    }
    fn is_fs(&self, pid: u32) -> bool {
        pid == FS
    }
    fn card(&self) -> Info {
        self.info
    }
    fn buffer(&mut self) -> &mut [u8; SECTOR] {
        &mut self.buf[0]
    }
    fn read(&mut self, lba: u64, count: u32) -> Result<(), IoError> {
        assert_eq!(self.programs, None, "a card that programs takes no transfer");
        self.io += 1;
        if self.broken {
            return Err(IoError::Fault);
        }
        let (at, len) = (lba as usize * SECTOR, count as usize * SECTOR);
        self.buf.as_flattened_mut()[..len].copy_from_slice(&self.disk[at..at + len]);
        Ok(())
    }
    fn write(&mut self, lba: u64, count: u32) -> Result<(), IoError> {
        assert_eq!(self.programs, None, "a card that programs takes no transfer");
        self.io += 1;
        if self.broken {
            return Err(IoError::Fault);
        }
        let (at, len) = (lba as usize * SECTOR, count as usize * SECTOR);
        self.disk[at..at + len].copy_from_slice(&self.buf.as_flattened()[..len]);
        self.programs = Some(self.lasts);
        Ok(())
    }
    fn written(&mut self) -> Result<bool, IoError> {
        (self.looks, self.now) = (self.looks + 1, self.now + self.pace);
        match self.programs.expect("nothing was written") {
            0 => {
                self.programs = None;
                if self.spoils {
                    Err(IoError::Fault)
                } else {
                    Ok(true)
                }
            }
            n => {
                self.programs = Some(n - 1);
                Ok(false)
            }
        }
    }
    fn reply_buf(&mut self, p: usize) -> &mut [u8; MSG_MAX] {
        assert_eq!(p, PLACE);
        &mut self.replies
    }
    fn owns(&self, addr: u32, len: u32) -> bool {
        addr >= MEM && u64::from(addr) + u64::from(len) <= u64::from(MEM) + MEM_LEN as u64
    }
    fn copy_out(&mut self, addr: u32, len: u32) {
        self.copies.push((addr, len));
        let (at, len) = ((addr - MEM) as usize, len as usize);
        self.mem[at..at + len].copy_from_slice(&self.buf.as_flattened()[..len]);
    }
    fn copy_in(&mut self, addr: u32, len: u32) {
        self.copies.push((addr, len));
        let (at, len) = ((addr - MEM) as usize, len as usize);
        self.buf.as_flattened_mut()[..len].copy_from_slice(&self.mem[at..at + len]);
    }
    fn fail(&mut self) {
        self.info.state = State::Failed;
    }
    fn reprobe(&mut self) {
        self.reprobes += 1;
        self.info.state = State::Ready;
        self.info.generation += 1;
        self.broken = false;
    }
    fn now_ms(&self) -> u64 {
        self.now
    }
    fn jobs(&mut self) -> Option<(&mut Ingress, &mut [u8])> {
        self.jobs.as_mut().map(|(q, s)| (q, s.as_mut_slice()))
    }
    fn job_report(&mut self, job: Job, status: i32, text: &str) {
        self.reports.push((job, status, text.into()));
    }
    fn job_lost(&mut self, job: Job) {
        self.lost.push(job);
    }
}

fn conn(pid: u32) -> ConnInfo {
    ConnInfo { conn: 0, client: PLACE as u8, pid, badge: 1, caps: 0 }
}

/// One serve pass: the answer to the held call, if it came.
fn pass(s: &mut BlkSvc<Fake>) -> Option<Result<Vec<u8>, isize>> {
    let mut got = None;
    s.poll(&mut |svc, e| match e {
        SvcEvent::Reply { p, len, give } => {
            assert_eq!((svc, p, give), (id::BLK, PLACE, Moved::NONE));
            assert!(got.replace(len as usize).is_none(), "one answer");
        }
        e => panic!("{e:?}"),
    });
    let m = s.host().replies[..got?].to_vec();
    let status = decode::<Reply>(&m).unwrap().1.map(|_| ());
    Some(status.map(|()| m).map_err(|e| e as isize))
}

/// One call as `pid`, and as many serve passes as its answer takes: the reply as a decoded value is checked by the caller
/// through `rep`.
fn call(s: &mut BlkSvc<Fake>, pid: u32, req: &Request<'_>) -> Result<Vec<u8>, isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(req, 1, &mut buf).expect("encodes");
    match s.call(id::BLK, &conn(pid), &mut buf, n, Moved::NONE, false) {
        SvcOut::Reply { len, .. } => Ok(buf[..len as usize].to_vec()),
        SvcOut::Fail(e) => Err(e),
        SvcOut::Hold => loop {
            if let Some(r) = pass(s) {
                return r;
            }
        },
    }
}

fn part_of(m: &[u8]) -> Vec<u8> {
    match decode::<Reply>(m).unwrap().1.unwrap() {
        Reply::Part { data } => data.to_vec(),
        r => panic!("{r:?}"),
    }
}

fn read_sector(s: &mut BlkSvc<Fake>, generation: u32, lba: u64) -> Result<Vec<u8>, isize> {
    let mut out = Vec::new();
    for part in 0..PARTS {
        out.extend(part_of(&call(s, FS, &Request::Read { generation, lba, part })?));
    }
    Ok(out)
}

fn write_sector(s: &mut BlkSvc<Fake>, generation: u32, lba: u64, data: &[u8]) -> Result<(), isize> {
    for part in 0..PARTS {
        let at = part as usize * PART_BYTES;
        call(s, FS, &Request::Write { generation, lba, part, data: &data[at..at + PART_BYTES] })?;
    }
    Ok(())
}

fn svc() -> BlkSvc<Fake> {
    BlkSvc::new(Fake::new())
}

#[test]
fn a_sector_reads_in_parts() {
    let mut s = svc();
    let got = read_sector(&mut s, 1, 5).unwrap();
    assert_eq!(got, s.host().disk[5 * SECTOR..6 * SECTOR]);
    assert_eq!(s.host().io, 1, "one card read for the whole sector");
}

#[test]
fn a_sector_writes_only_when_complete() {
    let mut s = svc();
    let data: Vec<u8> = (0..SECTOR).map(|i| (i * 7) as u8).collect();
    for part in 0..PARTS - 1 {
        let at = part as usize * PART_BYTES;
        call(&mut s, FS, &Request::Write { generation: 1, lba: 3, part, data: &data[at..at + PART_BYTES] }).unwrap();
    }
    assert_eq!(s.host().io, 0, "nothing reached the card before the last part");
    let at = (PARTS as usize - 1) * PART_BYTES;
    call(&mut s, FS, &Request::Write { generation: 1, lba: 3, part: PARTS - 1, data: &data[at..] }).unwrap();
    assert_eq!(s.host().io, 1);
    assert_eq!(s.host().disk[3 * SECTOR..4 * SECTOR], data[..]);
}

#[test]
fn only_the_fs_process_may_use_it() {
    let mut s = svc();
    for pid in [0, 1, FS + 1, u32::MAX] {
        assert_eq!(call(&mut s, pid, &Request::Info).unwrap_err(), err::EPERM);
        assert_eq!(call(&mut s, pid, &Request::Read { generation: 1, lba: 0, part: 0 }).unwrap_err(), err::EPERM);
        let d = [0u8; PART_BYTES];
        assert_eq!(
            call(&mut s, pid, &Request::Write { generation: 1, lba: 0, part: 0, data: &d }).unwrap_err(),
            err::EPERM
        );
    }
    assert_eq!(s.host().io, 0);
}

#[test]
fn bounds_never_reach_the_card() {
    let mut s = svc();
    for lba in [SECTORS, SECTORS + 1, u64::MAX, u64::MAX - 1] {
        assert_eq!(call(&mut s, FS, &Request::Read { generation: 1, lba, part: 0 }).unwrap_err(), err::ERANGE);
        let d = [0u8; PART_BYTES];
        assert_eq!(
            call(&mut s, FS, &Request::Write { generation: 1, lba, part: 0, data: &d }).unwrap_err(),
            err::ERANGE
        );
    }
    // the last sector is fine
    assert!(read_sector(&mut s, 1, SECTORS - 1).is_ok());
    assert_eq!(s.host().io, 1);
}

#[test]
fn a_stale_generation_is_refused_before_any_hardware() {
    let mut s = svc();
    for g in [0, 2, u32::MAX] {
        assert_eq!(call(&mut s, FS, &Request::Read { generation: g, lba: 0, part: 0 }).unwrap_err(), ESTALE);
        assert_eq!(call(&mut s, FS, &Request::Flush { generation: g }).unwrap_err(), ESTALE);
    }
    assert_eq!(s.host().io, 0);
}

#[test]
fn parts_must_come_in_order_for_one_sector() {
    let mut s = svc();
    // a continuation with nothing staged
    assert_eq!(call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 1 }).unwrap_err(), err::EINVAL);
    // part 0, then another sector's part 1, then the right one is gone too (the stage was dropped)
    call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 0 }).unwrap();
    assert_eq!(call(&mut s, FS, &Request::Read { generation: 1, lba: 1, part: 1 }).unwrap_err(), err::EINVAL);
    assert_eq!(call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 1 }).unwrap_err(), err::EINVAL);
    // skipping a part
    call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 0 }).unwrap();
    assert_eq!(call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 2 }).unwrap_err(), err::EINVAL);
    // a write continued for another sector never reaches the card
    let d = [9u8; PART_BYTES];
    call(&mut s, FS, &Request::Write { generation: 1, lba: 2, part: 0, data: &d }).unwrap();
    for part in 1..PARTS {
        assert_eq!(
            call(&mut s, FS, &Request::Write { generation: 1, lba: 3, part, data: &d }).unwrap_err(),
            err::EINVAL
        );
    }
    assert_eq!(s.host().io, 2, "only the two part-0 reads reached the card");
}

#[test]
fn a_read_cannot_continue_after_a_write_staged_the_buffer() {
    let mut s = svc();
    call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 0 }).unwrap();
    let d = [7u8; PART_BYTES];
    call(&mut s, FS, &Request::Write { generation: 1, lba: 0, part: 0, data: &d }).unwrap();
    assert_eq!(call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 1 }).unwrap_err(), err::EINVAL);
}

#[test]
fn a_restarted_fs_finds_nothing_staged() {
    let mut s = svc();
    call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 0 }).unwrap();
    s.closed(id::BLK, &conn(FS));
    assert_eq!(call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 1 }).unwrap_err(), err::EINVAL);
}

#[test]
fn no_card_probing_failed_and_read_only_answer_without_hardware() {
    let mut s = svc();
    let d = [0u8; PART_BYTES];
    let read = Request::Read { generation: 1, lba: 0, part: 0 };
    let write = Request::Write { generation: 1, lba: 0, part: 0, data: &d };
    for (state, want) in [(State::Absent, err::ENODEV), (State::Probing, err::EAGAIN), (State::Failed, err::EIO)] {
        s.host().info.state = state;
        assert_eq!(call(&mut s, FS, &read).unwrap_err(), want);
        assert_eq!(call(&mut s, FS, &write).unwrap_err(), want);
        // INFO always answers: that is how fs learns the state
        let m = call(&mut s, FS, &Request::Info).unwrap();
        assert!(matches!(decode::<Reply>(&m).unwrap().1.unwrap(), Reply::Info(i) if i.state == state));
    }
    s.host().info.state = State::Ready;
    s.host().info.read_only = true;
    assert_eq!(call(&mut s, FS, &write).unwrap_err(), err::EROFS);
    assert!(call(&mut s, FS, &read).is_ok());
    assert_eq!(s.host().io, 1);
}

#[test]
fn repeated_faults_fail_the_card_and_stop_touching_the_hardware() {
    let mut s = svc();
    s.host().broken = true;
    let read = Request::Read { generation: 1, lba: 0, part: 0 };
    assert_eq!(call(&mut s, FS, &read).unwrap_err(), err::EIO);
    assert_eq!(s.host().info.state, State::Ready, "one fault fails only its caller");
    assert_eq!(call(&mut s, FS, &read).unwrap_err(), err::EIO);
    assert_eq!(s.host().info.state, State::Failed);
    let io = s.host().io;
    for _ in 0..20 {
        assert_eq!(call(&mut s, FS, &read).unwrap_err(), err::EIO);
    }
    assert_eq!(s.host().io, io, "a failed card costs the serve loop nothing");
}

#[test]
fn a_good_transfer_ends_the_fault_streak() {
    let mut s = svc();
    let read = Request::Read { generation: 1, lba: 0, part: 0 };
    s.host().broken = true;
    assert_eq!(call(&mut s, FS, &read).unwrap_err(), err::EIO);
    s.host().broken = false;
    assert!(call(&mut s, FS, &read).is_ok());
    s.host().broken = true;
    assert_eq!(call(&mut s, FS, &read).unwrap_err(), err::EIO);
    assert_eq!(s.host().info.state, State::Ready, "faults are counted in a row, not in total");
}

#[test]
fn reset_is_for_a_failed_card_rate_limited_and_bounded() {
    let mut s = svc();
    assert_eq!(call(&mut s, FS, &Request::Reset { generation: 1 }).unwrap_err(), err::EBUSY, "a card that is up");
    for round in 0..RESET_MAX {
        s.host().info.state = State::Failed;
        let g = s.host().info.generation;
        assert_eq!(call(&mut s, FS, &Request::Reset { generation: g + 1 }).unwrap_err(), ESTALE);
        s.host().now += RESET_MIN_MS;
        assert!(call(&mut s, FS, &Request::Reset { generation: g }).is_ok(), "round {round}");
        assert_eq!(s.host().info.generation, g + 1, "a new generation after the probe");
        // too early for another
        s.host().info.state = State::Failed;
        let g = s.host().info.generation;
        s.host().now += RESET_MIN_MS - 1;
        assert_eq!(call(&mut s, FS, &Request::Reset { generation: g }).unwrap_err(), err::EAGAIN);
        s.host().now += 1;
        // the next round resets again
        s.host().info.state = State::Ready;
    }
    s.host().info.state = State::Failed;
    s.host().now += RESET_MIN_MS * 10;
    let g = s.host().info.generation;
    assert_eq!(call(&mut s, FS, &Request::Reset { generation: g }).unwrap_err(), err::EAGAIN, "per-boot limit");
}

#[test]
fn a_reset_card_is_a_new_generation_and_old_requests_die() {
    let mut s = svc();
    s.host().broken = true;
    let read = Request::Read { generation: 1, lba: 0, part: 0 };
    let _ = call(&mut s, FS, &read);
    let _ = call(&mut s, FS, &read);
    assert!(call(&mut s, FS, &Request::Reset { generation: 1 }).is_ok());
    assert_eq!(call(&mut s, FS, &read).unwrap_err(), ESTALE);
    assert!(read_sector(&mut s, 2, 0).is_ok());
}

#[test]
fn malformed_requests_and_oneway_sends_are_refused() {
    let mut s = svc();
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&Request::Info, 1, &mut buf).unwrap();
    assert_eq!(s.call(id::BLK, &conn(FS), &mut buf, n, Moved::NONE, true), SvcOut::Fail(err::ENOTSUP));
    buf[16 - 1] = 0xFF; // damage the header
    assert!(matches!(s.call(id::BLK, &conn(FS), &mut buf, n, Moved::NONE, false), SvcOut::Fail(_)));
    assert_eq!(s.call(id::BLK, &conn(FS), &mut buf, MSG_MAX + 1, Moved::NONE, false), SvcOut::Fail(err::EINVAL));
    assert!(s.exists(id::BLK) && !s.exists(id::FS));
}

#[test]
fn what_is_written_reads_back() {
    let mut s = svc();
    let data: Vec<u8> = (0..SECTOR).map(|i| (i ^ 0x5A) as u8).collect();
    write_sector(&mut s, 1, 9, &data).unwrap();
    assert_eq!(read_sector(&mut s, 1, 9).unwrap(), data);
    assert_eq!(s.host().io, 2);
}

#[test]
fn another_connections_end_never_drops_what_fs_staged() {
    let mut s = svc();
    call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 0 }).unwrap();
    // a refused process (or any other connection) goes away: fs's sector is still there
    let _ = call(&mut s, 99, &Request::Info);
    s.closed(id::BLK, &conn(99));
    assert!(call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 1 }).is_ok());
    s.closed(id::BLK, &conn(FS));
    assert_eq!(call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 2 }).unwrap_err(), err::EINVAL);
}

#[test]
fn a_card_the_kernel_retries_by_itself_never_spends_the_resets() {
    // rev-630d L1: an absent or still-probing card (the driver probes it again on its own) is not `Failed`: a reset asked then
    // is refused without being counted, so the budget is whole when a card really fails later
    let mut s = svc();
    for state in [State::Absent, State::Probing] {
        s.host().info.state = state;
        for _ in 0..(RESET_MAX * 4) {
            s.host().now += RESET_MIN_MS;
            assert_eq!(call(&mut s, FS, &Request::Reset { generation: 1 }).unwrap_err(), err::EBUSY);
        }
    }
    assert_eq!(s.host().reprobes, 0);
    s.host().info.state = State::Failed;
    for round in 0..RESET_MAX {
        s.host().now += RESET_MIN_MS;
        let g = s.host().info.generation;
        assert!(call(&mut s, FS, &Request::Reset { generation: g }).is_ok(), "reset {round} of {RESET_MAX}");
        s.host().info.state = State::Failed;
    }
}

/// #831: only a transfer on a card that was up counts as reaching the medium.
#[test]
fn only_a_transfer_on_a_ready_card_counts_as_touching_the_medium() {
    let mut s = svc();
    let read = Request::Read { generation: 1, lba: 0, part: 0 };
    assert!(!s.take_touched());
    call(&mut s, FS, &Request::Info).unwrap();
    call(&mut s, 7, &read).unwrap_err(); // not fs
    call(&mut s, FS, &Request::Read { generation: 9, lba: 0, part: 0 }).unwrap_err(); // stale
    call(&mut s, FS, &Request::Read { generation: 1, lba: SECTORS, part: 0 }).unwrap_err(); // out of range
    for state in [State::Absent, State::Probing, State::Failed] {
        s.host().info.state = state;
        call(&mut s, FS, &read).unwrap_err();
    }
    assert!(!s.take_touched(), "no card, no medium");
    s.host().info.state = State::Ready;
    call(&mut s, FS, &read).unwrap();
    assert!(s.take_touched());
    assert!(!s.take_touched(), "taken once");
}

fn job_of(m: &[u8]) -> (Job, u32, String) {
    match decode::<Reply>(m).unwrap().1.unwrap() {
        Reply::Job { kind, arg, path } => (kind, arg, path.into()),
        r => panic!("{r:?}"),
    }
}

/// What `Shutdown{done}` answers: whether a power-off still waits.
fn wanted(s: &mut BlkSvc<Fake>, pid: u32, done: bool) -> Result<bool, isize> {
    let m = call(s, pid, &Request::Shutdown { done })?;
    match decode::<Reply>(&m) {
        Ok((_, Ok(Reply::Shutdown { wanted }))) => Ok(wanted),
        other => panic!("{other:?}"),
    }
}

fn run(s: &mut BlkSvc<Fake>, write: bool, generation: u32, lba: u64, count: u8, addr: u32) -> Result<(), isize> {
    let req = if write {
        Request::RunWrite { generation, lba, count, addr }
    } else {
        Request::RunRead { generation, lba, count, addr }
    };
    let m = call(s, FS, &req)?;
    let want = if write { Reply::RunWritten } else { Reply::RunRead };
    assert_eq!(decode::<Reply>(&m).unwrap().1, Ok(want));
    Ok(())
}

#[test]
fn a_run_crosses_in_one_message_and_touches_nothing_else() {
    for count in [1, 2, 7, RUN_MAX] {
        let mut s = svc();
        let (len, addr) = (count * SECTOR, MEM + 128);
        run(&mut s, false, 1, 3, count as u8, addr).unwrap();
        let h = s.host();
        assert_eq!(h.mem[128..128 + len], h.disk[3 * SECTOR..3 * SECTOR + len]);
        assert!(h.mem[..128].iter().chain(&h.mem[128 + len..]).all(|b| *b == CANARY), "only the run's own bytes");
        assert_eq!((h.io, h.copies.as_slice()), (1, &[(addr, len as u32)][..]), "one command, one copy");

        for (i, b) in h.mem.iter_mut().enumerate() {
            *b = (i * 3) as u8;
        }
        let before = h.disk.clone();
        run(&mut s, true, 1, 20, count as u8, addr).unwrap();
        let h = s.host();
        assert_eq!(h.disk[20 * SECTOR..20 * SECTOR + len], h.mem[128..128 + len]);
        assert_eq!(h.disk[..20 * SECTOR], before[..20 * SECTOR]);
        assert_eq!(h.disk[20 * SECTOR + len..], before[20 * SECTOR + len..]);
        assert_eq!(h.io, 2);
        assert!(s.take_touched());
    }
}

#[test]
fn a_run_outside_the_card_the_buffer_or_the_process_does_nothing() {
    const MAX: u8 = RUN_MAX as u8;
    const RUN: u32 = (RUN_MAX * SECTOR) as u32;
    let end = MEM + MEM_LEN as u32;
    let mut s = svc();
    for write in [false, true] {
        for (lba, count, addr, want) in [
            (SECTORS, 1, MEM, err::ERANGE),
            (SECTORS - 1, 2, MEM, err::ERANGE),
            (SECTORS - 31, MAX, MEM, err::ERANGE),
            (u64::MAX, 1, MEM, err::ERANGE),
            (u64::MAX - 1, 2, MEM, err::ERANGE),
            (0, 0, MEM, err::ERANGE),
            (0, MAX + 1, MEM, err::ERANGE),
            (0, u8::MAX, MEM, err::ERANGE),
            // not on a line, before the block, over its end, at the end of the address space, null
            (0, 1, MEM + 4, err::EFAULT),
            (0, 1, MEM + 63, err::EFAULT),
            (0, 1, MEM - 64, err::EFAULT),
            (0, MAX, end - RUN + 64, err::EFAULT),
            (0, 1, end, err::EFAULT),
            (0, 1, u32::MAX - 63, err::EFAULT),
            (0, MAX, 0, err::EFAULT),
        ] {
            assert_eq!(run(&mut s, write, 1, lba, count, addr), Err(want), "{count} at {lba}, {addr:#x}");
        }
        assert_eq!(run(&mut s, write, 2, 0, 1, MEM), Err(ESTALE));
        for (state, want) in [(State::Absent, err::ENODEV), (State::Probing, err::EAGAIN), (State::Failed, err::EIO)] {
            s.host().info.state = state;
            assert_eq!(run(&mut s, write, 1, 0, 1, MEM), Err(want));
        }
        s.host().info.state = State::Ready;
    }
    let other = Request::RunRead { generation: 1, lba: 0, count: 1, addr: MEM };
    assert_eq!(call(&mut s, FS + 1, &other).unwrap_err(), err::EPERM);
    s.host().info.read_only = true;
    assert_eq!(run(&mut s, true, 1, 0, 1, MEM), Err(err::EROFS));
    s.host().info.read_only = false;
    s.host().shutdown = Shutdown::Synced;
    assert_eq!(run(&mut s, true, 1, 0, 1, MEM), Err(err::EROFS), "nothing is written once fs said that all is");
    assert_eq!((s.host().io, s.host().copies.len()), (0, 0));
    assert!(!s.take_touched());
    // the ends that do fit
    run(&mut s, false, 1, SECTORS - 32, MAX, end - RUN).unwrap();
}

#[test]
fn a_run_that_fails_copies_nothing_and_counts_as_a_fault() {
    let mut s = svc();
    s.host().broken = true;
    assert_eq!(run(&mut s, false, 1, 0, 8, MEM), Err(err::EIO));
    assert!(s.host().mem.iter().all(|b| *b == CANARY), "fs never sees what a failed read left");
    assert_eq!(s.host().info.state, State::Ready);
    assert_eq!(run(&mut s, true, 1, 0, 8, MEM), Err(err::EIO));
    assert_eq!(s.host().info.state, State::Failed, "runs and parts share one count");
    assert_eq!(run(&mut s, false, 1, 0, 8, MEM), Err(err::EIO));
    assert_eq!(s.host().io, 2, "a failed card is not asked again");
}

/// RUN_WRITE without the passes: it is held.
fn held(s: &mut BlkSvc<Fake>, lba: u64, txn: u32) {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&Request::RunWrite { generation: 1, lba, count: 2, addr: MEM }, txn, &mut buf).unwrap();
    assert_eq!(s.call(id::BLK, &conn(FS), &mut buf, n, Moved::NONE, false), SvcOut::Hold);
    assert!(s.busy());
}

#[test]
fn the_card_programs_while_the_kernel_goes_on() {
    let mut s = svc();
    s.host().lasts = 3;
    held(&mut s, 8, 77);
    assert_eq!(s.host().looks, 0, "the call itself does not wait");
    for look in 1..=3 {
        assert!(pass(&mut s).is_none());
        assert_eq!(s.host().looks, look, "one look per pass");
    }
    let m = pass(&mut s).unwrap().unwrap();
    let (h, r) = decode::<Reply>(&m).unwrap();
    assert_eq!((h.txn, r), (77, Ok(Reply::RunWritten)));
    assert!(!s.busy() && pass(&mut s).is_none());
    assert_eq!(s.host().looks, 4, "and none without a write");
}

#[test]
fn a_write_that_fails_in_the_card_or_never_ends_is_a_fault_of_the_call() {
    let mut s = svc();
    s.host().spoils = true;
    held(&mut s, 8, 1);
    assert_eq!(pass(&mut s), Some(Err(err::EIO)));
    assert_eq!(s.host().info.state, State::Ready);
    // busy past its bound, whatever the clock's steps are
    (s.host().spoils, s.host().lasts, s.host().pace) = (false, u32::MAX, 7);
    held(&mut s, 8, 2);
    let start = s.host().now;
    let r = loop {
        if let Some(r) = pass(&mut s) {
            break r;
        }
        assert!(s.host().now - start <= BUSY_MS);
    };
    assert_eq!(r, Err(err::EIO));
    assert_eq!(s.host().info.state, State::Failed, "two in a row");
    assert!(!s.busy());
}

#[test]
fn a_cancelled_write_is_answered_to_nobody_and_the_card_is_let_finish() {
    let mut s = svc();
    s.host().lasts = 2;
    held(&mut s, 8, 1);
    s.cancel(id::BLK, PLACE + 1);
    assert!(s.busy.unwrap().held.is_some(), "another place's call");
    s.cancel(id::BLK, PLACE);
    s.closed(id::BLK, &conn(FS));
    // the next fs process: the card is on its way, and takes nothing yet
    let info = |s: &mut BlkSvc<Fake>| match decode::<Reply>(&call(s, FS, &Request::Info).unwrap()).unwrap().1.unwrap() {
        Reply::Info(i) => i.state,
        r => panic!("{r:?}"),
    };
    assert_eq!(info(&mut s), State::Probing);
    let io = s.host().io;
    for write in [false, true] {
        assert_eq!(run(&mut s, write, 1, 0, 1, MEM), Err(err::EAGAIN));
    }
    assert_eq!(call(&mut s, FS, &Request::Read { generation: 1, lba: 0, part: 0 }).unwrap_err(), err::EAGAIN);
    assert_eq!(call(&mut s, FS, &Request::Flush { generation: 1 }).unwrap_err(), err::EAGAIN);
    assert_eq!(s.wipe(Volume::Blank), Err(err::EAGAIN));
    assert_eq!(s.host().io, io);
    for _ in 0..3 {
        assert_eq!(pass(&mut s), None);
    }
    assert_eq!(info(&mut s), State::Ready);
    run(&mut s, false, 1, 8, 2, MEM).unwrap();
    // its failure still counts for the card
    (s.host().spoils, s.host().lasts) = (true, 0);
    held(&mut s, 8, 1);
    s.cancel(id::BLK, PLACE);
    assert_eq!(pass(&mut s), None);
    assert_eq!(s.faults, 1);
}

#[test]
fn the_power_goes_only_when_the_card_is_done() {
    let mut s = svc();
    s.host().lasts = 9;
    held(&mut s, 8, 1);
    s.cancel(id::BLK, PLACE);
    s.host().shutdown = Shutdown::Wanted;
    call(&mut s, FS, &Request::Shutdown { done: true }).unwrap();
    assert_eq!((s.host().shutdown, s.host().programs), (Shutdown::Synced, None));
}

#[test]
fn a_write_that_fails_at_the_end_is_not_reported_synced() {
    let mut s = svc();
    (s.host().lasts, s.host().spoils) = (9, true);
    held(&mut s, 8, 1);
    s.cancel(id::BLK, PLACE);
    s.host().shutdown = Shutdown::Wanted;
    assert_eq!(wanted(&mut s, FS, true), Ok(true), "still wanted: fs flushes and says so again");
    assert_eq!(s.host().shutdown, Shutdown::Wanted);
    s.host().spoils = false;
    assert_eq!(wanted(&mut s, FS, true), Ok(false));
    assert_eq!(s.host().shutdown, Shutdown::Synced);
}

#[test]
fn a_run_ends_a_sector_that_was_moving_in_parts() {
    let d = [9u8; PART_BYTES];
    for write in [false, true] {
        let mut s = svc();
        call(&mut s, FS, &Request::Read { generation: 1, lba: 5, part: 0 }).unwrap();
        run(&mut s, write, 1, 40, 2, MEM).unwrap();
        assert_eq!(call(&mut s, FS, &Request::Read { generation: 1, lba: 5, part: 1 }).unwrap_err(), err::EINVAL);
        call(&mut s, FS, &Request::Write { generation: 1, lba: 5, part: 0, data: &d }).unwrap();
        run(&mut s, write, 1, 40, 2, MEM).unwrap();
        let next = Request::Write { generation: 1, lba: 5, part: 1, data: &d };
        assert_eq!(call(&mut s, FS, &next).unwrap_err(), err::EINVAL);
    }
}

#[test]
fn a_kernel_without_a_job_source_says_so() {
    let mut s = svc();
    for req in [Request::Job, Request::JobRead { offset: 0 }, Request::JobDone { status: 0, text: "ok" }] {
        assert_eq!(call(&mut s, FS, &req).unwrap_err(), err::ENOTSUP);
    }
}

#[test]
fn fs_takes_a_job_reads_its_data_and_reports_it() {
    let mut s = svc();
    let mut q = Ingress::new();
    let mut staging = std::vec![0u8; 512];
    q.begin_put(300, staging.len(), "/apps/a/app.elf").unwrap();
    q.push(&mut staging, &[7; 300]).unwrap();
    q.commit(&staging, &[1; 32], |_| [1; 32]).unwrap();
    s.host().jobs = Some((q, staging));
    assert_eq!(call(&mut s, FS + 1, &Request::Job).unwrap_err(), err::EPERM);
    let job = job_of(&call(&mut s, FS, &Request::Job).unwrap());
    assert_eq!(job, (Job::Put, 300, "/apps/a/app.elf".into()));
    let data = |m: Vec<u8>| match decode::<Reply>(&m).unwrap().1.unwrap() {
        Reply::JobData { data } => data.to_vec(),
        r => panic!("{r:?}"),
    };
    assert_eq!(data(call(&mut s, FS, &Request::JobRead { offset: 0 }).unwrap()), [7; 224]);
    assert_eq!(data(call(&mut s, FS, &Request::JobRead { offset: 224 }).unwrap()), [7; 76]);
    call(&mut s, FS, &Request::JobDone { status: -28, text: "full" }).unwrap();
    assert_eq!(s.host().reports, [(Job::Put, -28, "full".into())]);
    assert_eq!(call(&mut s, FS, &Request::JobDone { status: 0, text: "" }).unwrap_err(), err::ENOENT);
    assert_eq!(job_of(&call(&mut s, FS, &Request::Job).unwrap()).0, Job::None);
    assert!(!s.take_touched(), "a job is not contact with the medium");
}

#[test]
fn a_job_of_an_fs_life_that_ends_is_lost_not_handed_on() {
    let mut s = svc();
    let mut q = Ingress::new();
    q.request(Job::Check, 0, "").unwrap();
    s.host().jobs = Some((q, Vec::new()));
    call(&mut s, FS, &Request::Job).unwrap();
    s.closed(id::BLK, &conn(FS + 1));
    assert!(s.host().lost.is_empty());
    s.closed(id::BLK, &conn(FS));
    assert_eq!(s.host().lost, [Job::Check]);
}

#[test]
fn the_power_off_handshake_asks_fs_once_and_stops_writes_after_its_flush() {
    let mut s = svc();
    assert_eq!(wanted(&mut s, FS, false), Ok(false));
    assert_eq!(wanted(&mut s, FS, true), Ok(false), "a done nobody asked for");
    assert_eq!(s.host().shutdown, Shutdown::No);
    s.host().shutdown = Shutdown::Wanted;
    assert_eq!(wanted(&mut s, 7, true), Err(err::EPERM), "only fs may answer");
    assert_eq!(wanted(&mut s, FS, false), Ok(true));
    assert_eq!(write_sector(&mut s, 1, 3, &[9; SECTOR]), Ok(()), "the flush itself writes");
    assert_eq!(wanted(&mut s, FS, true), Ok(false));
    assert_eq!(s.host().shutdown, Shutdown::Synced);
    assert_eq!(write_sector(&mut s, 1, 3, &[1; SECTOR]), Err(err::EROFS));
    assert!(read_sector(&mut s, 1, 3).is_ok());
}

#[test]
fn the_handshake_needs_no_card() {
    let mut s = svc();
    s.host().info.state = State::Absent;
    s.host().shutdown = Shutdown::Wanted;
    assert_eq!(wanted(&mut s, FS, false), Ok(true));
    assert_eq!(wanted(&mut s, FS, true), Ok(false));
}

/// #836: fs formats on its own, so it asks for the card first; its death gives it back.
#[test]
fn a_format_claims_the_card_from_every_other_user() {
    let mut s = svc();
    assert_eq!(call(&mut s, FS, &Request::Erase { on: true }), Err(err::ENOTSUP), "no job source, nothing to guard");
    s.host().jobs = Some((Ingress::new(), Vec::new()));
    let claim = |s: &mut BlkSvc<Fake>, on| call(s, FS, &Request::Erase { on }).map(drop);
    s.host().jobs().unwrap().0.hold_card().unwrap();
    assert_eq!(claim(&mut s, true), Err(err::EBUSY));
    s.host().jobs().unwrap().0.release_card();
    assert_eq!(claim(&mut s, true), Ok(()));
    assert!(s.host().jobs().unwrap().0.card_held());
    assert_eq!(claim(&mut s, false), Ok(()));
    assert!(!s.host().jobs().unwrap().0.card_held());
    claim(&mut s, true).unwrap();
    s.closed(id::BLK, &conn(FS));
    assert!(!s.host().jobs().unwrap().0.card_held());
}
