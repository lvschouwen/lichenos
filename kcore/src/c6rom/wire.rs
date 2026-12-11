//! The C6 ROM loader's wire layer (#719): SLIP framing, the allowlisted request encoder, reply and status decoding,
//! and the timeouts. Every number is UNPROVEN on a real C6 (see the parent module).
pub const SLIP_END: u8 = 0xC0;
pub const SLIP_ESC: u8 = 0xDB;
pub const SLIP_ESC_END: u8 = 0xDC;
pub const SLIP_ESC_ESC: u8 = 0xDD;

/// FLASH_DATA block size of the ROM (esptool FLASH_WRITE_SIZE).
pub const BLOCK: usize = 0x400;
/// READ_FLASH_SLOW returns at most 64 bytes per command.
pub const READ_CHUNK: u32 = 64;
/// The unit `read` MD5s first, to skip erased flash without reading it.
pub const MD5_BLOCK: u32 = 0x1_0000;
/// The C6's flash: SPI_SET_PARAMS says 8 MB and no command reaches past it.
pub const FLASH_SIZE: u32 = 8 * 1024 * 1024;
pub const SECTOR: u32 = 0x1000;
/// GET_SECURITY_INFO's chip id of an ESP32-C6 (esptool IMAGE_CHIP_ID; the C6 has no magic-value detection).
pub const CHIP_ID_C6: u32 = 13;
/// MD5 of 64 KB of 0xFF: what SPI_FLASH_MD5 reports for an erased `MD5_BLOCK`.
pub const ERASED_BLOCK_MD5: [u8; 16] =
    [0xec, 0xb9, 0x9e, 0x6f, 0xfe, 0xa7, 0xbe, 0x1e, 0x54, 0x19, 0x35, 0x0f, 0x72, 0x5d, 0xa8, 0x6b];

/// The largest request before SLIP escaping: FLASH_DATA's 8 + 16 + 1024 bytes (the block buffer).
pub const RAW_MAX: usize = 8 + 16 + BLOCK;
/// The largest reply we keep (READ_FLASH_SLOW: 8 + 64 + 4); a longer frame is dropped as a stray.
pub const RX_MAX: usize = 96;
pub(super) const HDR: usize = 8;
pub(super) const DATA_HDR: usize = 16;
/// The status bytes that carry meaning (failed flag, reason); the ROM sends two more, reserved.
pub(super) const STATUS_LEN: usize = 2;
/// What the ROM appends after the data (two status, two reserved): for the wire-time budget only.
pub(super) const ROM_STATUS_LEN: usize = 4;
pub(super) const CHECKSUM_SEED: u8 = 0xEF;
/// The status reason the ROM sends for a request it does not understand.
pub(super) const ROM_INVALID_RECV_MSG: u8 = 0x05;

/// Timeouts (esptool's, in microseconds): the default, SYNC's, and the per-MB allowances of MD5 and erase.
pub const DEFAULT_TIMEOUT_US: u64 = 3_000_000;
pub const SYNC_TIMEOUT_US: u64 = 100_000;
pub const MD5_US_PER_MB: u64 = 8_000_000;
pub const ERASE_US_PER_MB: u64 = 40_000_000;

/// GET_SECURITY_INFO flag bits (the ROM's map).
pub const FLAG_SECURE_BOOT: u32 = 1 << 0;
pub const FLAG_SECURE_DOWNLOAD: u32 = 1 << 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Op {
    FlashBegin = 0x02,
    FlashData = 0x03,
    FlashEnd = 0x04,
    Sync = 0x08,
    ReadReg = 0x0A,
    SpiSetParams = 0x0B,
    SpiAttach = 0x0D,
    ReadFlashSlow = 0x0E,
    ChangeBaudrate = 0x0F,
    SpiFlashMd5 = 0x13,
    GetSecurityInfo = 0x14,
}

impl Op {
    /// Every op the encoder can produce.
    pub const ALL: [Op; 11] = [
        Op::FlashBegin,
        Op::FlashData,
        Op::FlashEnd,
        Op::Sync,
        Op::ReadReg,
        Op::SpiSetParams,
        Op::SpiAttach,
        Op::ReadFlashSlow,
        Op::ChangeBaudrate,
        Op::SpiFlashMd5,
        Op::GetSecurityInfo,
    ];

    pub fn from_u8(b: u8) -> Option<Op> {
        Op::ALL.into_iter().find(|&o| o as u8 == b)
    }

    /// Reply data before the status bytes.
    pub(super) fn reply_len(self) -> usize {
        match self {
            Op::SpiFlashMd5 => 32,
            Op::ReadFlashSlow => READ_CHUNK as usize,
            Op::GetSecurityInfo => 20,
            _ => 0,
        }
    }
}

/// The only registers READ_REG can name: the chip-detect word and the eFuse words that hold the security bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reg {
    /// CHIP_DETECT_MAGIC_REG_ADDR (a ROM word; the C6 is identified by its security-info chip id, this is reported).
    ChipMagic,
    /// EFUSE_RD_REG_BASE (DIS_DOWNLOAD_MANUAL_ENCRYPT).
    EfuseRepeat0,
    /// EFUSE_BASE + 0x34 (SPI_BOOT_CRYPT_CNT).
    EfuseRepeat1,
    /// EFUSE_BASE + 0x38 (SECURE_BOOT_EN).
    EfuseRepeat2,
}

impl Reg {
    pub const ALL: [Reg; 4] = [Reg::ChipMagic, Reg::EfuseRepeat0, Reg::EfuseRepeat1, Reg::EfuseRepeat2];
    pub fn addr(self) -> u32 {
        const EFUSE_BASE: u32 = 0x600B_0800;
        match self {
            Reg::ChipMagic => 0x4000_1000,
            Reg::EfuseRepeat0 => EFUSE_BASE + 0x30,
            Reg::EfuseRepeat1 => EFUSE_BASE + 0x34,
            Reg::EfuseRepeat2 => EFUSE_BASE + 0x38,
        }
    }
}

/// A request. Arguments are checked when encoding: a range past 8 MB, an unaligned erase or an oversized read is
/// `BadArg`, never sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd<'a> {
    Sync,
    ReadReg(Reg),
    GetSecurityInfo,
    ChangeBaudrate(u32),
    SpiAttach,
    SpiSetParams,
    /// Erase `size` bytes from `offset` (sector aligned) and expect ceil(size / 1 KB) FLASH_DATA blocks.
    FlashBegin {
        offset: u32,
        size: u32,
    },
    /// One block, at most 1 KB; the encoder pads it to 1 KB with 0xFF.
    FlashData {
        seq: u32,
        data: &'a [u8],
    },
    /// End the flash write without a reboot (word 1; 0 would reboot): the ROM leaves the loader and runs the app.
    FlashEnd,
    SpiFlashMd5 {
        addr: u32,
        size: u32,
    },
    ReadFlashSlow {
        addr: u32,
        len: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RomError {
    /// A request argument outside what the allowlist permits.
    BadArg,
    /// A job is already running.
    Busy,
    /// A flash job before an `Info` job passed.
    NotVerified,
    /// No reply in time.
    Timeout(Op),
    /// The reply's status says failed, with the ROM's reason.
    Status {
        op: Op,
        reason: u8,
    },
    /// The reply is shorter than its data and status.
    Short(Op),
    /// The ROM answered "invalid message" (it does not know the request).
    Rejected(Op),
    /// Too many frames that were not the awaited reply.
    Stray,
    /// A reply whose data cannot be read (an MD5 that is not hex).
    BadReply(Op),
    /// Not an ESP32-C6: the chip id from GET_SECURITY_INFO.
    WrongChip(u32),
    SecureBoot,
    FlashEncryption,
    SecureDownload,
    /// The ROM's MD5 of the written range differs from the part's.
    Md5Mismatch,
    /// A part check saw more or fewer bytes than the part's length.
    PartLength,
    /// A part's bytes do not match its CRC-32: nothing is erased.
    PartCrc,
    /// The bytes `Io::part` gave while writing differ from the ones that were verified (seen at the last block).
    PartChanged,
    /// The caller's `Io` refused (`Source`: `part`; `Sink`: `data` or `erased`).
    Source,
    Sink,
}

pub(super) fn in_flash(addr: u32, len: u32) -> bool {
    len > 0 && addr.checked_add(len).is_some_and(|e| e <= FLASH_SIZE)
}

fn put_words(out: &mut [u8], words: &[u32]) -> usize {
    for (i, w) in words.iter().enumerate() {
        out[HDR + 4 * i..HDR + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
    4 * words.len()
}

fn header(out: &mut [u8], op: Op, payload: usize, chk: u32) -> usize {
    out[0] = 0;
    out[1] = op as u8;
    out[2..4].copy_from_slice(&(payload as u16).to_le_bytes());
    out[4..8].copy_from_slice(&chk.to_le_bytes());
    HDR + payload
}

/// The ROM's data checksum: XOR of the bytes, seeded with 0xEF.
pub fn checksum(data: &[u8]) -> u8 {
    data.iter().fold(CHECKSUM_SEED, |c, &b| c ^ b)
}

/// Finish a FLASH_DATA request whose `n` data bytes are already at `raw[24..24 + n]`: pad to 1 KB, header, checksum.
pub(super) fn seal_flash_data(raw: &mut [u8; RAW_MAX], seq: u32, n: usize) -> usize {
    raw[HDR + DATA_HDR + n..].fill(0xFF);
    put_words(raw, &[BLOCK as u32, seq, 0, 0]);
    let chk = checksum(&raw[HDR + DATA_HDR..]);
    header(raw, Op::FlashData, DATA_HDR + BLOCK, u32::from(chk))
}

impl Cmd<'_> {
    pub fn op(&self) -> Op {
        match self {
            Cmd::Sync => Op::Sync,
            Cmd::ReadReg(_) => Op::ReadReg,
            Cmd::GetSecurityInfo => Op::GetSecurityInfo,
            Cmd::ChangeBaudrate(_) => Op::ChangeBaudrate,
            Cmd::SpiAttach => Op::SpiAttach,
            Cmd::SpiSetParams => Op::SpiSetParams,
            Cmd::FlashBegin { .. } => Op::FlashBegin,
            Cmd::FlashData { .. } => Op::FlashData,
            Cmd::FlashEnd => Op::FlashEnd,
            Cmd::SpiFlashMd5 { .. } => Op::SpiFlashMd5,
            Cmd::ReadFlashSlow { .. } => Op::ReadFlashSlow,
        }
    }

    /// The request before SLIP escaping; returns its length.
    pub fn encode(&self, out: &mut [u8; RAW_MAX]) -> Result<usize, RomError> {
        let op = self.op();
        let n = match *self {
            Cmd::Sync => {
                out[HDR..HDR + 4].copy_from_slice(&[0x07, 0x07, 0x12, 0x20]);
                out[HDR + 4..HDR + 36].fill(0x55);
                36
            }
            Cmd::ReadReg(r) => put_words(out, &[r.addr()]),
            Cmd::GetSecurityInfo => 0,
            // the ROM takes the new rate and 0 (the stub would take the old rate)
            Cmd::ChangeBaudrate(baud) if baud > 0 => put_words(out, &[baud, 0]),
            // hspi_arg 0 (the default flash pins), then is_legacy 0 and three reserved bytes
            Cmd::SpiAttach => put_words(out, &[0, 0]),
            // fl_id, total size, block, sector, page, status mask
            Cmd::SpiSetParams => put_words(out, &[0, FLASH_SIZE, 0x1_0000, SECTOR, 256, 0xFFFF]),
            Cmd::FlashBegin { offset, size } if offset % SECTOR == 0 && in_flash(offset, size) => {
                let blocks = size.div_ceil(BLOCK as u32);
                // erase size, blocks, block size, offset, not encrypted
                put_words(out, &[size, blocks, BLOCK as u32, offset, 0])
            }
            Cmd::FlashData { seq, data } if !data.is_empty() && data.len() <= BLOCK => {
                out[HDR + DATA_HDR..HDR + DATA_HDR + data.len()].copy_from_slice(data);
                return Ok(seal_flash_data(out, seq, data.len()));
            }
            Cmd::FlashEnd => put_words(out, &[1]),
            Cmd::SpiFlashMd5 { addr, size } if in_flash(addr, size) => put_words(out, &[addr, size, 0, 0]),
            Cmd::ReadFlashSlow { addr, len } if len <= READ_CHUNK && in_flash(addr, len) => {
                put_words(out, &[addr, len])
            }
            _ => return Err(RomError::BadArg),
        };
        Ok(header(out, op, n, 0))
    }
}

/// SLIP-encode `raw` into `out` (END, escaped bytes, END); `None` if `out` is too small.
pub fn slip_encode(raw: &[u8], out: &mut [u8]) -> Option<usize> {
    let mut n = 0;
    let mut put = |b: u8| -> Option<()> {
        *out.get_mut(n)? = b;
        n += 1;
        Some(())
    };
    put(SLIP_END)?;
    for &b in raw {
        match b {
            SLIP_END => (put(SLIP_ESC)?, put(SLIP_ESC_END)?),
            SLIP_ESC => (put(SLIP_ESC)?, put(SLIP_ESC_ESC)?),
            _ => (put(b)?, ()),
        };
    }
    put(SLIP_END)?;
    Some(n)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RxState {
    /// Between frames: bytes are ignored (the C6's boot text).
    Idle,
    Frame,
    Esc,
}

/// SLIP frame decoder over a fixed buffer. A frame that overflows it or has a bad escape is dropped whole.
#[derive(Debug, Clone)]
pub struct SlipDecoder {
    pub(super) buf: [u8; RX_MAX],
    len: usize,
    state: RxState,
    bad: bool,
}

impl Default for SlipDecoder {
    fn default() -> Self {
        SlipDecoder::new()
    }
}

impl SlipDecoder {
    pub const fn new() -> SlipDecoder {
        SlipDecoder { buf: [0; RX_MAX], len: 0, state: RxState::Idle, bad: false }
    }

    /// `new` in place (the buffer keeps its bytes).
    pub fn reset(&mut self) {
        (self.len, self.state, self.bad) = (0, RxState::Idle, false);
    }

    /// Feed one byte; returns the frame's length when it completes (the frame is then `frame()`).
    pub fn push(&mut self, b: u8) -> Option<usize> {
        match (self.state, b) {
            (RxState::Idle, SLIP_END) => self.restart(),
            (RxState::Idle, _) => {}
            // END END: an empty frame is the start of the next one
            (RxState::Frame, SLIP_END) if self.len == 0 && !self.bad => {}
            (RxState::Frame | RxState::Esc, SLIP_END) => {
                let ok = !self.bad && self.state == RxState::Frame;
                self.state = RxState::Idle;
                return ok.then_some(self.len);
            }
            (RxState::Frame, SLIP_ESC) => self.state = RxState::Esc,
            (RxState::Frame, _) => self.keep(b),
            (RxState::Esc, _) => {
                self.state = RxState::Frame;
                match b {
                    SLIP_ESC_END => self.keep(SLIP_END),
                    SLIP_ESC_ESC => self.keep(SLIP_ESC),
                    _ => self.bad = true,
                }
            }
        }
        None
    }

    pub fn frame(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    fn restart(&mut self) {
        self.state = RxState::Frame;
        self.len = 0;
        self.bad = false;
    }

    fn keep(&mut self, b: u8) {
        match self.buf.get_mut(self.len) {
            Some(slot) => {
                *slot = b;
                self.len += 1;
            }
            None => self.bad = true,
        }
    }
}

/// A decoded reply frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reply<'f> {
    pub op: u8,
    pub value: u32,
    pub data: &'f [u8],
}

/// Read a frame as a reply: direction 1 and a full header. The length field is not trusted (esptool ignores it too).
pub fn parse_reply(frame: &[u8]) -> Option<Reply<'_>> {
    if frame.len() < HDR || frame[0] != 1 {
        return None;
    }
    let value = u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
    Some(Reply { op: frame[1], value, data: &frame[HDR..] })
}

/// The status after `want` data bytes: the data on success. A reply too short for both still fails on a set status
/// flag at its start (the ROM sends only the status when it fails early).
pub fn check_status(op: Op, data: &[u8], want: usize) -> Result<&[u8], RomError> {
    if data.len() < want + STATUS_LEN {
        return match data {
            [f, reason, ..] if *f != 0 => Err(RomError::Status { op, reason: *reason }),
            _ => Err(RomError::Short(op)),
        };
    }
    if data[want] != 0 {
        return Err(RomError::Status { op, reason: data[want + 1] });
    }
    Ok(&data[..want])
}

/// SPI_FLASH_MD5 from the ROM: 32 hex digits (the stub would send 16 raw bytes).
pub fn parse_md5_hex(hex: &[u8]) -> Option<[u8; 16]> {
    let nib = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = [0u8; 16];
    if hex.len() != 32 {
        return None;
    }
    for (o, &[hi, lo]) in out.iter_mut().zip(hex.as_chunks::<2>().0) {
        *o = (nib(hi)? << 4) | nib(lo)?;
    }
    Some(out)
}

/// UART time for `bytes` at `baud` (10 bits a byte), in microseconds.
pub fn wire_us(bytes: usize, baud: u32) -> u64 {
    (bytes as u64) * 10 * 1_000_000 / u64::from(baud.max(1))
}

/// esptool's `timeout_per_mb`: the allowance for `size` bytes, never under the default.
pub fn per_mb_us(us_per_mb: u64, size: u32) -> u64 {
    (us_per_mb * u64::from(size) / 1_000_000).max(DEFAULT_TIMEOUT_US)
}

/// How long to wait for the reply to a `raw_len`-byte request of `op` that covers `size` flash bytes: the ROM's
/// allowance plus both directions' wire time at the worst SLIP expansion.
pub fn timeout_us(op: Op, raw_len: usize, size: u32, baud: u32) -> u64 {
    let base = match op {
        Op::Sync => SYNC_TIMEOUT_US,
        Op::FlashBegin => per_mb_us(ERASE_US_PER_MB, size),
        Op::SpiFlashMd5 => per_mb_us(MD5_US_PER_MB, size),
        _ => DEFAULT_TIMEOUT_US,
    };
    let reply = HDR + op.reply_len() + ROM_STATUS_LEN;
    base + wire_us(2 * (raw_len + reply) + 4, baud)
}
