//! The fs process's side of the kernel's block service (#630, `svc::blk`): the card as a [`BlockDevice`] and a
//! [`Medium`]. Pure logic over a [`Transport`] (one IPC call with a bounded timeout in the process, the kernel's real
//! `BlkSvc` in the host tests), so the part protocol, the generation handling and the fault accounting are tested here.
//!
//! - Sectors move in runs of up to `RUN_MAX`, one message and one card command each (#830), a single sector too. A kernel
//!   from before the runs says so once, and each sector then moves in `PARTS` messages (`svc::blk`). A transfer is
//!   complete or it failed: what a failed one left behind is unknown.
//! - The card's state is cached (`card`) and refreshed by an INFO call only when it is not `Ready`, or after a transfer
//!   answered that the card changed or failed: a healthy transfer costs no extra call.
//! - A reply that says the card changed (`ESTALE`, `ENODEV`, `EAGAIN`) is `Io` to the engine but not a device fault; EIO,
//!   a timeout or a dead service are device faults (`Medium::faults`), which the server turns into a remount after a
//!   streak (`IO_STREAK`) and, through `Medium::failed`, a RESET asked of the kernel.
//! - Every call is bounded by the transport's timeout, so a dead or restarting kernel side or a hung card ends in an
//!   error, never in a wait without end.
//! - A device (`BlkDev`) belongs to the card that was up when it was attached. Once another one is there, or the same one
//!   was probed again, it is refused for good: what a mount still had to write never lands on the next card.
//! - The sectors read one by one last are kept (`cache`, #830): fs is the only writer of the card, and every handle on it
//!   goes through this client. Sectors that are read one after another come from the card together, and so does a run that
//!   was just written and is read back. A copy answers only while the card itself answered in the last `FRESH_US`, so a card that
//!   was pulled is noticed as before.
use crate::block::{BlockDevice, BlockError, Stamp, SECTOR};
use crate::server::{CardState, Medium};
use crate::MountToken;
use cache::Cache;
use core::cell::RefCell;
use lichen_abi::err;
use lichen_abi::msg::{decode, encode, Header, MSG_MAX};
use lichen_abi::svc::blk::{
    Info, Job, Reply, Request, State, APP_MAX, ESTALE, JOB_PATH_MAX, PARTS, PART_BYTES, RUN_MAX,
};

mod cache;

/// One request to the block service and its reply, in whole messages. `Err` is an errno: the service's own answer
/// (an error reply) or the transport's (ETIMEDOUT, EPIPE for a service that ended, ENODEV when nothing is connected).
pub trait Transport {
    /// Sends `msg`, waits (bounded) for the reply and returns its length in `reply`.
    fn call(&mut self, msg: &[u8], reply: &mut [u8; MSG_MAX]) -> Result<usize, isize>;
    /// Microseconds from any start, never backwards. None, no clock: every read goes to the card then.
    fn now_us(&mut self) -> Option<u64>;
    /// The block of this process's own memory that runs cross in, on a line of `RUN_ALIGN`, and the address the kernel knows it by.
    /// The kernel reads or writes it only within a `call`. None: there is none, and every sector goes in parts.
    fn run_block(&mut self) -> Option<(u32, &mut RunBlock)>;
}

/// The longest run of sectors one message moves.
pub const RUN_BYTES: usize = RUN_MAX * SECTOR;
pub type RunBlock = [u8; RUN_BYTES];

pub struct BlkClient<T: Transport> {
    t: T,
    txn: u32,
    info: Info,
    /// `info` is as the kernel said it last. False: it may be out of date, refresh before the next `card`.
    current: bool,
    /// Device faults so far (wrapping): `Medium::faults`.
    faults: u32,
    /// Times `card` found the kernel's card `Failed` (wrapping): a RESET is asked on the first and then every
    /// `RESET_EVERY`th, the kernel's own limit (`blksvc::RESET_MIN_MS`) bounding what actually reaches the card.
    failed_seen: u32,
    /// Sector writes tried so far (wrapping): `BlockDevice::stamp`.
    writes: u32,
    /// This kernel does not know the runs: sectors go in parts.
    parts: bool,
    /// Sectors of the card that was attached last, and when it answered a read.
    cache: Cache,
    heard_us: Option<u64>,
    /// What a run brought from the card is still in the run block: more copies, by the same rules.
    held: Span,
    /// The last run that was written: LittleFS reads it back at once, sector by sector.
    wrote: Span,
    /// The sector behind the last one that was read by itself from the card.
    next: u64,
}

/// `count` sectors from `first`; none when it is 0.
#[derive(Clone, Copy)]
struct Span {
    first: u64,
    count: usize,
}

impl Span {
    const NONE: Span = Span { first: 0, count: 0 };

    /// Where `lba` lies in it.
    fn at(self, lba: u64) -> Option<usize> {
        lba.checked_sub(self.first).and_then(|i| usize::try_from(i).ok()).filter(|i| *i < self.count)
    }
}

/// Sectors that follow each other are read together up to the next multiple of this: a block of LittleFS, a usual cluster of FAT.
const TOGETHER: u64 = 8;

/// `card` asks for a reset on every this-many sightings of a failed card.
pub const RESET_EVERY: u32 = 16;

/// A copy of a sector answers for the card this long after the card itself did.
pub const FRESH_US: u64 = 1_000_000;

const ABSENT: Info = Info { state: State::Absent, generation: 0, sectors: 0, read_only: false };

impl<T: Transport> BlkClient<T> {
    pub const fn new(t: T) -> Self {
        BlkClient {
            t,
            txn: 0,
            info: ABSENT,
            current: false,
            faults: 0,
            failed_seen: 0,
            writes: 0,
            parts: false,
            cache: Cache::new(),
            heard_us: None,
            held: Span::NONE,
            wrote: Span::NONE,
            next: 0,
        }
    }

    pub fn transport(&mut self) -> &mut T {
        &mut self.t
    }

    /// One call; the reply as `f` makes of it (the borrow of the buffer ends here).
    fn rpc<R>(&mut self, req: &Request<'_>, f: impl FnOnce(Reply<'_>) -> Option<R>) -> Result<R, isize> {
        self.txn = self.txn.wrapping_add(1).max(1);
        let mut out = [0u8; MSG_MAX];
        let n = encode(req, self.txn, &mut out).map_err(|_| err::EINVAL)?;
        let mut buf = [0u8; MSG_MAX];
        let len = self.t.call(&out[..n], &mut buf)?;
        let msg = buf.get(..len).ok_or(err::EPROTO)?;
        let (h, rep): (Header, _) = decode::<Reply>(msg).map_err(|e| e.errno())?;
        if h.txn != self.txn {
            return Err(err::EPROTO);
        }
        match rep {
            Err(code) => Err(code as isize),
            Ok(r) => f(r).ok_or(err::EPROTO),
        }
    }

    /// Ask the kernel how the card is. A service that cannot answer is "no card" for now.
    pub fn refresh(&mut self) -> Info {
        let got = self.rpc(&Request::Info, |r| if let Reply::Info(i) = r { Some(i) } else { None });
        self.info = match got {
            Ok(i) => i,
            Err(_) => Info { state: State::Absent, ..self.info },
        };
        self.current = true;
        self.info
    }

    fn fault(&mut self) {
        self.faults = self.faults.wrapping_add(1);
        self.current = false;
    }

    /// Nothing that was read before answers for the card any more.
    fn forget_all(&mut self) {
        self.cache.clear();
        (self.held, self.wrote, self.next) = (Span::NONE, Span::NONE, 0);
    }

    /// What a failed transfer means to the engine; books the fault or the card change.
    fn failed(&mut self, e: isize) -> BlockError {
        self.forget_all();
        match e {
            err::ERANGE => BlockError::OutOfRange,
            err::EROFS => BlockError::ReadOnly,
            // the card is not what the request was made for: not a fault of the device
            ESTALE | err::ENODEV | err::EAGAIN | err::EPERM => {
                self.current = false;
                BlockError::Io
            }
            _ => {
                self.fault();
                BlockError::Io
            }
        }
    }

    /// The card, while the one of `generation` is up.
    fn ready(&mut self, generation: u32) -> Result<Info, BlockError> {
        if !self.current || self.info.state != State::Ready {
            self.refresh();
        }
        if self.info.state == State::Failed {
            // the kernel gave the card up: that is a device fault to the engine, so the server's streak ends in a remount
            // and a RESET (rate-limited by the kernel)
            self.fault();
        }
        self.is_up(generation).then_some(self.info).ok_or(BlockError::Io)
    }

    fn is_up(&self, generation: u32) -> bool {
        self.info.state == State::Ready && self.info.generation == generation
    }

    /// Where a run of `len` bytes crosses, and what lay there is gone; None: in parts.
    fn run(&mut self, len: usize) -> Option<(u32, &mut [u8])> {
        self.held = Span::NONE;
        let (addr, block) = self.t.run_block().filter(|_| !self.parts)?;
        Some((addr, block.get_mut(..len)?))
    }

    /// The answer to a run, or None from a kernel that does not know the op: nothing was moved, and no other run is asked.
    fn answered(&mut self, r: Result<(), isize>) -> Option<Result<(), isize>> {
        self.parts = matches!(r, Err(err::EINVAL | err::ENOTSUP));
        (!self.parts).then_some(r)
    }

    /// `count` sectors, at most `RUN_MAX`, from the card into the run block, where they are `held`.
    fn try_read_run(&mut self, generation: u32, lba: u64, count: usize) -> Option<Result<(), isize>> {
        let (addr, _) = self.run(count * SECTOR)?;
        let req = Request::RunRead { generation, lba, count: count as u8, addr };
        let r = self.rpc(&req, |r| matches!(r, Reply::RunRead).then_some(()));
        if r.is_ok() {
            self.held = Span { first: lba, count };
            self.heard_us = self.t.now_us();
        }
        self.answered(r)
    }

    /// Sectors from `lba` out of the run block; false when it does not hold all of them.
    fn copy_held(&mut self, lba: u64, out: &mut [u8]) -> bool {
        let Some(i) = self.held.at(lba) else { return false };
        let from = self.t.run_block().and_then(|(_, b)| b.get(i * SECTOR..self.held.count * SECTOR)?.get(..out.len()));
        from.map(|b| out.copy_from_slice(b)).is_some()
    }

    fn try_write_run(&mut self, generation: u32, lba: u64, data: &[u8]) -> Option<Result<(), isize>> {
        let (addr, block) = self.run(data.len())?;
        block.copy_from_slice(data);
        let req = Request::RunWrite { generation, lba, count: (data.len() / SECTOR) as u8, addr };
        let r = self.rpc(&req, |r| matches!(r, Reply::RunWritten).then_some(()));
        self.answered(r)
    }

    fn read_parts(&mut self, generation: u32, lba: u64, out: &mut [u8; SECTOR]) -> Result<(), isize> {
        for (part, dst) in (0..PARTS).zip(out.as_chunks_mut::<PART_BYTES>().0) {
            self.rpc(&Request::Read { generation, lba, part }, |r| match r {
                Reply::Part { data } => {
                    *dst = data.try_into().ok()?;
                    Some(())
                }
                _ => None,
            })?;
        }
        Ok(())
    }

    fn write_parts(&mut self, generation: u32, lba: u64, data: &[u8; SECTOR]) -> Result<(), isize> {
        for (part, chunk) in (0..PARTS).zip(data.as_chunks::<PART_BYTES>().0) {
            let req = Request::Write { generation, lba, part, data: chunk };
            self.rpc(&req, |r| matches!(r, Reply::Written).then_some(()))?;
        }
        Ok(())
    }

    /// Whole sectors, at most `RUN_BYTES`, from the card itself.
    fn read_run(&mut self, generation: u32, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        self.ready(generation)?;
        let r = match self.try_read_run(generation, lba, out.len() / SECTOR) {
            Some(r) => r.and_then(|()| self.copy_held(lba, out).then_some(()).ok_or(err::EPROTO)),
            None => {
                (lba..).zip(out.as_chunks_mut::<SECTOR>().0).try_for_each(|(at, s)| self.read_parts(generation, at, s))
            }
        };
        r.map_err(|e| self.failed(e))?;
        self.heard_us = self.t.now_us();
        Ok(())
    }

    /// Sector `lba` and those that will be asked for after it, into the run block. False: `lba` is to be read by itself, because
    /// nothing says that there will be any, or because one of the others may be a bad one.
    fn read_together(&mut self, generation: u32, lba: u64) -> Result<bool, BlockError> {
        let back = self.wrote.first == lba && self.wrote.count > 1;
        let count = match lba == self.next && lba != 0 {
            _ if back => self.wrote.count,
            true => (TOGETHER - lba % TOGETHER) as usize,
            false => return Ok(false),
        };
        let inside = lba.checked_add(count as u64).is_some_and(|end| end <= self.info.sectors);
        if self.parts || !inside {
            return Ok(false);
        }
        self.wrote = Span::NONE;
        match self.try_read_run(generation, lba, count) {
            Some(Ok(())) => {
                self.next = lba + count as u64;
                Ok(true)
            }
            // what was just written and cannot be read: that is what the reader wants to know
            Some(Err(e)) if back => Err(self.failed(e)),
            // The kernel gives a card up after two failures in a row, and one bad sector must not cost everybody the card. The
            // sector before this one was read a moment ago: if it still can be, the kernel counts from the start again.
            Some(Err(_)) => {
                self.forget_all();
                self.current = matches!(self.try_read_run(generation, lba - 1, 1), Some(Ok(())));
                Ok(false)
            }
            None => Ok(false),
        }
    }

    /// One sector that is read by itself: a folder, a table, the end of a file. From the copy if there is one.
    fn read_kept(&mut self, generation: u32, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if self.current
            && self.is_up(generation)
            && let (Some(now), Some(heard)) = (self.t.now_us(), self.heard_us)
            && now.wrapping_sub(heard) < FRESH_US
        {
            if let Some(copy) = self.cache.get(lba) {
                out.copy_from_slice(copy);
                return Ok(());
            }
            if self.copy_held(lba, out) {
                self.cache.put(lba, out);
                return Ok(());
            }
        }
        self.ready(generation)?;
        if !(self.read_together(generation, lba)? && self.copy_held(lba, out)) {
            self.read_run(generation, lba, out)?;
            self.next = lba.wrapping_add(1);
        }
        self.cache.put(lba, out);
        Ok(())
    }

    /// Whole sectors, at most `RUN_BYTES`, to the card. Every one of them counts as written from here on, whatever comes of it.
    fn write_run(&mut self, generation: u32, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        let sectors = data.as_chunks::<SECTOR>().0;
        self.writes = self.writes.wrapping_add(sectors.len() as u32);
        for at in (lba..).take(sectors.len()) {
            self.cache.forget(at);
        }
        if self.ready(generation)?.read_only {
            return Err(BlockError::ReadOnly);
        }
        let r = match self.try_write_run(generation, lba, data) {
            Some(r) => r,
            None => (lba..).zip(sectors).try_for_each(|(at, s)| self.write_parts(generation, at, s)),
        };
        r.map_err(|e| self.failed(e))?;
        self.wrote = Span { first: lba, count: sectors.len() };
        Ok(())
    }

    /// The kernel's storage job (#836): its kind, argument and the length of the path written into `path`.
    /// `Err(ENOTSUP)`: this kernel has no job source.
    pub fn job(&mut self, path: &mut [u8; JOB_PATH_MAX]) -> Result<(Job, u32, usize), isize> {
        self.rpc(&Request::Job, |r| match r {
            Reply::Job { kind, arg, path: p } => {
                path.get_mut(..p.len())?.copy_from_slice(p.as_bytes());
                Some((kind, arg, p.len()))
            }
            _ => None,
        })
    }

    /// The taken job's staged data from `offset` into `out`: the bytes copied, 0 past the end.
    pub fn job_read(&mut self, offset: u32, out: &mut [u8]) -> Result<usize, isize> {
        self.rpc(&Request::JobRead { offset }, |r| match r {
            Reply::JobData { data } => {
                let n = data.len().min(out.len());
                out[..n].copy_from_slice(&data[..n]);
                Some(n)
            }
            _ => None,
        })
    }

    /// The next piece of a `Load` job's file, at `offset`.
    pub fn job_write(&mut self, offset: u32, data: &[u8]) -> Result<(), isize> {
        self.rpc(&Request::JobWrite { offset, data }, |r| matches!(r, Reply::JobWritten).then_some(()))
    }

    /// The installed id of the app behind `pid`, as the kernel knows it: its length in `out`, 0 for none.
    pub fn whois(&mut self, pid: u32, out: &mut [u8; APP_MAX]) -> Result<usize, isize> {
        self.rpc(&Request::Whois { pid }, |r| match r {
            Reply::Who { app } => {
                out.get_mut(..app.len())?.copy_from_slice(app.as_bytes());
                Some(app.len())
            }
            _ => None,
        })
    }

    pub fn job_done(&mut self, status: i32, text: &str) -> Result<(), isize> {
        self.rpc(&Request::JobDone { status, text }, |r| matches!(r, Reply::JobDone).then_some(()))
    }

    /// Asks the kernel for the card before a format (`on`) or gives it back (#836). Err(EBUSY) while something uses it.
    pub fn erase_claim(&mut self, on: bool) -> Result<(), isize> {
        match self.rpc(&Request::Erase { on }, |r| matches!(r, Reply::Erase).then_some(())) {
            // a kernel with no job source has nothing else that uses the card
            Err(err::ENOTSUP) => Ok(()),
            r => r,
        }
    }

    /// The power-off handshake (#631): says `done` when the volume is flushed; true while a power-off waits for it.
    pub fn shutdown(&mut self, done: bool) -> bool {
        let r = self.rpc(&Request::Shutdown { done }, |r| match r {
            Reply::Shutdown { wanted } => Some(wanted),
            _ => None,
        });
        r.unwrap_or(false)
    }

    /// Ask the kernel to probe the card again; the next `card` shows the outcome.
    pub fn reset(&mut self) {
        let generation = self.info.generation;
        let _ = self.rpc(&Request::Reset { generation }, |r| matches!(r, Reply::Reset).then_some(()));
        self.current = false;
    }

    /// The card as the server's `Medium` reports it.
    pub fn card(&mut self) -> CardState {
        if !self.current || self.info.state != State::Ready {
            self.refresh();
        }
        // The kernel gave the card up (repeated faults) and only a reset brings it back: ask, without waiting for a
        // volume's request streak, which a card that nobody has mounted never produces.
        if self.info.state == State::Failed {
            self.failed_seen = self.failed_seen.wrapping_add(1);
            if self.failed_seen % RESET_EVERY == 1 {
                self.reset();
                self.refresh();
            }
        }
        let i = self.info;
        let up = i.state == State::Ready;
        CardState {
            present: up,
            sectors: if up { i.sectors } else { 0 },
            write_protected: i.read_only,
            generation: i.generation,
        }
    }

    pub fn faults(&self) -> u32 {
        self.faults
    }
}

/// The client behind a `RefCell`, shared by the medium and the device the engine owns while a volume is mounted. One
/// thread, and no borrow outlives a call, so the cell never trips.
pub type Shared<T> = RefCell<BlkClient<T>>;

/// The sectors of the card that was up at `attach`, and of no other, through the shared client.
pub struct BlkDev<'m, T: Transport> {
    blk: &'m Shared<T>,
    generation: u32,
}

/// The device is a handle on the shared client: a clone is another handle (the hybrid mount gives each volume one).
impl<T: Transport> Clone for BlkDev<'_, T> {
    fn clone(&self) -> Self {
        BlkDev { ..*self }
    }
}

/// `len` bytes from `lba` are whole sectors, and there are numbers for all of them (and for one run more: `step_by` looks ahead).
fn whole(lba: u64, len: usize) -> Result<(), BlockError> {
    let end = lba.checked_add((len / SECTOR + RUN_MAX) as u64);
    (len.is_multiple_of(SECTOR) && end.is_some()).then_some(()).ok_or(BlockError::OutOfRange)
}

impl<T: Transport> BlockDevice for BlkDev<'_, T> {
    fn sector_count(&self) -> u64 {
        self.blk.borrow().info.sectors
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        whole(lba, buf.len())?;
        // A longer run is the inside of a file, which nobody reads twice soon: straight from the card, and no line is lost.
        if buf.len() == SECTOR {
            return self.blk.borrow_mut().read_kept(self.generation, lba, buf);
        }
        for (at, run) in (lba..).step_by(RUN_MAX).zip(buf.chunks_mut(RUN_BYTES)) {
            self.blk.borrow_mut().read_run(self.generation, at, run)?;
        }
        Ok(())
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        whole(lba, buf.len())?;
        for (at, run) in (lba..).step_by(RUN_MAX).zip(buf.chunks(RUN_BYTES)) {
            self.blk.borrow_mut().write_run(self.generation, at, run)?;
        }
        Ok(())
    }
    fn writable(&self) -> bool {
        !self.blk.borrow().info.read_only
    }
    /// `None` after a transfer that failed: the kernel has not said since which card is up.
    fn stamp(&self) -> Option<Stamp> {
        let c = self.blk.borrow();
        let up = c.current && c.info.state == State::Ready;
        up.then_some(Stamp { generation: c.info.generation, writes: c.writes })
    }
}

/// The card for the server: `attach` hands out the device and the mount token.
pub struct BlkMedium<'m, T: Transport, K = MountToken> {
    blk: &'m Shared<T>,
    /// The one mount token, lent for one mount at a time (`Medium::attach`'s contract).
    token: fn() -> &'m mut K,
}

impl<'m, T: Transport, K> BlkMedium<'m, T, K> {
    pub const fn new(blk: &'m Shared<T>, token: fn() -> &'m mut K) -> Self {
        BlkMedium { blk, token }
    }
}

impl<'m, T: Transport, K> Medium<'m> for BlkMedium<'m, T, K> {
    type Dev = BlkDev<'m, T>;
    type Token = K;
    fn card(&self) -> CardState {
        self.blk.borrow_mut().card()
    }
    fn attach(&mut self) -> Option<(BlkDev<'m, T>, &'m mut K)> {
        self.look_again();
        let Info { state, generation, .. } = self.blk.borrow().info;
        (state == State::Ready).then(|| (BlkDev { blk: self.blk, generation }, (self.token)()))
    }
    fn look_again(&mut self) {
        self.blk.borrow_mut().forget_all();
    }
    fn failed(&mut self) {
        self.blk.borrow_mut().reset();
    }
    fn erase_claim(&mut self, on: bool) -> Result<(), isize> {
        self.blk.borrow_mut().erase_claim(on)
    }
    fn faults(&self) -> u32 {
        self.blk.borrow().faults()
    }
    fn app_of(&mut self, pid: u32, out: &mut [u8; APP_MAX]) -> Result<usize, isize> {
        self.blk.borrow_mut().whois(pid, out)
    }
}

#[cfg(test)]
mod tests;
