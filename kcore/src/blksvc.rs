//! The block service on the IPC router (#630, `svc::id::BLK`, protocol `svc::blk`): the kernel's side of the SD card for
//! the fs system process. Pure logic behind a `Host` seam, so the bounds, the part protocol, the fault policy and the
//! reset limits run on the host; `kernel/src/prod/blk.rs` implements the seam over the SDMMC driver.
//!
//! - **Who:** only the fs process (`Host::is_fs`, the supervisor's role for the connection's pid, kernel-attested), whatever
//!   the manifest mask let through. Everyone else gets EPERM. fs never holds the device: it asks, with a sector number.
//! - **DMA ownership:** the card's DMA target is one kernel buffer of `RUN_MAX` sectors (internal RAM, #121); no DMA reads or
//!   writes fs's memory (#622 rule 2). A sector crosses in parts (`svc::blk`) through the buffer's first 512 bytes
//!   (`Host::buffer`, one sector at a time: `Staged`); a part out of order, for another sector or after a run discards it.
//! - **Runs (#830):** the kernel copies between that buffer and a block the request names in fs's own data memory. The address is
//!   judged by the kernel's own books (`Host::owns`): aligned, and wholly inside one data block of the fs process that runs now.
//!   It is used within that one call and never kept, so nothing is ever copied into a successor's memory.
//! - **The card's own time is not the kernel's (#830):** after a write the card programs, for milliseconds and at worst
//!   `BUSY_MS`. RUN_WRITE is held and answered from `poll`, one look at the card per serve pass (`Host::written`). Until
//!   the card is done it takes no other transfer (EAGAIN), whoever waits for the answer: a call that was cancelled ends only the
//!   answer. The other writes (a sector in parts, `wipe`) wait for the card in their call, as before.
//! - **Bounds:** every request names the card generation it was made for (ESTALE otherwise), the sector must be inside the
//!   card (ERANGE), a write needs a writable card (EROFS), and no hardware is touched unless the request is in order.
//! - **A bad card never wedges the kernel.** Each transfer is bounded by the host core's deadlines (the platform: at most
//!   about 0.8 s for a card that stops answering). `FAULT_LIMIT` device faults in a row mark the card `Failed`: every later
//!   transfer answers EIO at once, with no hardware access, until a RESET probes the card again. RESET is allowed only in
//!   `Failed`, at most once per `RESET_MIN_MS` and `RESET_MAX` times per boot (the rev-630 L5 rate limit), so a dead card
//!   costs the serve loop at most `FAULT_LIMIT` stalls per reset, a few resets a minute at worst.
//! - **Storage jobs (#836):** the kernel cannot call a U-mode service, so fs asks here for what the kernel wants of it
//!   (JOB, JOB_READ, JOB_DONE over `crate::ingress`). A kernel with a job source answers (`Host::jobs`: every image
//!   with the card, since a card app's image comes this way); one without says ENOTSUP, and fs stops asking. The jobs
//!   touch no hardware here and say nothing about the medium (#831).
//!   JOB_WRITE carries an app image back (#634), and WHOIS names the installed app behind a pid.
//! - **No card is a state, not an error of the service:** INFO says `Absent`, transfers answer ENODEV, and the kernel's
//!   own probe goes on retrying. Nothing here depends on a card being present, so the boot and GOOD never do either.
use crate::ingress::Ingress;
use crate::ipc::{ConnInfo, Moved, Services, SvcEvent, SvcOut, MSG_MAX};
use lichen_abi::err;
use lichen_abi::msg::{decode, encode_at, encode_error, Header};
use lichen_abi::svc::blk::{
    Info, Job, Reply, Request, State, APP_MAX, ESTALE, PARTS, PART_BYTES, RUN_ALIGN, RUN_MAX, SECTOR,
};
use lichen_abi::svc::fs::Volume;
use lichen_abi::svc::id;
use lichen_abi::wire::WireError;

/// The partition table entry of the system volume as `lichen_fs::format_hybrid` writes it, and its type
/// (`lichen_fs::LFS_TYPE`; lichen-fs's test of `wipe` holds the two together).
const SYS_ENTRY: usize = 446;
const SYS_PARTITION: u8 = 0xDA;
/// The two 4 KiB LittleFS superblock blocks.
const SUPERBLOCK_SECTORS: u64 = 16;

/// Device faults in a row after which the card is `Failed`.
pub const FAULT_LIMIT: u32 = 2;
/// The least time between two resets, and the most resets in a boot.
pub const RESET_MIN_MS: u64 = 5_000;
pub const RESET_MAX: u32 = 16;

/// How long the card may program what it was sent (the specification's bound for SDXC, platform `sdmmc::BUSY_US`).
pub const BUSY_MS: u64 = 500;

/// A transfer the host could not do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoError {
    /// The card or the host core failed (a timeout, a CRC error, a status bit): counts toward `FAULT_LIMIT`.
    Fault,
}

/// What the block service needs from the machine.
/// Where the sync-before-power-off handshake stands (#631).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shutdown {
    /// No power-off waits.
    No,
    /// A power-off waits for fs to flush.
    Wanted,
    /// fs has flushed: no write is taken any more, so nothing can be left half written when the power goes.
    Synced,
}

pub trait Host {
    /// The power-off's state, and fs's "flushed".
    fn shutdown(&self) -> Shutdown;
    fn synced(&mut self);
    /// Is process `pid` (the connection's, kernel-attested) the fs system service?
    fn is_fs(&self, pid: u32) -> bool;
    /// The card as the driver knows it now.
    fn card(&self) -> Info;
    /// The first sector of the kernel buffer that the card's DMA moves through.
    fn buffer(&mut self) -> &mut [u8; SECTOR];
    /// Read `count` sectors (1 to `RUN_MAX`) from `lba` (all inside the card) into that buffer.
    fn read(&mut self, lba: u64, count: u32) -> Result<(), IoError>;
    /// Send the buffer's first `count` sectors to `lba` (all inside the card, the card writable). The buffer is free after it,
    /// the card is not: it takes no transfer until `written`.
    fn write(&mut self, lba: u64, count: u32) -> Result<(), IoError>;
    /// One look: is the card done with what `write` sent, and did it go well?
    fn written(&mut self) -> Result<bool, IoError>;
    /// The buffer that the answer to the held call of place `p` goes into.
    fn reply_buf(&mut self, p: usize) -> &mut [u8; MSG_MAX];
    /// Do `len` bytes at `addr` lie wholly inside one data block that the fs process (`is_fs`) owns itself (the allocator's
    /// book)?
    fn owns(&self, addr: u32, len: u32) -> bool;
    /// Copy the buffer's first `len` bytes to `addr`, or `addr`'s to the buffer. `owns` said yes in this call.
    fn copy_out(&mut self, addr: u32, len: u32);
    fn copy_in(&mut self, addr: u32, len: u32);
    /// The card kept failing: no transfer until `reprobe`.
    fn fail(&mut self);
    /// Bring the card up again from CMD0 (a new generation when it comes up).
    fn reprobe(&mut self);
    /// Milliseconds on a clock that only moves forward.
    fn now_ms(&self) -> u64;
    /// The storage job slot and its staging memory; None where the kernel has no job source.
    fn jobs(&mut self) -> Option<(&mut Ingress, &mut [u8])> {
        None
    }
    /// The installed id of the app behind `pid`, written into `out`: its length, 0 for none, EAGAIN while the app's
    /// start is not booked yet.
    fn whois(&mut self, _pid: u32, _out: &mut [u8; APP_MAX]) -> Result<usize, isize> {
        Ok(0)
    }
    /// fs finished `job` (status 0 or an errno, and its report line): the kernel tells whoever asked.
    fn job_report(&mut self, _job: Job, _status: i32, _text: &str) {}
    /// The fs life that had taken `job` is gone.
    fn job_lost(&mut self, _job: Job) {}
}

/// What `Host::buffer` holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Staged {
    Nothing,
    /// Sector `lba` was read; parts below `next` were answered.
    Read {
        generation: u32,
        lba: u64,
        next: u8,
    },
    /// Parts below `next` of a write to `lba` are in the buffer.
    Write {
        generation: u32,
        lba: u64,
        next: u8,
    },
}

/// The card programs what it was sent.
#[derive(Clone, Copy, Debug)]
struct Busy {
    /// When it was sent (`Host::now_ms`).
    since: u64,
    /// The place whose RUN_WRITE waits for the end, and its header; None once that call was cancelled.
    held: Option<(u8, Header)>,
}

pub struct BlkSvc<H: Host> {
    host: H,
    busy: Option<Busy>,
    staged: Staged,
    /// The pid whose requests staged `staged`: only its connection's end drops it.
    owner: u32,
    /// Device faults in a row.
    faults: u32,
    /// The time of the last reset, and resets so far.
    last_reset: Option<u64>,
    resets: u32,
    /// fs had a sector transfer done by a card that was up: what fs does from here on may depend on the card's content
    /// (#831). Taken by `take_touched`.
    touched: bool,
}

impl<H: Host> BlkSvc<H> {
    pub const fn new(host: H) -> Self {
        BlkSvc {
            host,
            busy: None,
            staged: Staged::Nothing,
            owner: 0,
            faults: 0,
            last_reset: None,
            resets: 0,
            touched: false,
        }
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    /// Whether fs reached the medium (a transfer on a ready card, even a failed one) since the last call; clears it.
    /// Info, an absent, probing or failed card, a stale generation or a bad range do not count: fs crashing after
    /// those is not the content's doing (#831).
    pub fn take_touched(&mut self) -> bool {
        core::mem::take(&mut self.touched)
    }

    /// Whether the card still programs: `poll` has something to look at.
    pub fn busy(&self) -> bool {
        self.busy.is_some()
    }

    /// The card, and `Err` with the answer for a request that needs it `Ready` and of `generation`.
    fn ready(&mut self, generation: u32) -> Result<Info, isize> {
        let i = self.host.card();
        match i.state {
            State::Absent => Err(err::ENODEV),
            State::Probing => Err(err::EAGAIN),
            State::Failed => Err(err::EIO),
            State::Ready if i.generation != generation => Err(ESTALE),
            State::Ready if self.busy() => Err(err::EAGAIN),
            State::Ready => Ok(i),
        }
    }

    /// `ready` for sectors `lba..lba + count`, and for a write a card and a power-off that allow one.
    fn range(&mut self, generation: u32, lba: u64, count: u32, write: bool) -> Result<(), isize> {
        let info = self.ready(generation)?;
        if write && (info.read_only || self.host.shutdown() == Shutdown::Synced) {
            return Err(err::EROFS);
        }
        match lba.checked_add(u64::from(count)) {
            Some(end) if end <= info.sectors => Ok(()),
            _ => Err(err::ERANGE),
        }
    }

    /// The outcome of the write that the card programs, once there is one: `poll`'s look, and the end of `busy`.
    fn outcome(&mut self) -> Option<Result<(), isize>> {
        let since = self.busy?.since;
        let r = match self.host.written() {
            Ok(false) if self.host.now_ms().saturating_sub(since) <= BUSY_MS => return None,
            Ok(true) => Ok(()),
            // it failed, or its time is over
            Ok(false) | Err(IoError::Fault) => Err(self.fault()),
        };
        self.busy = None;
        if r.is_ok() {
            self.faults = 0;
        }
        Some(r)
    }

    /// Send `count` sectors of the buffer; the card programs them from here on.
    fn send(&mut self, lba: u64, count: u32) -> Result<(), isize> {
        self.host.write(lba, count).map_err(|IoError::Fault| self.fault())?;
        self.busy = Some(Busy { since: self.host.now_ms(), held: None });
        Ok(())
    }

    /// Wait for the card here and now, for the callers that cannot be answered later: at most `BUSY_MS`.
    fn settle(&mut self) -> Result<(), isize> {
        while self.busy() {
            if let Some(r) = self.outcome() {
                return r;
            }
        }
        Ok(())
    }

    /// One transfer of a card that is up, and what it says of the card. A write is sent, not finished.
    fn transfer(&mut self, lba: u64, count: u32, write: bool) -> Result<(), isize> {
        self.touched = true;
        if write {
            return self.send(lba, count);
        }
        self.host.read(lba, count).map_err(|IoError::Fault| self.fault())?;
        self.faults = 0;
        Ok(())
    }

    /// RUN_READ and RUN_WRITE. After a write the card is `busy`, and the answer waits for it.
    fn run(&mut self, generation: u32, lba: u64, count: u8, addr: u32, write: bool) -> Result<Reply<'static>, isize> {
        let n = u32::from(count);
        self.range(generation, lba, n, write)?;
        if n == 0 || n > RUN_MAX as u32 {
            return Err(err::ERANGE);
        }
        let len = n * SECTOR as u32;
        if !addr.is_multiple_of(RUN_ALIGN as u32) || !self.host.owns(addr, len) {
            return Err(err::EFAULT);
        }
        // the buffer is the run's now
        self.staged = Staged::Nothing;
        if write {
            self.host.copy_in(addr, len);
        }
        self.transfer(lba, n, write)?;
        if write {
            return Ok(Reply::RunWritten);
        }
        self.host.copy_out(addr, len);
        Ok(Reply::RunRead)
    }

    /// A device fault: counted, and the card is `Failed` after `FAULT_LIMIT` in a row.
    fn fault(&mut self) -> isize {
        self.staged = Staged::Nothing;
        self.faults += 1;
        if self.faults >= FAULT_LIMIT {
            self.faults = 0;
            self.host.fail();
        }
        err::EIO
    }

    fn read(&mut self, generation: u32, lba: u64, part: u8) -> Result<Reply<'_>, isize> {
        self.range(generation, lba, 1, false)?;
        if part == 0 {
            self.staged = Staged::Nothing;
            self.transfer(lba, 1, false)?;
            self.staged = Staged::Read { generation, lba, next: 1 };
        } else if self.staged != (Staged::Read { generation, lba, next: part }) {
            self.staged = Staged::Nothing;
            return Err(err::EINVAL);
        } else {
            self.staged =
                if part + 1 < PARTS { Staged::Read { generation, lba, next: part + 1 } } else { Staged::Nothing };
        }
        let at = part as usize * PART_BYTES;
        Ok(Reply::Part { data: &self.host.buffer()[at..at + PART_BYTES] })
    }

    fn write(&mut self, generation: u32, lba: u64, part: u8, data: &[u8]) -> Result<Reply<'static>, isize> {
        self.range(generation, lba, 1, true)?;
        if part == 0 {
            self.staged = Staged::Nothing;
        } else if self.staged != (Staged::Write { generation, lba, next: part }) {
            self.staged = Staged::Nothing;
            return Err(err::EINVAL);
        }
        let at = part as usize * PART_BYTES;
        self.host.buffer()[at..at + PART_BYTES].copy_from_slice(data);
        self.touched = true;
        if part + 1 < PARTS {
            self.staged = Staged::Write { generation, lba, next: part + 1 };
            return Ok(Reply::Written);
        }
        self.staged = Staged::Nothing;
        self.transfer(lba, 1, true)?;
        self.settle()?;
        Ok(Reply::Written)
    }

    /// The card for a format of fs's own (#836). A kernel without a job source has nothing to guard.
    fn erase(&mut self, on: bool) -> Result<Reply<'static>, isize> {
        let (q, _) = self.host.jobs().ok_or(err::ENOTSUP)?;
        if on {
            q.claim_erase().map_err(|_| err::EBUSY)?;
        } else {
            q.erase_done();
        }
        Ok(Reply::Erase)
    }

    /// One of the job ops, answered into `buf` (whose request, `req`, is dead by the time the answer is written).
    fn job_call(&mut self, req: Request<'_>, h: lichen_abi::msg::Header, buf: &mut [u8; MSG_MAX]) -> SvcOut {
        let r =
            match req {
                Request::Job => self.host.jobs().ok_or(err::ENOTSUP).map(|(q, _)| {
                    let (kind, arg, path) = q.take();
                    reply(&Reply::Job { kind, arg, path }, h, buf)
                }),
                Request::Whois { pid } => {
                    let mut app = [0u8; APP_MAX];
                    self.host.whois(pid, &mut app).map(|n| {
                        let app = core::str::from_utf8(&app[..n.min(APP_MAX)]).unwrap_or("");
                        reply(&Reply::Who { app }, h, buf)
                    })
                }
                Request::JobRead { offset } => self.host.jobs().ok_or(err::ENOTSUP).and_then(|(q, staging)| {
                    q.read(staging, offset).map(|data| reply(&Reply::JobData { data }, h, buf))
                }),
                _ => Err(err::EINVAL),
            };
        r.unwrap_or_else(SvcOut::Fail)
    }

    /// One whole sector of the ready card, written with `byte`.
    fn fill_sector(&mut self, info: Info, lba: u64, byte: u8) -> Result<(), isize> {
        if lba >= info.sectors {
            return Err(err::ERANGE);
        }
        self.host.buffer().fill(byte);
        self.send(lba, 1)?;
        self.settle()
    }

    /// Damages the card on purpose (#836, the `sys-dev` console's `fs wipe`), so that the bench can show that each
    /// state is reported and left alone: `Blank` zeroes sector 0, `Foreign` fills it with junk, `Corrupt` zeroes the
    /// start of the system partition under an intact partition table (EINVAL without one). What fs had staged is
    /// dropped. Nothing else in the kernel writes the card by itself.
    pub fn wipe(&mut self, what: Volume) -> Result<(), isize> {
        let info = self.host.card();
        let info = self.ready(info.generation)?;
        if info.read_only {
            return Err(err::EROFS);
        }
        self.staged = Staged::Nothing;
        match what {
            Volume::Blank => self.fill_sector(info, 0, 0),
            Volume::Foreign => self.fill_sector(info, 0, 0xA7),
            Volume::Corrupt => {
                self.host.read(0, 1).map_err(|IoError::Fault| self.fault())?;
                let s = self.host.buffer();
                let signed = s[510] == 0x55 && s[511] == 0xAA && s[SYS_ENTRY + 4] == SYS_PARTITION;
                let start = [s[SYS_ENTRY + 8], s[SYS_ENTRY + 9], s[SYS_ENTRY + 10], s[SYS_ENTRY + 11]];
                let start = u64::from(u32::from_le_bytes(start));
                if !signed || start == 0 {
                    return Err(err::EINVAL);
                }
                (start..start + SUPERBLOCK_SECTORS).try_for_each(|lba| self.fill_sector(info, lba, 0))
            }
            Volume::Ok | Volume::Failed => Err(err::EINVAL),
        }
    }

    /// JOB_WRITE: `data` borrows the request, copied into the staging memory before the reply is written over it.
    fn job_write(&mut self, offset: u32, data: &[u8]) -> Result<Reply<'static>, isize> {
        let (q, staging) = self.host.jobs().ok_or(err::ENOTSUP)?;
        q.write(staging, offset, data).map(|()| Reply::JobWritten)
    }

    /// JOB_DONE: `text` borrows the request, so it is reported before the reply is written over it.
    fn job_done(&mut self, status: i32, text: &str) -> Result<Reply<'static>, isize> {
        let job = self.host.jobs().ok_or(err::ENOTSUP)?.0.done(status == 0).ok_or(err::ENOENT)?;
        self.host.job_report(job, status, text);
        Ok(Reply::JobDone)
    }

    fn shutdown(&mut self, done: bool) -> Reply<'static> {
        // a `done` nobody asked for changes nothing: the next power-off asks again
        if done && self.host.shutdown() == Shutdown::Wanted {
            // a write that fs gave up on may still be in the card, which must not lose its power now
            let _ = self.settle();
            self.host.synced();
        }
        Reply::Shutdown { wanted: self.host.shutdown() == Shutdown::Wanted }
    }

    fn reset(&mut self, generation: u32) -> Result<Reply<'static>, isize> {
        let i = self.host.card();
        // a card that is up (or coming up) needs no reset; one that is not there is probed by the kernel by itself
        if i.state != State::Failed {
            return Err(err::EBUSY);
        }
        if generation != i.generation {
            return Err(ESTALE);
        }
        let now = self.host.now_ms();
        let early = self.last_reset.is_some_and(|t| now.saturating_sub(t) < RESET_MIN_MS);
        if early || self.resets >= RESET_MAX {
            return Err(err::EAGAIN);
        }
        self.last_reset = Some(now);
        self.resets += 1;
        self.staged = Staged::Nothing;
        self.faults = 0;
        self.host.reprobe();
        Ok(Reply::Reset)
    }
}

fn reply(rep: &Reply<'_>, h: lichen_abi::msg::Header, buf: &mut [u8; MSG_MAX]) -> SvcOut {
    match encode_at(rep, h.version, h.txn, buf) {
        Ok(n) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
        Err(_) => SvcOut::Fail(err::EINVAL),
    }
}

impl<H: Host> Services for BlkSvc<H> {
    fn exists(&self, service: u16) -> bool {
        service == id::BLK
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
        // the manifest mask got the caller to the service; only the fs process may use it
        if !self.host.is_fs(c.pid) {
            return SvcOut::Fail(err::EPERM);
        }
        self.owner = c.pid;
        let Some(msg) = buf.get(..len) else { return SvcOut::Fail(err::EINVAL) };
        let (h, req) = match decode::<Request>(msg) {
            Ok((h, Ok(r))) => (h, r),
            Err(WireError::Version) => return SvcOut::Fail(err::ENOTSUP),
            _ => return SvcOut::Fail(err::EINVAL),
        };
        // these two answer into `buf` themselves; rebuilt here so that nothing of the request is borrowed any more
        match req {
            Request::Job => return self.job_call(Request::Job, h, buf),
            Request::JobRead { offset } => return self.job_call(Request::JobRead { offset }, h, buf),
            Request::Whois { pid } => return self.job_call(Request::Whois { pid }, h, buf),
            _ => {}
        }
        // A write's data borrows `buf`: it is copied into the host's staging buffer before the reply is written over it.
        let r = match req {
            Request::Info => {
                let mut i = self.host.card();
                // a new fs, whose predecessor's write is still in the card: a card that is coming up, for a moment
                if self.busy() && i.state == State::Ready {
                    i.state = State::Probing;
                }
                Ok(Reply::Info(i))
            }
            Request::Flush { generation } => self.ready(generation).map(|_| Reply::Flushed),
            Request::Reset { generation } => self.reset(generation),
            Request::Shutdown { done } => Ok(self.shutdown(done)),
            Request::Erase { on } => self.erase(on),
            Request::Write { generation, lba, part, data } => self.write(generation, lba, part, data),
            Request::JobDone { status, text } => self.job_done(status, text),
            Request::JobWrite { offset, data } => self.job_write(offset, data),
            Request::RunRead { generation, lba, count, addr } => self.run(generation, lba, count, addr, false),
            Request::RunWrite { generation, lba, count, addr } => {
                match self.run(generation, lba, count, addr, true) {
                    // (`run` made it busy)
                    Ok(_) => {
                        if let Some(b) = self.busy.as_mut() {
                            b.held = Some((c.client, h));
                        }
                        return SvcOut::Hold;
                    }
                    Err(e) => Err(e),
                }
            }
            Request::Job | Request::JobRead { .. } | Request::Whois { .. } => Err(err::EINVAL),
            // the reply borrows the host's buffer, not `buf`: the request is dead by now
            Request::Read { generation, lba, part } => {
                return match self.read(generation, lba, part) {
                    Ok(rep) => reply(&rep, h, buf),
                    Err(e) => SvcOut::Fail(e),
                };
            }
        };
        match r {
            Ok(rep) => reply(&rep, h, buf),
            Err(e) => SvcOut::Fail(e),
        }
    }

    /// The answer has nobody to go to any more. The card goes on, and so does the look at it.
    fn cancel(&mut self, _svc: u16, p: usize) -> Moved {
        if let Some(b) = self.busy.as_mut().filter(|b| b.held.is_some_and(|(q, _)| usize::from(q) == p)) {
            b.held = None;
        }
        Moved::NONE
    }

    /// A connection of the process that staged ended (fs died or restarted): what it had staged is not its successor's.
    /// Another process's connection (a refused caller, a second one) ending leaves it alone.
    fn closed(&mut self, _svc: u16, c: &ConnInfo) {
        if c.pid == self.owner {
            self.staged = Staged::Nothing;
            if let Some(job) = self.host.jobs().and_then(|(q, _)| {
                q.erase_done();
                q.consumer_gone()
            }) {
                self.host.job_lost(job);
            }
        }
    }

    fn rejected(&mut self, _svc: u16, _give: Moved) {}

    /// One look at a card that programs, and the answer to who waits for it.
    fn poll(&mut self, each: &mut dyn FnMut(u16, SvcEvent)) {
        let held = self.busy.and_then(|b| b.held);
        let Some(r) = self.outcome() else { return };
        let Some((p, h)) = held else { return };
        let p = usize::from(p);
        let buf = self.host.reply_buf(p);
        let n = match r {
            Ok(()) => encode_at(&Reply::RunWritten, h.version, h.txn, buf),
            Err(e) => encode_error(&h, e, buf),
        };
        // both fit any message buffer
        let len = n.unwrap_or(0) as u32;
        each(id::BLK, SvcEvent::Reply { p, len, give: Moved::NONE });
    }
}

#[cfg(test)]
mod tests;
