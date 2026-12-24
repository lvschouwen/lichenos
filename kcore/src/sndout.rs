//! The sound output service (#874, `svc::id::SNDOUT`, protocol `svc::sndout`): the kernel's queue between the block in the
//! audio process's data memory and the DMA. Pure logic; core 0's serve loop calls `poll` once a pass and the router calls
//! `call_at`. The machine is behind `Host`.
//!
//! - **Who:** only the process at the audio service's place (`started`, the supervisor's word for index and pid): EPERM for
//!   anyone else, before the request is looked at.
//! - **The address** comes with START and is judged by the kernel's own books (`Host::owns`): aligned, and wholly inside that
//!   process's own data block. Never shared memory, never another range.
//! - **Reads only, and only in `poll`:** nothing here writes to the process's memory, and no interrupt handler is involved.
//! - **Forgotten with the process:** `ended` drops the address, the pid and the connection. The kernel calls it in the step
//!   that ends the process, whatever ended it, and the reaper gives the place away only in a later step. What was copied
//!   before plays out (30 ms at most) from the kernel's own memory. A new process starts with nothing in force.
//! - **Never a half-written block:** see `take`.
//! - **The chain ends by itself.** The DMA gets each block once, at the end of its list. Nothing queued means the list ends
//!   and the output stops; there is no ring that could repeat old sound while core 0 is busy.
use crate::ipc::{ConnInfo, Moved, SvcOut, MSG_MAX};
use core::sync::atomic::{fence, Ordering};
use lichen_abi::err;
use lichen_abi::msg::{decode, encode_at};

use lichen_abi::svc::sndout::{next_seq, Reply, Request, Status, BLOCK_ALIGN, BLOCK_BYTES, QUEUE};
use lichen_abi::wire::WireError;

/// The DMA blocks.
pub const BLOCKS: usize = QUEUE as usize;
/// The DMA descriptors: more than twice the blocks, so that the address of the last finished one, which the DMA keeps
/// showing until the next, is never taken for one that is queued now (`Chain::finished`).
pub const DESCS: usize = 8;
const _: () = assert!(DESCS > 2 * BLOCKS);
/// No block finished for this long although some are queued: the DMA is stuck, and the output starts over.
pub const STALL_MS: u32 = 50;
/// A block counts as finished when its last word left the DMA; the transmitter's own FIFO still holds the end of it. The
/// output stays on this long after the last one, or that end would be cut off. At least 3 ms with a clock of whole
/// milliseconds: more than 64 words of two samples (2.7 ms).
pub const TAIL_MS: u32 = 4;

/// What the service needs of the machine.
pub trait Host {
    /// The output was brought up and has not failed.
    fn present(&self) -> bool;
    /// The process whose window is in front, 0 for none.
    fn focus(&self) -> u32;
    /// Do `len` bytes at `addr` lie wholly inside one data block that process `index` owns itself (the allocator's book)?
    fn owns(&self, index: usize, addr: u32, len: u32) -> bool;
    /// The number in the block at `addr`, read with acquire ordering.
    fn seq(&self, addr: u32) -> u32;
    /// Copy the samples of the block at `addr` to DMA block `buf`.
    fn copy(&mut self, addr: u32, buf: usize);
    /// Descriptor `desc` is DMA block `buf` and the end of the list, behind `after`. `running`: the DMA works on the list.
    fn queue(&mut self, desc: usize, buf: usize, after: Option<usize>, running: bool);
    /// Clocks on, and play the list that begins at `desc`.
    fn start(&mut self, desc: usize);
    /// The descriptor the DMA finished last, if it is one of ours. It stays the same until the next one is finished.
    fn finished(&self) -> Option<usize>;
    /// Stop the DMA, and the clocks off.
    fn stop(&mut self);
}

/// Which descriptors and DMA blocks are queued: `len` of each, in order, up to the next one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Chain {
    next_desc: u8,
    next_buf: u8,
    len: u8,
}

impl Chain {
    pub const fn new() -> Chain {
        Chain { next_desc: 0, next_buf: 0, len: 0 }
    }
    pub const fn len(&self) -> usize {
        self.len as usize
    }
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub const fn is_full(&self) -> bool {
        self.len as usize == BLOCKS
    }
    /// The DMA block that is free next, if one is.
    pub fn free(&self) -> Option<usize> {
        (!self.is_full()).then_some(self.next_buf as usize)
    }
    /// The oldest queued descriptor.
    fn first(&self) -> usize {
        (self.next_desc as usize + DESCS - self.len as usize) % DESCS
    }
    /// Queue the free block: its descriptor, and the one before it when the queue is not empty.
    fn push(&mut self) -> (usize, Option<usize>) {
        let d = self.next_desc as usize;
        let after = (self.len > 0).then_some((d + DESCS - 1) % DESCS);
        self.next_desc = ((d + 1) % DESCS) as u8;
        self.next_buf = ((self.next_buf as usize + 1) % BLOCKS) as u8;
        self.len += 1;
        (d, after)
    }
    /// The DMA finished `desc` last: it and every one before it are done. How many that are. A descriptor from before the
    /// oldest queued one says nothing new.
    fn finished(&mut self, desc: usize) -> usize {
        let at = (desc + DESCS - self.first()) % DESCS;
        if at >= self.len as usize {
            return 0;
        }
        self.len -= at as u8 + 1;
        at + 1
    }
    /// Drop everything queued. The count of descriptors goes on, so what the DMA still shows stays old.
    fn clear(&mut self) {
        self.len = 0;
    }
}

/// The audio process, as the supervisor knows it.
#[derive(Clone, Copy)]
struct Owner {
    index: usize,
    pid: u32,
}

/// A START in force.
#[derive(Clone, Copy)]
struct Run {
    conn: u8,
    addr: u32,
    taken: u32,
    /// The queue was full since START: from here on an empty one is a block that came too late.
    filled: bool,
}

pub struct SndOut<H: Host> {
    host: H,
    owner: Option<Owner>,
    /// The connection to signal: the one the audio process called on last.
    conn: Option<u8>,
    run: Option<Run>,
    chain: Chain,
    running: bool,
    /// When the DMA last started or finished a block (ms, wrapping).
    moved_ms: u32,
    late: u32,
    /// The focus the audio process was told last.
    told: u32,
}

impl<H: Host> SndOut<H> {
    pub const fn new(host: H) -> Self {
        SndOut {
            host,
            owner: None,
            conn: None,
            run: None,
            chain: Chain::new(),
            running: false,
            moved_ms: 0,
            late: 0,
            told: 0,
        }
    }

    pub fn host(&mut self) -> &mut H {
        &mut self.host
    }

    /// The audio process's pid, as `started` gave it and until `ended`.
    pub fn owner(&self) -> Option<u32> {
        self.owner.map(|o| o.pid)
    }

    /// The audio service runs as process `index` with pid `pid`.
    pub fn started(&mut self, index: usize, pid: u32) {
        self.forget();
        self.owner = Some(Owner { index, pid });
    }

    /// Process `index` ended or was refused. Called before its memory can be anyone else's.
    pub fn ended(&mut self, index: usize) {
        if self.owner.is_some_and(|o| o.index == index) {
            self.forget();
        }
    }

    /// No owner, no address, no connection. What plays, plays out; what was only collected is dropped.
    fn forget(&mut self) {
        self.owner = None;
        self.conn = None;
        self.end_run();
    }

    fn end_run(&mut self) {
        self.run = None;
        if !self.running {
            self.chain.clear();
        }
    }

    /// Something plays or a START is in force. If not, `poll` needs no time and touches neither the DMA nor the process's
    /// memory: it only compares the focus.
    pub const fn busy(&self) -> bool {
        self.running || self.run.is_some()
    }

    /// One pass of core 0's serve loop. The connection to signal, if the audio process has something to look at.
    pub fn poll(&mut self, now_ms: u32) -> Option<u8> {
        if self.running {
            self.advance(now_ms);
        }
        let mut tell = self.take();
        if !self.running && self.run.is_some() && self.chain.is_full() {
            self.start(now_ms);
        }
        let focus = self.host.focus();
        if self.conn.is_some() && focus != self.told {
            self.told = focus;
            tell = true;
        }
        self.conn.filter(|_| tell)
    }

    /// Book what the DMA finished. An empty queue is the end of the list: the output stops once the last block is out
    /// (`TAIL_MS`).
    fn advance(&mut self, now_ms: u32) {
        if self.host.finished().is_some_and(|d| self.chain.finished(d) > 0) {
            self.moved_ms = now_ms;
            if self.chain.is_empty() {
                self.ran_dry();
            }
        }
        let still = now_ms.wrapping_sub(self.moved_ms);
        let on = if self.chain.is_empty() { still < TAIL_MS } else { still <= STALL_MS };
        if on && self.host.present() {
            return;
        }
        self.host.stop();
        self.running = false;
        self.chain.clear();
        self.ran_dry();
    }

    /// The output has nothing to play: late, once, unless the audio process wanted it (STOP) or had not filled the queue yet.
    fn ran_dry(&mut self) {
        if let Some(run) = self.run.as_mut().filter(|r| r.filled) {
            run.filled = false;
            self.late = self.late.wrapping_add(1);
        }
    }

    /// Copy the next block if it is finished and there is room.
    ///
    /// The audio process writes on core 1 while this runs on core 0. Its number goes to 0 before the first sample changes and
    /// to the block's own after the last one (`sndout::Block`, release order), so the number is read before the copy, with
    /// acquire order, and again after it: both the expected one means that no sample changed in between. Anything else is not
    /// a block yet and is looked at again in the next pass. No cache is written back or dropped for this: both cores read
    /// and write PSRAM through the one L1 data cache they share, so fences are enough.
    fn take(&mut self) -> bool {
        // the list ended and its last samples are on their way out: the next block begins a new list, after the stop
        if self.running && self.chain.is_empty() {
            return false;
        }
        let (Some(run), Some(buf)) = (self.run.as_mut(), self.chain.free()) else { return false };
        if !self.host.present() {
            return false;
        }
        let want = next_seq(run.taken);
        if self.host.seq(run.addr) != want {
            return false;
        }
        self.host.copy(run.addr, buf);
        // the copy's reads before the second look at the number
        fence(Ordering::Acquire);
        if self.host.seq(run.addr) != want {
            return false;
        }
        run.taken = want;
        let (desc, after) = self.chain.push();
        run.filled |= self.chain.is_full();
        self.host.queue(desc, buf, after, self.running);
        true
    }

    fn start(&mut self, now_ms: u32) {
        self.moved_ms = now_ms;
        self.running = true;
        self.host.start(self.chain.first());
    }

    fn status(&mut self) -> Status {
        self.told = self.host.focus();
        Status {
            present: self.host.present(),
            running: self.running,
            queued: self.chain.len() as u8,
            taken: self.run.map_or(0, |r| r.taken),
            late: self.late,
            focus: self.told,
        }
    }

    fn begin(&mut self, conn: u8, index: usize, addr: u32) -> Result<Reply, isize> {
        if !self.host.present() {
            return Err(err::ENODEV);
        }
        if self.run.is_some() {
            return Err(err::EBUSY);
        }
        if !addr.is_multiple_of(BLOCK_ALIGN) || !self.host.owns(index, addr, BLOCK_BYTES) {
            return Err(err::EFAULT);
        }
        self.run = Some(Run { conn, addr, taken: 0, filled: false });
        Ok(Reply::Started)
    }

    /// `now_ms`: for a sound shorter than the queue, which starts here.
    fn stop(&mut self, now_ms: u32) -> Reply {
        if self.run.take().is_some() && !self.running && !self.chain.is_empty() {
            self.start(now_ms);
        }
        Reply::Stopped
    }

    /// One call of the router, with the time.
    pub fn call_at(&mut self, c: &ConnInfo, buf: &mut [u8; MSG_MAX], len: usize, now_ms: u32) -> SvcOut {
        let Some(owner) = self.owner.filter(|o| o.pid == c.pid) else { return SvcOut::Fail(err::EPERM) };
        let (h, req) = match buf.get(..len).map(decode::<Request>) {
            Some(Ok((h, Ok(r)))) => (h, r),
            Some(Err(WireError::Version)) => return SvcOut::Fail(err::ENOTSUP),
            _ => return SvcOut::Fail(err::EINVAL),
        };
        self.conn = Some(c.conn);
        let rep = match req {
            Request::Status => Ok(Reply::Status(self.status())),
            Request::Start { addr } => self.begin(c.conn, owner.index, addr),
            Request::Stop => Ok(self.stop(now_ms)),
        };
        match rep.map(|r| encode_at(&r, h.version, h.txn, buf)) {
            Ok(Ok(n)) => SvcOut::Reply { len: n as u32, give: Moved::NONE },
            Ok(Err(_)) => SvcOut::Fail(err::EINVAL),
            Err(e) => SvcOut::Fail(e),
        }
    }

    /// The connection's last handle is gone: a START made on it ends as it does with the process.
    pub fn conn_closed(&mut self, conn: u8) {
        if self.conn == Some(conn) {
            self.conn = None;
        }
        if self.run.is_some_and(|r| r.conn == conn) {
            self.end_run();
        }
    }
}

#[cfg(test)]
mod tests;
