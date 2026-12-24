//! The fs process's side of the kernel's block service (#630, `svc::blk`): the card as a [`BlockDevice`] and a
//! [`Medium`]. Pure logic over a [`Transport`] (one IPC call with a bounded timeout in the process, the kernel's real
//! `BlkSvc` in the host tests), so the part protocol, the generation handling and the fault accounting are tested here.
//!
//! - A sector moves in `PARTS` messages (`svc::blk`); a transfer is complete or it failed, never half.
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
//!   goes through this client. A copy answers only while the card itself answered in the last `FRESH_US`, so a card that
//!   was pulled is noticed as before.
use crate::block::{BlockDevice, BlockError, Stamp, SECTOR};
use crate::server::{CardState, Medium};
use crate::MountToken;
use cache::Cache;
use core::cell::RefCell;
use lichen_abi::err;
use lichen_abi::msg::{decode, encode, Header, MSG_MAX};
use lichen_abi::svc::blk::{Info, Job, Reply, Request, State, APP_MAX, ESTALE, JOB_PATH_MAX, PARTS, PART_BYTES};

mod cache;

/// One request to the block service and its reply, in whole messages. `Err` is an errno: the service's own answer
/// (an error reply) or the transport's (ETIMEDOUT, EPIPE for a service that ended, ENODEV when nothing is connected).
pub trait Transport {
    /// Sends `msg`, waits (bounded) for the reply and returns its length in `reply`.
    fn call(&mut self, msg: &[u8], reply: &mut [u8; MSG_MAX]) -> Result<usize, isize>;
    /// Microseconds from any start, never backwards. None, no clock: every read goes to the card then.
    fn now_us(&mut self) -> Option<u64>;
}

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
    /// Sectors of the card that was attached last, and when it answered a read.
    cache: Cache,
    heard_us: Option<u64>,
}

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
            cache: Cache::new(),
            heard_us: None,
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

    /// What a failed transfer means to the engine; books the fault or the card change.
    fn failed(&mut self, e: isize) -> BlockError {
        self.cache.clear();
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

    fn read_one(&mut self, generation: u32, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        self.ready(generation)?;
        for part in 0..PARTS {
            let at = part as usize * PART_BYTES;
            let dst = out.get_mut(at..at + PART_BYTES).ok_or(BlockError::OutOfRange)?;
            let got = self.rpc(&Request::Read { generation, lba, part }, |r| match r {
                Reply::Part { data } if data.len() == PART_BYTES => {
                    dst.copy_from_slice(data);
                    Some(())
                }
                _ => None,
            });
            got.map_err(|e| self.failed(e))?;
        }
        self.heard_us = self.t.now_us();
        Ok(())
    }

    /// One sector that is read by itself: a folder, a table, the end of a file. From the copy if there is one.
    fn read_kept(&mut self, generation: u32, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
        if self.current
            && self.is_up(generation)
            && let (Some(now), Some(heard)) = (self.t.now_us(), self.heard_us)
            && now.wrapping_sub(heard) < FRESH_US
            && let Some(copy) = self.cache.get(lba)
        {
            out.copy_from_slice(copy);
            return Ok(());
        }
        self.read_one(generation, lba, out)?;
        self.cache.put(lba, out);
        Ok(())
    }

    fn write_one(&mut self, generation: u32, lba: u64, data: &[u8]) -> Result<(), BlockError> {
        self.writes = self.writes.wrapping_add(1);
        self.cache.forget(lba);
        if self.ready(generation)?.read_only {
            return Err(BlockError::ReadOnly);
        }
        for part in 0..PARTS {
            let at = part as usize * PART_BYTES;
            let chunk = data.get(at..at + PART_BYTES).ok_or(BlockError::OutOfRange)?;
            let req = Request::Write { generation, lba, part, data: chunk };
            let got = self.rpc(&req, |r| matches!(r, Reply::Written).then_some(()));
            got.map_err(|e| self.failed(e))?;
        }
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

impl<T: Transport> BlockDevice for BlkDev<'_, T> {
    fn sector_count(&self) -> u64 {
        self.blk.borrow().info.sectors
    }
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        if !buf.len().is_multiple_of(SECTOR) {
            return Err(BlockError::OutOfRange);
        }
        // A longer run is the inside of a file, which nobody reads twice soon: straight from the card, and no line is lost.
        if buf.len() == SECTOR {
            return self.blk.borrow_mut().read_kept(self.generation, lba, buf);
        }
        for (i, s) in buf.as_chunks_mut::<SECTOR>().0.iter_mut().enumerate() {
            let at = lba.checked_add(i as u64).ok_or(BlockError::OutOfRange)?;
            self.blk.borrow_mut().read_one(self.generation, at, s)?;
        }
        Ok(())
    }
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        if !buf.len().is_multiple_of(SECTOR) {
            return Err(BlockError::OutOfRange);
        }
        for (i, s) in buf.as_chunks::<SECTOR>().0.iter().enumerate() {
            let at = lba.checked_add(i as u64).ok_or(BlockError::OutOfRange)?;
            self.blk.borrow_mut().write_one(self.generation, at, s)?;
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
        self.blk.borrow_mut().cache.clear();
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
