//! The C6 ROM loader protocol (#719): the C6 recovery path. The P4 holds the C6 in download mode and talks to its ROM
//! loader over UART: identify the chip, refuse a secured one, read and MD5 its flash, and write a part from the c6img
//! bundle. Pure and non-blocking: `Session` is a step machine the kernel drives with `next_tx` (bytes to send),
//! `feed_rx` (bytes received) and `poll(now, io)` (progress, done or error); it never waits, owns no hardware and
//! borrows nothing between calls, so it can live in a static.
//!
//! Wire format (SLIP frames; a request is direction 0, op, payload length u16, checksum u32, payload; a reply is
//! direction 1, op, length u16, value u32, data with the status after the expected data). The numbers are taken from
//! the facts in esptool 5.7.0 (IDF 6.1's env: loader.py, targets/esp32c6.py), read for protocol facts only; esptool
//! (GPL-2.0+) is not a source of code: none was copied. None of it has run against a real C6 yet: every protocol number here is UNPROVEN until the C0 bench (#720).
//!
//! Allowlist (the security boundary): `Cmd` is the only way to build a request and has exactly SYNC, READ_REG (only
//! the `Reg` addresses), GET_SECURITY_INFO, CHANGE_BAUDRATE, SPI_ATTACH, SPI_SET_PARAMS (8 MB), FLASH_BEGIN,
//! FLASH_DATA (1 KB blocks), FLASH_END (no reboot), SPI_FLASH_MD5 and READ_FLASH_SLOW (64 B). There is no
//! WRITE_REG and no MEM_*: no register write and no RAM upload, so no eFuse-controller write path exists.
//!
//! Flash jobs (`Md5`, `Read`, `Write`, `FlashEnd`) are refused until an `Info` job has seen a C6 with secure boot,
//! flash encryption and secure download all off.

mod part;
mod wire;
pub use part::{crc32, stage_writes, Checked, Part, PartCheck, PreRead, Streamed, Verified};
pub use wire::*;
use wire::{in_flash, seal_flash_data, DATA_HDR, HDR, ROM_INVALID_RECV_MSG};

/// SYNC attempts before `Info` gives up (the ROM may still be printing its boot text after the reset).
const SYNC_TRIES: u8 = 10;
/// A write's phases (`Session::phase`): in one pass; or head last (`Streamed::head_last`): the first sector erased, the
/// rest written, the first sector written.
const ONE: u8 = 0;
const BLANK: u8 = 1;
const REST: u8 = 2;
const HEAD: u8 = 3;
/// Frames that are not the awaited reply (the extra SYNC replies, noise) tolerated per command.
const MAX_STRAY: u16 = 100;

/// What `Info` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChipInfo {
    pub magic: u32,
    pub flags: u32,
    pub crypt_cnt: u8,
    pub key_purposes: [u8; 7],
    pub chip_id: u32,
    pub api_version: u32,
}

impl ChipInfo {
    /// GET_SECURITY_INFO's 20 bytes: flags u32, crypt count u8, 7 key purposes, chip id u32, API version u32.
    pub fn parse(magic: u32, d: &[u8]) -> Option<ChipInfo> {
        let w = |i: usize| u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
        if d.len() < 20 {
            return None;
        }
        let mut key_purposes = [0u8; 7];
        key_purposes.copy_from_slice(&d[5..12]);
        Some(ChipInfo { magic, flags: w(0), crypt_cnt: d[4], key_purposes, chip_id: w(12), api_version: w(16) })
    }

    /// Refuse anything but an unsecured C6. Flash encryption is on when the crypt count has an odd number of bits
    /// set (the IDF rule); secure download mode would refuse the flash reads.
    pub fn check(&self) -> Result<(), RomError> {
        if self.chip_id != CHIP_ID_C6 {
            return Err(RomError::WrongChip(self.chip_id));
        }
        if self.flags & FLAG_SECURE_BOOT != 0 {
            return Err(RomError::SecureBoot);
        }
        if self.crypt_cnt.count_ones() % 2 == 1 {
            return Err(RomError::FlashEncryption);
        }
        if self.flags & FLAG_SECURE_DOWNLOAD != 0 {
            return Err(RomError::SecureDownload);
        }
        Ok(())
    }
}

/// The caller's side of the data, passed to every `poll` (so a session holds no borrow and can be a static): where
/// `write` takes the part's bytes from (the c6img partition) and where `read` puts the C6's flash. A `false` fails the
/// job. The defaults refuse, so a caller implements only what its jobs use.
pub trait Io {
    /// `buf.len()` bytes of the part being written, from `offset` within the part.
    fn part(&mut self, _offset: u32, _buf: &mut [u8]) -> bool {
        false
    }
    /// Bytes `read` got from the C6's flash at `addr`.
    fn data(&mut self, _addr: u32, _bytes: &[u8]) -> bool {
        false
    }
    /// A 64 KB block at `addr` that the ROM's MD5 shows erased (not read).
    fn erased(&mut self, _addr: u32, _len: u32) -> bool {
        false
    }
    /// Are `len` bytes of the part from `offset` there to be read now? A streamed source (`Job::Stream`) answers
    /// false while its next window is still on its way: the block waits, no request is sent and no deadline runs.
    fn ready(&mut self, _offset: u32, _len: u32) -> bool {
        true
    }
}

/// For jobs that move no data (`Info`, `ChangeBaud`, `Md5`, `FlashEnd`).
pub struct NoIo;
impl Io for NoIo {}

/// A job for the session.
#[derive(Debug, PartialEq, Eq)]
pub enum Job {
    /// SYNC, GET_SECURITY_INFO, the chip-detect word; refuses a secured or foreign chip before anything else.
    Info,
    /// CHANGE_BAUDRATE: on `Done(Baud)` the caller switches its UART (the ROM replies at the old rate).
    ChangeBaud(u32),
    Md5 {
        addr: u32,
        len: u32,
    },
    /// Read `len` bytes from `addr` into `Io::data`, reporting 64 KB blocks whose MD5 says erased to `Io::erased`.
    Read {
        addr: u32,
        len: u32,
    },
    /// Erase and write a part whose bytes passed `PartCheck` (nothing else makes a `Verified`, so an unchecked or
    /// corrupt part never reaches FLASH_BEGIN), reading them again from `Io::part`; the bytes are checked against the
    /// CRC once more as they are sent, then the ROM's MD5 of the range against the part's MD5.
    Write(Verified),
    /// Erase and write a part in one pass from `Io::part`, the bytes CRC-checked as they are sent (the last block is
    /// withheld on a mismatch: `PartCrc`), then the ROM's MD5 of the range against the part's. FLASH_BEGIN erases the
    /// range before any byte is known: see `Streamed` for where that is allowed.
    Stream(Streamed),
    /// FLASH_END with "no reboot": per the pinned source the ROM then leaves the loader and runs the flashed app, so
    /// it is never part of `Write` (whose MD5 check needs the loader) and is the last thing a restore sends, if
    /// anything. Afterwards the session needs a new `Info`.
    FlashEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Info(ChipInfo),
    Baud(u32),
    Md5([u8; 16]),
    /// How many 64 KB blocks were skipped as erased.
    Read {
        erased_blocks: u32,
    },
    Written,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Poll {
    Idle,
    Progress { done: u32, total: u32 },
    Done(Outcome),
    Failed(RomError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Info,
    Baud,
    Md5,
    Read,
    Write,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Sync,
    ChipMagic,
    SecInfo,
    Baud,
    Attach,
    SetParams,
    Md5,
    BlockMd5,
    ReadChunk,
    Begin,
    Data,
    Verify,
    End,
}

/// The step machine. About 1.2 KB: the request buffer (one 1 KB block), the frame decoder and the kept reply.
pub struct Session {
    kind: Option<Kind>,
    step: Step,
    // job parameters and progress
    addr: u32,
    len: u32,
    md5: [u8; 16],
    crc_want: u32,
    crc: u32,
    /// The write is a `Stream`: a CRC mismatch is the source's (`PartCrc`), not a change since a check.
    streamed: bool,
    /// A head-last stream's CRCs (head sector, rest) and the write's phase (`ONE` for a write in one pass).
    head_last: [u32; 2],
    phase: u8,
    /// The range of the part the current FLASH_BEGIN covers, from the part's start.
    lo: u32,
    hi: u32,
    new_baud: u32,
    pos: u32,
    block_end: u32,
    seq: u32,
    erased: u32,
    info: ChipInfo,
    // the request in flight
    raw: [u8; RAW_MAX],
    raw_len: usize,
    tx_at: usize,
    tx_active: bool,
    esc_pending: Option<u8>,
    waiting: Option<Op>,
    issued: bool,
    deadline: u64,
    sync_tries: u8,
    strays: u16,
    // the reply
    rx: SlipDecoder,
    reply: [u8; RX_MAX],
    reply_len: usize,
    reply_value: u32,
    have_reply: bool,
    failed: Option<RomError>,
    // link state
    baud: u32,
    attached: bool,
    verified: bool,
}

impl Session {
    /// A session over a UART at `baud` (the ROM auto-bauds on SYNC).
    pub const fn new(baud: u32) -> Session {
        Session {
            kind: None,
            step: Step::Sync,
            addr: 0,
            len: 0,
            md5: [0; 16],
            crc_want: 0,
            crc: 0,
            streamed: false,
            head_last: [0; 2],
            phase: ONE,
            lo: 0,
            hi: 0,
            new_baud: 0,
            pos: 0,
            block_end: 0,
            seq: 0,
            erased: 0,
            info: ChipInfo { magic: 0, flags: 0, crypt_cnt: 0, key_purposes: [0; 7], chip_id: 0, api_version: 0 },
            raw: [0; RAW_MAX],
            raw_len: 0,
            tx_at: 0,
            tx_active: false,
            esc_pending: None,
            waiting: None,
            issued: false,
            deadline: 0,
            sync_tries: 0,
            strays: 0,
            rx: SlipDecoder::new(),
            reply: [0; RX_MAX],
            reply_len: 0,
            reply_value: 0,
            have_reply: false,
            failed: None,
            baud,
            attached: false,
            verified: false,
        }
    }

    /// `new(baud)` in place, for a session that lives in a static or a PSRAM block: a kernel stack never holds the
    /// 1.2 KB of a fresh one (#734). The buffers keep their bytes, their lengths go to 0. The pattern names every
    /// field, so a new field cannot be left out.
    pub fn restart(&mut self, baud: u32) {
        let Session {
            kind,
            step,
            addr,
            len,
            md5,
            crc_want,
            crc,
            streamed,
            head_last,
            phase,
            lo,
            hi,
            new_baud,
            pos,
            block_end,
            seq,
            erased,
            info,
            raw: _,
            raw_len,
            tx_at,
            tx_active,
            esc_pending,
            waiting,
            issued,
            deadline,
            sync_tries,
            strays,
            rx,
            reply: _,
            reply_len,
            reply_value,
            have_reply,
            failed,
            baud: rate,
            attached,
            verified,
        } = self;
        (*kind, *step, *addr, *len, *md5, *crc_want, *crc, *new_baud) = (None, Step::Sync, 0, 0, [0; 16], 0, 0, 0);
        (*streamed, *head_last, *phase, *lo, *hi) = (false, [0; 2], ONE, 0, 0);
        (*pos, *block_end, *seq, *erased) = (0, 0, 0, 0);
        *info = ChipInfo { magic: 0, flags: 0, crypt_cnt: 0, key_purposes: [0; 7], chip_id: 0, api_version: 0 };
        (*raw_len, *tx_at, *tx_active, *esc_pending, *waiting, *issued) = (0, 0, false, None, None, false);
        (*deadline, *sync_tries, *strays) = (0, 0, 0);
        rx.reset();
        (*reply_len, *reply_value, *have_reply, *failed) = (0, 0, false, None);
        (*rate, *attached, *verified) = (baud, false, false);
    }

    pub fn baud(&self) -> u32 {
        self.baud
    }

    /// The op whose reply is awaited, if a request is in flight (#720: the kernel's UART pump runs a little past its
    /// budget for a READ_FLASH_SLOW reply, whose 64 data bytes could otherwise overflow the RX FIFO between passes).
    pub fn waiting(&self) -> Option<Op> {
        self.waiting
    }

    /// A job waits for its source (`Io::ready` said no): nothing is in flight, so a pump can stop until the source has
    /// more (#734).
    pub fn starved(&self) -> bool {
        self.kind.is_some() && !self.issued && !self.tx_active && self.failed.is_none() && !self.have_reply
    }

    /// Has an `Info` job passed (flash jobs allowed)?
    pub fn verified(&self) -> bool {
        self.verified
    }

    /// Start a job. Flash jobs need a passed `Info`; their ranges are checked here, before anything is sent.
    pub fn start(&mut self, job: Job) -> Result<(), RomError> {
        if self.kind.is_some() {
            return Err(RomError::Busy);
        }
        let flash = !matches!(job, Job::Info | Job::ChangeBaud(_));
        if flash && !self.verified {
            return Err(RomError::NotVerified);
        }
        let (kind, step) = match job {
            Job::Info => {
                // a new SYNC is a new link: attach and verify again
                (self.attached, self.verified) = (false, false);
                (Kind::Info, Step::Sync)
            }
            Job::ChangeBaud(b) if b > 0 => {
                self.new_baud = b;
                (Kind::Baud, Step::Baud)
            }
            Job::Md5 { addr, len } if in_flash(addr, len) => self.set_range(Kind::Md5, addr, len, Step::Md5),
            Job::Read { addr, len } if in_flash(addr, len) => self.set_range(Kind::Read, addr, len, Step::BlockMd5),
            // `PartCheck::finish` checked the geometry: sector-aligned, whole words (the ROM path pads to 4 B before
            // the erase and the MD5), inside the 8 MB
            Job::Write(v) => self.set_write(v.part(), false, None),
            Job::Stream(s) => self.set_write(s.part(), true, s.crcs()),
            Job::FlashEnd => (Kind::End, Step::End),
            _ => return Err(RomError::BadArg),
        };
        self.kind = Some(kind);
        (self.seq, self.erased, self.sync_tries) = (0, 0, 0);
        (self.issued, self.have_reply, self.failed) = (false, false, None);
        self.step = if flash && !self.attached && kind != Kind::End { Step::Attach } else { step };
        if self.step == Step::BlockMd5 {
            // a read starts on a whole 64 KB block or on a partial one (len > 0, so never done here)
            self.read_next_step();
        }
        Ok(())
    }

    fn set_write(&mut self, p: Part, streamed: bool, head_last: Option<[u32; 2]>) -> (Kind, Step) {
        (self.md5, self.streamed) = (p.md5, streamed);
        (self.head_last, self.phase) = match head_last {
            Some(c) => (c, BLANK),
            None => ([p.crc32; 2], ONE),
        };
        let r = self.set_range(Kind::Write, p.offset, p.len, Step::Begin);
        self.enter();
        r
    }

    /// The current phase's range, CRC and position (a write in one pass: the whole part, the part's CRC).
    fn enter(&mut self) {
        let head = self.len.min(SECTOR);
        (self.lo, self.hi) = match self.phase {
            ONE => (0, self.len),
            REST => (head, self.len),
            _ => (0, head),
        };
        self.crc_want = self.head_last[usize::from(self.phase == REST)];
        (self.crc, self.pos, self.seq) = (0, self.lo, 0);
    }

    fn set_range(&mut self, kind: Kind, addr: u32, len: u32, first: Step) -> (Kind, Step) {
        (self.addr, self.len, self.pos) = (addr, len, if kind == Kind::Read { addr } else { 0 });
        (kind, first)
    }

    /// Up to `out.len()` bytes of the request in flight, SLIP-encoded; 0 when there is nothing to send.
    pub fn next_tx(&mut self, out: &mut [u8]) -> usize {
        let mut n = 0;
        while n < out.len() {
            if let Some(b) = self.esc_pending.take() {
                out[n] = b;
                n += 1;
                continue;
            }
            if !self.tx_active {
                break;
            }
            out[n] = if self.tx_at == 0 {
                SLIP_END
            } else if self.tx_at <= self.raw_len {
                match self.raw[self.tx_at - 1] {
                    SLIP_END => (SLIP_ESC, self.esc_pending = Some(SLIP_ESC_END)).0,
                    SLIP_ESC => (SLIP_ESC, self.esc_pending = Some(SLIP_ESC_ESC)).0,
                    b => b,
                }
            } else {
                self.tx_active = false;
                SLIP_END
            };
            self.tx_at += 1;
            n += 1;
        }
        n
    }

    /// Bytes from the UART. Never blocks and never fails: a problem is reported by the next `poll`.
    pub fn feed_rx(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if let Some(n) = self.rx.push(b) {
                self.on_frame(n);
            }
        }
    }

    fn on_frame(&mut self, n: usize) {
        let Some(r) = parse_reply(&self.rx.buf[..n]) else { return self.stray() };
        let Some(want) = self.waiting else { return };
        if r.op == want as u8 {
            self.reply_len = r.data.len();
            self.reply[..r.data.len()].copy_from_slice(r.data);
            self.reply_value = r.value;
            self.have_reply = true;
            self.waiting = None;
        } else if r.data.len() >= 2 && r.data[0] != 0 && r.data[1] == ROM_INVALID_RECV_MSG {
            self.failed.get_or_insert(RomError::Rejected(want));
        } else {
            self.stray();
        }
    }

    fn stray(&mut self) {
        if self.waiting.is_some() {
            self.strays += 1;
            if self.strays > MAX_STRAY {
                self.failed.get_or_insert(RomError::Stray);
            }
        }
    }

    /// Drive the job: issue the next request, take a reply, or time out. `now` in microseconds, monotonic.
    pub fn poll(&mut self, now: u64, io: &mut dyn Io) -> Poll {
        if self.kind.is_none() {
            return Poll::Idle;
        }
        if let Some(e) = self.failed.take() {
            return self.finish(Err(e));
        }
        if self.have_reply {
            self.have_reply = false;
            self.issued = false;
            match self.on_reply(io) {
                Ok(Some(o)) => return self.finish(Ok(o)),
                Ok(None) => {}
                Err(e) => return self.finish(Err(e)),
            }
        } else if self.issued && now >= self.deadline {
            let op = self.waiting.unwrap_or(Op::Sync);
            if self.step == Step::Sync && self.sync_tries < SYNC_TRIES {
                self.issued = false;
            } else {
                return self.finish(Err(RomError::Timeout(op)));
            }
        }
        if !self.issued
            && let Err(e) = self.issue(now, io)
        {
            return self.finish(Err(e));
        }
        let (done, total) = self.progress();
        Poll::Progress { done, total }
    }

    fn finish(&mut self, r: Result<Outcome, RomError>) -> Poll {
        (self.kind, self.waiting) = (None, None);
        (self.tx_active, self.esc_pending, self.issued) = (false, None, false);
        match r {
            Ok(o) => Poll::Done(o),
            Err(e) => {
                // A secured chip is never verified. After a lost reply (timeout, noise, a rejected request) a late
                // reply could be taken for the next request with the same op and shift every reply after it, so
                // the link must be re-synced: a new `Info` (SYNC) before the next flash job.
                if matches!(
                    e,
                    RomError::WrongChip(_)
                        | RomError::SecureBoot
                        | RomError::FlashEncryption
                        | RomError::SecureDownload
                        | RomError::Timeout(_)
                        | RomError::Stray
                        | RomError::Rejected(_)
                ) {
                    (self.verified, self.attached) = (false, false);
                }
                Poll::Failed(e)
            }
        }
    }

    fn progress(&self) -> (u32, u32) {
        match self.kind {
            Some(Kind::Read) => (self.pos - self.addr, self.len),
            Some(Kind::Write) => (self.pos, self.len),
            _ => (0, 1),
        }
    }

    /// The request of the current step, into `raw`; arms the deadline. Ok(false): nothing sent yet (a streamed
    /// block whose bytes are not there).
    fn issue(&mut self, now: u64, io: &mut dyn Io) -> Result<bool, RomError> {
        let (cmd, size) = match self.step {
            Step::Sync => {
                self.sync_tries += 1;
                (Cmd::Sync, 0)
            }
            Step::ChipMagic => (Cmd::ReadReg(Reg::ChipMagic), 0),
            Step::SecInfo => (Cmd::GetSecurityInfo, 0),
            Step::Baud => (Cmd::ChangeBaudrate(self.new_baud), 0),
            Step::Attach => (Cmd::SpiAttach, 0),
            Step::SetParams => (Cmd::SpiSetParams, 0),
            Step::Md5 | Step::Verify => (Cmd::SpiFlashMd5 { addr: self.addr, size: self.len }, self.len),
            Step::BlockMd5 => (Cmd::SpiFlashMd5 { addr: self.pos, size: MD5_BLOCK }, MD5_BLOCK),
            Step::ReadChunk => (Cmd::ReadFlashSlow { addr: self.pos, len: self.chunk() }, 0),
            Step::Begin => {
                (Cmd::FlashBegin { offset: self.addr + self.lo, size: self.hi - self.lo }, self.hi - self.lo)
            }
            Step::Data => return self.issue_data(now, io),
            Step::End => (Cmd::FlashEnd, 0),
        };
        let n = cmd.encode(&mut self.raw)?;
        self.arm(cmd.op(), n, size, now);
        Ok(true)
    }

    /// The next FLASH_DATA block, read from the source straight into the request buffer, once it is there.
    fn issue_data(&mut self, now: u64, io: &mut dyn Io) -> Result<bool, RomError> {
        let n = (self.hi - self.pos).min(BLOCK as u32) as usize;
        if !io.ready(self.pos, n as u32) {
            return Ok(false);
        }
        let data = &mut self.raw[HDR + DATA_HDR..HDR + DATA_HDR + n];
        if !io.part(self.pos, data) {
            return Err(RomError::Source);
        }
        // the source is read twice (check, then write): a change in between is caught before the last block goes out
        self.crc = crc32(self.crc, data);
        if self.pos + n as u32 == self.hi && self.crc != self.crc_want {
            return Err(if self.streamed { RomError::PartCrc } else { RomError::PartChanged });
        }
        let len = seal_flash_data(&mut self.raw, self.seq, n);
        self.arm(Op::FlashData, len, 0, now);
        Ok(true)
    }

    fn arm(&mut self, op: Op, raw_len: usize, size: u32, now: u64) {
        (self.raw_len, self.tx_at, self.tx_active, self.esc_pending) = (raw_len, 0, true, None);
        (self.waiting, self.issued, self.strays) = (Some(op), true, 0);
        self.deadline = now.saturating_add(timeout_us(op, raw_len, size, self.baud));
    }

    fn chunk(&self) -> u32 {
        (self.block_end - self.pos).min(READ_CHUNK)
    }

    fn reply_data(&self, op: Op) -> Result<&[u8], RomError> {
        check_status(op, &self.reply[..self.reply_len], op.reply_len())
    }

    fn on_reply(&mut self, io: &mut dyn Io) -> Result<Option<Outcome>, RomError> {
        match self.step {
            // SYNC and CHANGE_BAUDRATE replies are taken as they come (esptool reads no status for them)
            // security info first (review-719 L2): in secure download mode the ROM refuses READ_REG, so asking it
            // first would hide the reason
            Step::Sync => self.step = Step::SecInfo,
            Step::SecInfo => self.on_sec_info()?,
            Step::ChipMagic => {
                self.reply_data(Op::ReadReg)?;
                self.info.magic = self.reply_value;
                self.verified = true;
                return Ok(Some(Outcome::Info(self.info)));
            }
            Step::Baud => {
                self.baud = self.new_baud;
                return Ok(Some(Outcome::Baud(self.baud)));
            }
            Step::Attach => {
                self.reply_data(Op::SpiAttach)?;
                self.step = Step::SetParams;
            }
            Step::SetParams => {
                self.reply_data(Op::SpiSetParams)?;
                self.attached = true;
                self.step = self.first_flash_step();
                if self.step == Step::BlockMd5 {
                    return Ok(self.read_next_step());
                }
            }
            Step::Md5 => return Ok(Some(Outcome::Md5(self.md5_reply()?))),
            Step::BlockMd5 | Step::ReadChunk => return self.on_read(io),
            Step::Begin | Step::Data | Step::Verify => return self.on_write(),
            Step::End => {
                // UNPROVEN (review-719 L5, a #720 bench item): whether the ROM answers FLASH_END before it leaves the
                // loader. If it does not, this job ends as Timeout(FlashEnd) although the C6 is running its app.
                self.reply_data(Op::FlashEnd)?;
                (self.attached, self.verified) = (false, false);
                return Ok(Some(Outcome::Ended));
            }
        }
        Ok(None)
    }

    fn first_flash_step(&self) -> Step {
        match self.kind {
            Some(Kind::Md5) => Step::Md5,
            Some(Kind::Read) => Step::BlockMd5,
            _ => Step::Begin,
        }
    }

    fn on_sec_info(&mut self) -> Result<(), RomError> {
        let d = self.reply_data(Op::GetSecurityInfo)?;
        let info = ChipInfo::parse(0, d).ok_or(RomError::BadReply(Op::GetSecurityInfo))?;
        info.check()?;
        (self.info, self.step) = (info, Step::ChipMagic);
        Ok(())
    }

    fn md5_reply(&self) -> Result<[u8; 16], RomError> {
        parse_md5_hex(self.reply_data(Op::SpiFlashMd5)?).ok_or(RomError::BadReply(Op::SpiFlashMd5))
    }

    /// Pick the read's next step at `pos`: done, MD5 a whole aligned 64 KB block, or read up to the next boundary.
    fn read_next_step(&mut self) -> Option<Outcome> {
        let end = self.addr + self.len;
        if self.pos >= end {
            return Some(Outcome::Read { erased_blocks: self.erased });
        }
        if self.pos.is_multiple_of(MD5_BLOCK) && end - self.pos >= MD5_BLOCK {
            self.step = Step::BlockMd5;
        } else {
            self.block_end = ((self.pos / MD5_BLOCK + 1) * MD5_BLOCK).min(end);
            self.step = Step::ReadChunk;
        }
        None
    }

    fn on_read(&mut self, io: &mut dyn Io) -> Result<Option<Outcome>, RomError> {
        if self.step == Step::BlockMd5 {
            if self.md5_reply()? == ERASED_BLOCK_MD5 {
                if !io.erased(self.pos, MD5_BLOCK) {
                    return Err(RomError::Sink);
                }
                self.erased += 1;
                self.pos += MD5_BLOCK;
                return Ok(self.read_next_step());
            }
            (self.block_end, self.step) = (self.pos + MD5_BLOCK, Step::ReadChunk);
            return Ok(None);
        }
        let n = self.chunk();
        // the ROM always sends 64 bytes; only the first `n` were asked for
        let d = check_status(Op::ReadFlashSlow, &self.reply[..self.reply_len], READ_CHUNK as usize)?;
        if !io.data(self.pos, &d[..n as usize]) {
            return Err(RomError::Sink);
        }
        self.pos += n;
        if self.pos < self.block_end {
            return Ok(None);
        }
        Ok(self.read_next_step())
    }

    fn on_write(&mut self) -> Result<Option<Outcome>, RomError> {
        match self.step {
            Step::Begin => {
                self.reply_data(Op::FlashBegin)?;
                if self.phase == BLANK {
                    // the first sector is erased: from here on no stage boots the range until the last phase
                    self.phase = if self.len > SECTOR { REST } else { HEAD };
                    self.enter();
                } else {
                    self.step = Step::Data;
                }
            }
            Step::Data => {
                self.reply_data(Op::FlashData)?;
                self.pos = (self.pos + BLOCK as u32).min(self.hi);
                self.seq += 1;
                if self.pos >= self.hi && self.phase == REST {
                    (self.phase, self.step) = (HEAD, Step::Begin);
                    self.enter();
                } else if self.pos >= self.hi {
                    self.step = Step::Verify;
                }
            }
            _ => {
                if self.md5_reply()? != self.md5 {
                    return Err(RomError::Md5Mismatch);
                }
                return Ok(Some(Outcome::Written));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests;
