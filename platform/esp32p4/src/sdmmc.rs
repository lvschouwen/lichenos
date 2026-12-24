//! The SDMMC host controller (#722): one controller, two slots. Slot 0 is the SD card (IO_MUX pads 39..44, its driver
//! is #630), slot 1 the C6 (GPIO matrix, `sdio.rs`). Ported from IDF 6.1's `esp_driver_sdmmc` (`sd_host_sdmmc.c`,
//! `sd_trans_sdmmc.c`, Apache-2.0) and `esp_hal_sd/esp32p4/include/hal/sdmmc_ll.h`; register words from
//! `soc/esp32p4/register/hw_ver1/soc/sdmmc_{reg,struct}.h` (rev v1.0, DR_REG_SDHOST_BASE = DR_REG_SDMMC_BASE =
//! 0x5008_3000).
//!
//! What this host does differently from IDF:
//! - Polling only (no IRQ until #628): INTMASK stays 0 and the global interrupt off; RINTSTS and IDSTS are read raw.
//! - Every wait is bounded twice, by a deadline and by a poll count (the SYSTIMER may not answer). A stuck transfer
//!   ends in a DMA stop, a controller reset and a clock update, never a hang; a reset that does not finish latches the
//!   host dead and every later call is refused.
//! - IDMAC descriptors and data buffers come only from `KernelBuf`s (`dma.rs`): kernel internal RAM outside every
//!   process span, never PSRAM (#121, #260: DMA from PSRAM flips bits). No raw address enters a descriptor.
//! - No descriptor refill: a transfer fits the table (4 descriptors, 16 KB), or it is refused.
//! - No card-detect gate: slot 1 has no CD line (`sdio::route_pins` ties it to "present"); the slot driver decides
//!   presence.
use crate::dma::{DmaError, KernelBuf};

/// DR_REG_SDMMC_BASE (reg_base.h).
pub const BASE: usize = 0x5008_3000;

// Register offsets (sdmmc_reg.h, SDHOST_*_REG).
pub(crate) const CTRL: usize = 0x00;
pub(crate) const CLKDIV: usize = 0x08;
pub(crate) const CLKSRC: usize = 0x0C;
pub(crate) const CLKENA: usize = 0x10;
pub(crate) const TMOUT: usize = 0x14;
pub(crate) const CTYPE: usize = 0x18;
pub(crate) const BLKSIZ: usize = 0x1C;
pub(crate) const BYTCNT: usize = 0x20;
pub(crate) const INTMASK: usize = 0x24;
pub(crate) const CMDARG: usize = 0x28;
pub(crate) const CMD: usize = 0x2C;
pub(crate) const RESP0: usize = 0x30;
pub(crate) const RINTSTS: usize = 0x44;
pub(crate) const STATUS: usize = 0x48;
pub(crate) const FIFOTH: usize = 0x4C;
pub(crate) const BMOD: usize = 0x80;
pub(crate) const PLDMND: usize = 0x84;
pub(crate) const DBADDR: usize = 0x88;
pub(crate) const IDSTS: usize = 0x8C;
pub(crate) const IDINTEN: usize = 0x90;

// CTRL (sdhost_ctrl_reg_t).
pub(crate) const CTRL_RESET: u32 = 1 << 0;
pub(crate) const CTRL_FIFO_RESET: u32 = 1 << 1;
pub(crate) const CTRL_DMA_RESET: u32 = 1 << 2;
const CTRL_INT_ENABLE: u32 = 1 << 4;
const CTRL_DMA_ENABLE: u32 = 1 << 5;
const CTRL_USE_IDMAC: u32 = 1 << 25;
pub(crate) const CTRL_ALL_RESETS: u32 = CTRL_RESET | CTRL_FIFO_RESET | CTRL_DMA_RESET;

// CMD (sdhost_cmd_reg_t).
const CMD_RESP_EXPECT: u32 = 1 << 6;
const CMD_RESP_LONG: u32 = 1 << 7;
const CMD_CHECK_CRC: u32 = 1 << 8;
const CMD_DATA: u32 = 1 << 9;
const CMD_WRITE: u32 = 1 << 10;
const CMD_AUTO_STOP: u32 = 1 << 12;
const CMD_WAIT_COMPLETE: u32 = 1 << 13;
const CMD_STOP_ABORT: u32 = 1 << 14;
const CMD_SEND_INIT: u32 = 1 << 15;
const CMD_CARD_SHIFT: u32 = 16;
pub(crate) const CMD_UPDATE_CLK: u32 = 1 << 21;
const CMD_USE_HOLD: u32 = 1 << 29;
pub(crate) const CMD_START: u32 = 1 << 31;

// RINTSTS (sdhost_rintsts_reg_t; IDF's SDMMC_LL_EVENT_*).
pub(crate) const INT_RESP_ERR: u32 = 1 << 1;
pub(crate) const INT_CMD_DONE: u32 = 1 << 2;
pub(crate) const INT_DATA_OVER: u32 = 1 << 3;
pub(crate) const INT_RCRC: u32 = 1 << 6;
pub(crate) const INT_DCRC: u32 = 1 << 7;
pub(crate) const INT_RTO: u32 = 1 << 8;
pub(crate) const INT_DRTO: u32 = 1 << 9;
pub(crate) const INT_HTO: u32 = 1 << 10;
pub(crate) const INT_FRUN: u32 = 1 << 11;
pub(crate) const INT_HLE: u32 = 1 << 12;
pub(crate) const INT_SBE: u32 = 1 << 13;
/// The command the host sent by itself (the auto-stop) is done.
pub(crate) const INT_ACD: u32 = 1 << 14;
pub(crate) const INT_EBE: u32 = 1 << 15;
/// SDIO interrupt of slot n (bits 16, 17): kept across clears, the caller reads it (`io_int_pending`).
pub const fn int_io(slot: Slot) -> u32 {
    1 << (16 + slot as u32)
}
const INT_IO_BOTH: u32 = 0b11 << 16;
/// The auto-stop ended, or it got no good response.
const INT_STOP_END: u32 = INT_ACD | INT_RTO | INT_RCRC | INT_RESP_ERR;
const INT_DATA_ERRS: u32 = INT_DRTO | INT_DCRC | INT_HTO | INT_FRUN | INT_HLE | INT_SBE | INT_EBE;

// IDSTS / IDINTEN (sdhost_idsts_reg_t): TI 0, RI 1, FBE 2, DU 4, CES 5, NI 8, AI 9.
pub(crate) const ID_TI: u32 = 1 << 0;
pub(crate) const ID_RI: u32 = 1 << 1;
pub(crate) const ID_FBE: u32 = 1 << 2;
pub(crate) const ID_DU: u32 = 1 << 4;
const ID_NI: u32 = 1 << 8;
const ID_ERRS: u32 = ID_FBE | ID_DU;

// BMOD: SW_RESET 0, FB 1, DE 7. FIFOTH: DMA_MULTIPLE_TRANSACTION_SIZE [30:28].
const BMOD_SWR: u32 = 1 << 0;
const BMOD_FB: u32 = 1 << 1;
const BMOD_DE: u32 = 1 << 7;
const FIFOTH_MSIZE_MASK: u32 = 0x7 << 28;
/// SDMMC_LL_DMA_BURST_SIZE_DEFAULT 16 = ctz(16) - 1.
const FIFOTH_MSIZE_16: u32 = 3 << 28;
/// STATUS: data_busy (DAT0 low), bit 9.
const STATUS_DATA_BUSY: u32 = 1 << 9;

/// IDMAC descriptor control word (sdmmc_desc_t): LD 2, FS 3, CH 4 (second address chained), OWN 31.
const DES0_LD: u32 = 1 << 2;
const DES0_FS: u32 = 1 << 3;
const DES0_CH: u32 = 1 << 4;
/// DIC: no TI/RI for this descriptor. Set on all but the last, so RI/TI mean the whole chain is done, not its first
/// buffer (IDF sets none and relies on its ISR's later DATA_OVER; a poller would see RI early on a multi-buffer read).
const DES0_DIC: u32 = 1 << 1;
pub(crate) const DES0_OWN: u32 = 1 << 31;
/// SDMMC_DMA_MAX_BUF_LEN: bytes one descriptor carries (buffer1_size is 13 bits, IDF uses 4096).
pub const DESC_MAX: u32 = 4096;
/// Descriptors in the table. IDF pads each `sdmmc_desc_t` to 64 B (one L1 line) because its ISR refills descriptors
/// while the IDMAC runs; Lichen never touches the table during a transfer (written back before START, read after
/// the end), so 16 B each and the whole table is one 64 B line (#722: 64 B of internal DMA RAM).
pub const DESCS: usize = 4;
pub const DESC_BYTES: u32 = 16;
pub const TABLE_BYTES: u32 = DESCS as u32 * DESC_BYTES;
/// The longest transfer: the table, never refilled (no ISR).
pub const XFER_MAX: u32 = DESCS as u32 * DESC_MAX;
/// L1 DCache line (sdmmc_struct.h: "On P4, L1 Cache alignment is 64B"). L2MEM sits behind it and the IDMAC does not,
/// so every DMA buffer starts on a line and owns whole lines: a write-back of a neighbour's line can never land on
/// bytes the IDMAC wrote.
pub const DMA_ALIGN: u32 = 64;

/// Bounds of one transaction (IDF: 1 s to take a command, 5 s for a reset; the bus timeouts below are much shorter).
pub const TAKE_US: u64 = 10_000;
pub const CMD_US: u64 = 50_000;
/// The floor of a data phase's deadline (`data_us`).
pub const DATA_US: u64 = 250_000;
pub const RESET_US: u64 = 100_000;
pub const BUSY_US: u64 = 500_000;
/// The wait for the auto-stop's end: CMD12 and its response are 160 card clocks, 8 us at 20 MHz.
pub const STOP_US: u64 = 1_000;
/// Polls per microsecond of a deadline: a poll is at least one MMIO read (tens of ns), so the deadline ends the wait
/// first; the count only matters when the SYSTIMER does not answer.
const POLLS_PER_US: u64 = 50;

/// The two slots of the one controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// The SD card (#630), IO_MUX.
    Card = 0,
    /// The C6 (SDIO), GPIO matrix.
    C6 = 1,
}

/// Bus width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Width {
    One,
    Four,
}

/// The source of the host clock (controller-wide, HP_SYS_CLKRST): PLL_F160M, or the 200 MHz SDIO PLL that 50 MHz
/// needs.
pub use crate::clock::sdmmc::Source;

/// The clock of one slot: the controller-wide host divider (1..=16, `clock::sdmmc`) and the slot's card divider
/// (CLKDIV: 0 = bypass, n = divide by 2n).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Divs {
    pub src: Source,
    pub host: u32,
    pub card: u32,
}
impl Divs {
    pub const fn hz(self) -> u32 {
        let c = if self.card == 0 { 1 } else { 2 * self.card };
        self.src.hz() / self.host / c
    }
}

/// IDF `sd_host_slot_get_clk_dividers`, generic path: the fastest clock not above `target_hz`. One stage while
/// `src / target` fits the host divider (1..=16), else the smallest host divider whose card divider fits (1..=255).
/// None for 0 or a clock below src / 16 / 510.
/// Unlike IDF, 20 MHz is 160 / 4 / 2 and not 160 / 8: the host divider is both slots', and the C6's 40 MHz is 160 / 4. With one
/// host divider a C6 command while the card programs a run (#830) leaves the card's clock alone; with two it would have run
/// the card at 40 MHz meanwhile, and every change of slot would have cost three clock updates.
pub const fn dividers(src: Source, target_hz: u32) -> Option<Divs> {
    if target_hz == 0 {
        return None;
    }
    let s = src.hz();
    let total = s.div_ceil(target_hz);
    if total <= 16 && total.is_multiple_of(8) {
        return Some(Divs { src, host: 4, card: total / 8 });
    }
    if total <= 16 {
        return Some(Divs { src, host: if total == 0 { 1 } else { total }, card: 0 });
    }
    let mut h = 4; // as above: a slot that is probed at 400 kHz leaves the other one's clock alone too
    while h <= 16 {
        let c = (s / h).div_ceil(2 * target_hz);
        if c <= 255 {
            return Some(Divs { src, host: h, card: if c == 0 { 1 } else { c } });
        }
        h += 1;
    }
    None
}

/// The source a clock needs: above 40 MHz (SDMMC_FREQ_HIGHSPEED) the SDIO PLL, as IDF on a UHS-I capable chip.
pub const fn source_for(target_hz: u32) -> Source {
    if target_hz > 40_000_000 {
        Source::Sdio200
    } else {
        Source::Pll160
    }
}

/// A data phase's deadline (review-722 L2): twice the time `len` bytes take on the bus at `hz` over `width`'s lines
/// (CRC, start and end bits and the card's access time fit in the factor), plus 10 ms, never below `DATA_US`.
pub const fn data_us(len: u32, hz: u32, width: Width) -> u64 {
    let lines = match width {
        Width::One => 1,
        Width::Four => 4,
    };
    let hz = if hz == 0 { 1 } else { hz as u64 };
    let wire = (len as u64 * 8 / lines) * 1_000_000 / hz;
    let t = 2 * wire + 10_000;
    if t < DATA_US {
        DATA_US
    } else {
        t
    }
}

/// TMOUT: response timeout 255 card clocks (IDF), data timeout 100 ms of card clocks capped at 24 bits.
pub const fn tmout_word(card_hz: u32) -> u32 {
    let cycles = card_hz as u64 / 10;
    let data = if cycles > 0xFF_FFFF { 0xFF_FFFF } else { cycles as u32 };
    data << 8 | 0xFF
}

/// What a command expects back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resp {
    None,
    /// 48-bit with CRC and index (R1, R5, R6, R7).
    Short,
    /// 48-bit without CRC (R3, R4: the OCR responses have none).
    ShortNoCrc,
    /// 136-bit (R2).
    Long,
}

/// The commands with an open-ended data phase (CMD18, CMD25) and the one that ends it. The host sends CMD12 by itself after
/// the last block (`cmd_word`); `STOP` is sent as a command only to get a card out of a transfer that failed.
pub const STOP: u8 = 12;
pub const READ_MULTIPLE: u8 = 18;
pub const WRITE_MULTIPLE: u8 = 25;

/// A command on the bus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cmd {
    pub index: u8,
    pub arg: u32,
    pub resp: Resp,
    /// R1b / R5b: wait for DAT0 to go high after the response.
    pub busy: bool,
}
impl Cmd {
    pub const fn new(index: u8, arg: u32, resp: Resp) -> Cmd {
        Cmd { index, arg, resp, busy: false }
    }
    /// IDF `cmd_needs_auto_stop`. SDIO's CMD53 is not one of them: it names its length.
    const fn open_ended(&self) -> bool {
        self.index == READ_MULTIPLE || self.index == WRITE_MULTIPLE
    }
}

/// IDF `make_hw_cmd` plus `sd_host_slot_start_command`'s fixed bits: index, response kind, data direction, the
/// 80-clock init sequence for CMD0, wait for a running data transfer to end otherwise, the slot, and use_hold_reg
/// (outputs synchronised to cclk_out), and the auto-stop of an open-ended transfer. CMD12 does not wait for the data path: it is
/// what ends it.
pub const fn cmd_word(c: &Cmd, slot: Slot, data: Option<bool>) -> u32 {
    let mut w = (c.index as u32 & 0x3F) | CMD_START | CMD_USE_HOLD | (slot as u32) << CMD_CARD_SHIFT;
    w |= match c.index {
        0 => CMD_SEND_INIT,
        STOP => CMD_STOP_ABORT,
        _ => CMD_WAIT_COMPLETE,
    };
    w |= match c.resp {
        Resp::None => 0,
        Resp::Short => CMD_RESP_EXPECT | CMD_CHECK_CRC,
        Resp::ShortNoCrc => CMD_RESP_EXPECT,
        Resp::Long => CMD_RESP_EXPECT | CMD_RESP_LONG | CMD_CHECK_CRC,
    };
    if let Some(write) = data {
        w |= CMD_DATA;
        if write {
            w |= CMD_WRITE;
        }
        if c.open_ended() {
            w |= CMD_AUTO_STOP;
        }
    }
    w
}

/// The clock-update pseudo command: the CIU reloads CLKDIV / CLKSRC / CLKENA; nothing goes on the bus.
pub const fn clock_update_word(slot: Slot) -> u32 {
    CMD_START | CMD_UPDATE_CLK | CMD_WAIT_COMPLETE | CMD_USE_HOLD | (slot as u32) << CMD_CARD_SHIFT
}

/// Why a transaction failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No response (RTO).
    CmdTimeout,
    /// The response's CRC was wrong (RCRC).
    CmdCrc,
    /// Response error (RE: index or end bit).
    CmdResp,
    /// The card did not send data in time (DRTO), or a write's end bit error.
    DataTimeout,
    DataCrc,
    /// FIFO, start bit or end bit trouble (HTO, FRUN, HLE, SBE, EBE).
    DataBus,
    /// The IDMAC reported a bus error or a descriptor it did not own (FBE, DU).
    Dma,
    /// The controller never took a command, or a transfer did not end by its deadline; it was reset.
    Stuck,
    /// A reset did not finish: the host is dead until the next boot.
    Dead,
    /// The buffer or the request does not fit (alignment, length, table size, block size).
    Buffer(DmaError),
    /// The data buffer shares memory with the descriptor table: the card's bytes would become descriptors.
    Overlap,
    /// Card busy (DAT0 low) past its deadline.
    Busy,
    /// The cache write-back before or the invalidate after a transfer failed: the data cannot be trusted.
    Cache,
    /// No divider gives this clock, or the host clock could not be set.
    Clock,
}

/// The command phase's verdict from RINTSTS once CMD_DONE or an error is up; None while neither is.
pub const fn cmd_status(rint: u32, crc: bool) -> Option<Result<(), Error>> {
    if rint & INT_RTO != 0 {
        return Some(Err(Error::CmdTimeout));
    }
    if crc && rint & INT_RCRC != 0 {
        return Some(Err(Error::CmdCrc));
    }
    if rint & INT_RESP_ERR != 0 {
        return Some(Err(Error::CmdResp));
    }
    if rint & INT_CMD_DONE != 0 {
        return Some(Ok(()));
    }
    None
}

/// The data phase's verdict (IDF `process_data_status`): an error at once, or done when the card side ended
/// (DATA_OVER) and the IDMAC finished its last descriptor (RI for a read, TI for a write); None while running.
pub const fn data_status(rint: u32, idsts: u32, write: bool) -> Option<Result<(), Error>> {
    if rint & INT_DRTO != 0 {
        return Some(Err(Error::DataTimeout));
    }
    if rint & INT_DCRC != 0 {
        return Some(Err(Error::DataCrc));
    }
    if rint & INT_EBE != 0 && write {
        return Some(Err(Error::DataTimeout));
    }
    if rint & INT_DATA_ERRS != 0 {
        return Some(Err(Error::DataBus));
    }
    if idsts & ID_ERRS != 0 {
        return Some(Err(Error::Dma));
    }
    let dma_done = idsts & if write { ID_TI } else { ID_RI } != 0;
    if rint & INT_DATA_OVER != 0 && dma_done {
        return Some(Ok(()));
    }
    None
}

/// The data of one transaction: `len` bytes at `buf + off`. A read fills them, a write sends them.
#[derive(Debug)]
pub struct Data<'a> {
    pub buf: &'a KernelBuf,
    pub off: u32,
    pub len: u32,
    /// Bytes per block (BLKSIZ): the block length of a block transfer, the byte count of a byte-mode one.
    pub block: u32,
    pub write: bool,
}

impl Data<'_> {
    /// The cache lines the bytes lie in, as (address, length). The buffer owns whole lines (`check_buf`), so they are its own.
    /// A short transfer in a large buffer costs no more than its own lines.
    fn lines(&self) -> (u32, u32) {
        let lo = self.off & !(DMA_ALIGN - 1);
        (self.buf.addr() + lo, (self.off + self.len).next_multiple_of(DMA_ALIGN) - lo)
    }
}

/// One IDMAC descriptor's words: des0 control, des1 buffer1 size, des2 buffer1, des3 next.
pub type Desc = [u32; 4];

/// Build the descriptor chain for `len` bytes at `buf + off` into `out`, linked through `table` (IDF
/// `sd_host_fill_dma_descriptors`, without the refill). Checks everything the IDMAC will trust: the buffer is a
/// line-aligned `KernelBuf` (so kernel memory, never PSRAM), the range lies inside it and is word aligned, the length
/// is a non-zero multiple of 4 and of `block`, and the chain fits `out`. Returns the descriptors used.
pub fn chain(table: &KernelBuf, d: &Data, out: &mut [Desc; DESCS]) -> Result<usize, DmaError> {
    check_table(table)?;
    check_buf(d.buf)?;
    let end = d.off.checked_add(d.len).ok_or(DmaError::Overflow)?;
    if d.len == 0 {
        return Err(DmaError::Empty);
    }
    if !d.off.is_multiple_of(4)
        || !d.len.is_multiple_of(4)
        || d.block == 0
        || d.block > 0xFFFF
        || !d.len.is_multiple_of(d.block)
    {
        return Err(DmaError::Unaligned);
    }
    if end > d.buf.len() || d.len > XFER_MAX {
        return Err(DmaError::TooLong);
    }
    let n = d.len.div_ceil(DESC_MAX) as usize;
    for (i, desc) in out.iter_mut().enumerate().take(n) {
        let at = i as u32 * DESC_MAX;
        let size = DESC_MAX.min(d.len - at);
        let last = i + 1 == n;
        let mut des0 = DES0_OWN | DES0_CH;
        if i == 0 {
            des0 |= DES0_FS;
        }
        des0 |= if last { DES0_LD } else { DES0_DIC };
        let next = if last { 0 } else { table.addr() + DESC_BYTES * (i as u32 + 1) };
        *desc = [des0, size, d.buf.addr() + d.off + at, next];
    }
    Ok(n)
}

/// The table: a `KernelBuf` of whole lines that holds `DESCS` descriptors.
pub fn check_table(t: &KernelBuf) -> Result<(), DmaError> {
    if !t.addr().is_multiple_of(DMA_ALIGN) || !t.len().is_multiple_of(DMA_ALIGN) {
        return Err(DmaError::Unaligned);
    }
    if t.len() < TABLE_BYTES {
        return Err(DmaError::TooLong);
    }
    Ok(())
}
/// A data buffer: whole L1 lines (see `DMA_ALIGN`).
pub fn check_buf(b: &KernelBuf) -> Result<(), DmaError> {
    if !b.addr().is_multiple_of(DMA_ALIGN) || !b.len().is_multiple_of(DMA_ALIGN) {
        return Err(DmaError::Unaligned);
    }
    Ok(())
}

/// What the host core needs from the hardware, so the command engine runs against a register mock in the host tests.
/// `Mmio` is the chip.
pub trait Bus {
    /// SDMMC register at `off` from `BASE`.
    fn read(&mut self, off: usize) -> u32;
    fn write(&mut self, off: usize, v: u32);
    /// A word of a validated `KernelBuf` (the descriptor table, a register scratch). `addr` comes only from one.
    fn mem_write(&mut self, addr: u32, v: u32);
    fn mem_read(&mut self, addr: u32) -> u32;
    /// Write back and drop the lines of `[addr, addr + len)` (a validated `KernelBuf`): before a transfer, so the
    /// IDMAC reads what the CPU wrote and no dirty line lands on what it writes; after a read, so the CPU sees it.
    fn cache_sync(&mut self, addr: u32, len: u32) -> bool;
    /// The controller-wide host clock: source and divider (HP_SYS_CLKRST). False if it could not be set.
    fn host_clock(&mut self, src: Source, div: u32) -> bool;
    /// Microseconds of a steady clock, None when it does not answer.
    fn now_us(&mut self) -> Option<u64>;
    /// Wait at least `us` (card power-up, clock settling).
    fn delay_us(&mut self, us: u32);
}

/// Wait until `done`, at most `us` microseconds and `us * POLLS_PER_US` polls (whichever ends first). False: not in time. One
/// function for every wait, and so no generic one, because the code's memory is scarce (KCOLD).
#[inline(never)]
fn within<B: Bus>(b: &mut B, us: u64, done: &mut dyn FnMut(&mut B) -> bool) -> bool {
    let t0 = b.now_us();
    let mut polls = us.saturating_mul(POLLS_PER_US).max(1);
    loop {
        if done(b) {
            return true;
        }
        polls -= 1;
        let late = match (t0, b.now_us()) {
            (Some(a), Some(n)) => n.saturating_sub(a) > us,
            _ => false,
        };
        if polls == 0 || late {
            return false;
        }
    }
}

/// Wait until `done` returns Some.
fn poll<B: Bus, T>(b: &mut B, us: u64, mut done: impl FnMut(&mut B) -> Option<T>) -> Option<T> {
    let mut got = None;
    within(b, us, &mut |b| {
        got = done(b);
        got.is_some()
    });
    got
}

/// Wait until a bit of `mask` in register `off` is set (`set`), or all of them are clear. False: not within `us`.
#[inline(never)]
fn reg_wait<B: Bus>(b: &mut B, us: u64, off: usize, mask: u32, set: bool) -> bool {
    within(b, us, &mut |b| (b.read(off) & mask != 0) == set)
}

/// What one slot asked for. Clock and width are applied at the start of each of its transactions when they differ
/// from what the controller has (the host divider is shared, so the other slot may have changed it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SlotState {
    want: Divs,
    width: Width,
}

/// The one SDMMC host. `claim` hands out the only one per boot.
pub struct Host<B: Bus> {
    bus: B,
    table: KernelBuf,
    slots: [SlotState; 2],
    /// The controller's live host clock, and the card divider programmed per slot (None = not yet).
    host: Option<(Source, u32)>,
    card: [Option<u32>; 2],
    width: [Option<Width>; 2],
    dead: bool,
    /// The SD card was sent blocks and has not said yet that they are written (`programmed`).
    programming: bool,
    /// Commands that got a busy card's time because they were not taken at once (`taken`), and resets after an error, since the
    /// boot. Both are 0 on a bus that works (#830).
    waits: u32,
    resets: u32,
}

/// The probing clock (SDMMC_FREQ_PROBING).
pub const PROBE_HZ: u32 = 400_000;
const PROBE: Divs = match dividers(Source::Pll160, PROBE_HZ) {
    Some(d) => d,
    None => panic!("no probing divider"),
};

impl<B: Bus> Host<B> {
    /// Bring the controller up on `bus` (IDF `sd_host_create_sdmmc_controller` after the bus clock): host clock
    /// PLL_F160M / 4, reset controller, FIFO and DMA, every interrupt masked and cleared, the IDMAC reset and set
    /// for 16-beat bursts. `table` is the descriptor table (`check_table`).
    pub fn new(mut bus: B, table: KernelBuf) -> Result<Host<B>, Error> {
        check_table(&table).map_err(Error::Buffer)?;
        if !bus.host_clock(Source::Pll160, PROBE.host) {
            return Err(Error::Clock);
        }
        bus.delay_us(10);
        let mut h = Host {
            bus,
            table,
            slots: [SlotState { want: PROBE, width: Width::One }; 2],
            host: Some((Source::Pll160, PROBE.host)),
            card: [None; 2],
            width: [None; 2],
            dead: false,
            programming: false,
            waits: 0,
            resets: 0,
        };
        h.reset()?;
        h.resets = 0; // this one was no error's
        let b = &mut h.bus;
        b.write(INTMASK, 0);
        b.write(RINTSTS, u32::MAX);
        let ctrl = b.read(CTRL) & !CTRL_INT_ENABLE;
        b.write(CTRL, ctrl | CTRL_DMA_ENABLE);
        b.write(BMOD, BMOD_SWR);
        b.write(IDINTEN, ID_NI | ID_RI | ID_TI);
        b.write(IDSTS, u32::MAX);
        let f = b.read(FIFOTH) & !FIFOTH_MSIZE_MASK;
        b.write(FIFOTH, f | FIFOTH_MSIZE_16);
        Ok(h)
    }

    /// The bus, for the slot drivers in this crate (`sdio`'s register scratch, delays) and the tests. Not public: its
    /// raw register and memory writes would bypass the `KernelBuf` checks.
    pub(crate) fn bus(&mut self) -> &mut B {
        &mut self.bus
    }

    /// Ask for `hz` on `slot` (applied at its next transaction). The fastest clock not above `hz`; 50 MHz needs the
    /// SDIO PLL (`source_for`).
    pub fn set_clock(&mut self, slot: Slot, hz: u32) -> Result<u32, Error> {
        let d = dividers(source_for(hz), hz).ok_or(Error::Clock)?;
        self.slots[slot as usize].want = d;
        Ok(d.hz())
    }
    pub fn set_width(&mut self, slot: Slot, w: Width) {
        self.slots[slot as usize].width = w;
    }
    /// The clock `slot` asked for, in Hz.
    pub fn clock(&self, slot: Slot) -> u32 {
        self.slots[slot as usize].want.hz()
    }
    pub fn is_dead(&self) -> bool {
        self.dead
    }
    /// The SD card is done with what it was sent (its own word, CMD13), or it was reset.
    pub fn programmed(&mut self) {
        self.programming = false;
    }
    /// The commands that had to wait for the card's programming, and the resets after an error, since the boot.
    pub fn troubles(&self) -> (u32, u32) {
        (self.waits, self.resets)
    }

    /// Whether the card on `slot` raised its SDIO interrupt (RINTSTS bit 16 + slot), cleared when read. One register
    /// read and at most one write: the idle poll. Needs the slot's INT_N input tied high.
    pub fn io_int_pending(&mut self, slot: Slot) -> bool {
        let bit = int_io(slot);
        let hit = self.bus.read(RINTSTS) & bit != 0;
        if hit {
            self.bus.write(RINTSTS, bit);
        }
        hit
    }

    /// Controller, FIFO and DMA reset, bounded; a reset that does not finish latches the host dead.
    fn reset(&mut self) -> Result<(), Error> {
        self.resets = self.resets.saturating_add(1);
        let c = self.bus.read(CTRL);
        self.bus.write(CTRL, c | CTRL_ALL_RESETS);
        if !reg_wait(&mut self.bus, RESET_US, CTRL, CTRL_ALL_RESETS, false) {
            self.dead = true;
            return Err(Error::Dead);
        }
        Ok(())
    }

    /// Write `word` to CMD once the controller took the previous one, and wait until it takes this one.
    fn start(&mut self, word: u32, arg: u32) -> Result<(), Error> {
        self.taken()?;
        self.bus.write(CMDARG, arg);
        self.bus.write(CMD, word);
        self.taken()
    }

    /// Wait until the controller took what is in CMD. It should take a command while the card programs: IDF asks a busy card
    /// for its status with the same wait bit, and the C6 has a data line of its own. No manual says so, hence the second wait
    /// (#830): a command left standing meanwhile gets the time the card may take, before anybody resets the controller. It is
    /// not written again: it still stands in CMD, and a write there now would be an error (HLE).
    #[inline(never)]
    fn taken(&mut self) -> Result<(), Error> {
        if reg_wait(&mut self.bus, TAKE_US, CMD, CMD_START, false) {
            return Ok(());
        }
        // once per run: a card that is still at it after this had its time
        if core::mem::take(&mut self.programming) {
            self.waits = self.waits.saturating_add(1);
            if reg_wait(&mut self.bus, BUSY_US, CMD, CMD_START, false) {
                return Ok(());
            }
        }
        Err(Error::Stuck)
    }

    /// Reprogram `slot`'s clock (IDF `sd_host_slot_set_card_clk`): card clock off, dividers, card clock on (with
    /// low-power gating while idle), each latched by a clock-update command.
    fn apply_clock(&mut self, slot: Slot, d: Divs) -> Result<(), Error> {
        match self.apply_clock_steps(slot, d) {
            Ok(()) => Ok(()),
            Err(e) => {
                let r = self.restore_clock(slot);
                Err(if r == Error::Dead { r } else { e })
            }
        }
    }

    /// The CIU did not take a clock update (a source with no clock, review-722 M1): back to PLL_F160M first (the
    /// reset needs cclk_in), reset, one clock update, and forget what every slot had so both re-apply. Also after a
    /// refused source (`Clock`). Returns Dead when even that failed, else Stuck.
    fn restore_clock(&mut self, slot: Slot) -> Error {
        self.host = None;
        self.card = [None; 2];
        self.width = [None; 2];
        if !self.bus.host_clock(Source::Pll160, PROBE.host) {
            self.dead = true;
            return Error::Dead;
        }
        self.bus.delay_us(10);
        self.host = Some((Source::Pll160, PROBE.host));
        self.restart(slot)
    }

    /// Reset the controller, clear the status and reload the clock: what both ways back end with. `Stuck` when it works again. A
    /// card that is busy may be what holds the clock update (`taken`), so the update gets the time such a card may take, whoever
    /// sent the command that failed: a host given up here is gone for the C6 as well, until the next boot.
    fn restart(&mut self, slot: Slot) -> Error {
        if let Err(e) = self.reset() {
            return e;
        }
        self.bus.write(RINTSTS, !INT_IO_BOTH);
        self.bus.write(IDSTS, u32::MAX);
        let was = core::mem::replace(&mut self.programming, true);
        let r = self.start(clock_update_word(slot), 0);
        self.programming &= was;
        if r.is_ok() {
            return Error::Stuck;
        }
        self.dead = true;
        Error::Dead
    }

    fn apply_clock_steps(&mut self, slot: Slot, d: Divs) -> Result<(), Error> {
        let s = slot as u32;
        let ena = self.bus.read(CLKENA) & !(1 << s | 1 << (16 + s));
        self.bus.write(CLKENA, ena);
        self.start(clock_update_word(slot), 0)?;
        let shift = 8 * s;
        let div = self.bus.read(CLKDIV) & !(0xFF << shift);
        self.bus.write(CLKDIV, div | d.card << shift);
        // CLKSRC: card n takes divider n (IDF: card0 = 0, card1 = 1).
        let src = self.bus.read(CLKSRC) & !(0x3 << (2 * s));
        self.bus.write(CLKSRC, src | s << (2 * s));
        if self.host != Some((d.src, d.host)) {
            self.host = None;
            if !self.bus.host_clock(d.src, d.host) {
                return Err(Error::Clock);
            }
            self.bus.delay_us(10);
            self.host = Some((d.src, d.host));
        }
        self.start(clock_update_word(slot), 0)?;
        self.bus.write(CLKENA, ena | 1 << s | 1 << (16 + s));
        self.start(clock_update_word(slot), 0)?;
        self.card[s as usize] = Some(d.card);
        Ok(())
    }

    /// Bring the controller to what `slot` asked for.
    fn select(&mut self, slot: Slot) -> Result<(), Error> {
        let st = self.slots[slot as usize];
        let i = slot as usize;
        if self.host != Some((st.want.src, st.want.host)) || self.card[i] != Some(st.want.card) {
            self.apply_clock(slot, st.want)?;
        }
        if self.width[i] != Some(st.width) {
            let mask = 1u32 << i | 1 << (16 + i);
            let w = self.bus.read(CTYPE) & !mask;
            self.bus.write(CTYPE, w | if st.width == Width::Four { 1 << i } else { 0 });
            self.width[i] = Some(st.width);
        }
        // one register for both slots, in clocks of the card that is used: two slots may share the host clock and differ here
        self.bus.write(TMOUT, tmout_word(st.want.hz()));
        Ok(())
    }

    /// Stop the IDMAC, reset everything, clear the status (the SDIO interrupt bits stay, the caller reads them) and
    /// reload the clock (IDF `sd_host_slot_reset_after_error`).
    fn recover(&mut self, slot: Slot) -> Error {
        let c = self.bus.read(CTRL) & !CTRL_USE_IDMAC;
        self.bus.write(CTRL, c | CTRL_DMA_RESET);
        let m = self.bus.read(BMOD) & !(BMOD_FB | BMOD_DE);
        self.bus.write(BMOD, m | BMOD_SWR);
        self.restart(slot)
    }

    /// Hand `d` to the IDMAC: chain, sync, program, enable (IDF `sd_host_dma_prepare`).
    fn arm(&mut self, d: &Data) -> Result<(), Error> {
        let mut descs = [[0u32; 4]; DESCS];
        let (t, b) = (&self.table, d.buf);
        if b.addr() < t.addr() + t.len() && t.addr() < b.addr() + b.len() {
            return Err(Error::Overlap);
        }
        let n = chain(&self.table, d, &mut descs).map_err(Error::Buffer)?;
        let t = self.table.addr();
        for (i, desc) in descs.iter().enumerate() {
            for (j, w) in desc.iter().enumerate() {
                // Unused descriptors are zeroed: OWN clear, so the IDMAC stops there if it ever ran past LD.
                let v = if i < n { *w } else { 0 };
                self.bus.mem_write(t + DESC_BYTES * i as u32 + 4 * j as u32, v);
            }
        }
        // `chain` checked the range
        let (lines, len) = d.lines();
        if !self.bus.cache_sync(lines, len) || !self.bus.cache_sync(t, TABLE_BYTES) {
            return Err(Error::Cache);
        }
        let b = &mut self.bus;
        b.write(BYTCNT, d.len);
        b.write(BLKSIZ, d.block);
        b.write(DBADDR, t);
        let c = b.read(CTRL);
        b.write(CTRL, c | CTRL_DMA_ENABLE | CTRL_USE_IDMAC);
        let m = b.read(BMOD);
        b.write(BMOD, m | BMOD_DE | BMOD_FB);
        b.write(PLDMND, 1);
        Ok(())
    }

    /// One transaction on `slot`: the command, its response (`[resp0..3]`, resp0 alone for a short one) and, with
    /// `data`, the DMA transfer. Every error with data, and every timeout, ends in `recover`: the IDMAC is never left
    /// running when this returns.
    pub fn transact(&mut self, slot: Slot, c: &Cmd, data: Option<&Data>) -> Result<[u32; 4], Error> {
        if self.dead {
            return Err(Error::Dead);
        }
        self.select(slot)?;
        self.bus.write(RINTSTS, !INT_IO_BOTH);
        self.bus.write(IDSTS, u32::MAX);
        if let Some(d) = data {
            self.arm(d)?;
        }
        let word = cmd_word(c, slot, data.map(|d| d.write));
        if let Err(e) = self.start(word, c.arg) {
            return Err(if e == Error::Stuck { self.recover(slot) } else { e });
        }
        if slot == Slot::Card && data.is_some_and(|d| d.write) {
            self.programming = true;
        }
        let crc = matches!(c.resp, Resp::Short | Resp::Long);
        let Some(st) = poll(&mut self.bus, CMD_US, |b| cmd_status(b.read(RINTSTS), crc)) else {
            return Err(self.recover(slot));
        };
        let mut resp = [0u32; 4];
        let words = if c.resp == Resp::Long { 4 } else { 1 };
        for (i, r) in resp.iter_mut().enumerate().take(words) {
            *r = self.bus.read(RESP0 + 4 * i);
        }
        if let Err(e) = st {
            if data.is_some() {
                self.recover(slot);
            }
            return Err(e);
        }
        if let Some(d) = data {
            self.finish_data(slot, d, c.open_ended())?;
        }
        if c.busy && !reg_wait(&mut self.bus, BUSY_US, STATUS, STATUS_DATA_BUSY, false) {
            return Err(Error::Busy);
        }
        Ok(resp)
    }

    /// Wait for the data phase, then make the buffer visible to the CPU. `open`: the host ends it with CMD12.
    fn finish_data(&mut self, slot: Slot, d: &Data, open: bool) -> Result<(), Error> {
        let st = self.slots[slot as usize];
        let mut us = data_us(d.len, st.want.hz(), st.width);
        if open && d.write {
            // between two blocks of a run the card may program what it has: the same bound as after a write
            us += BUSY_US;
        }
        let st = poll(&mut self.bus, us, |b| data_status(b.read(RINTSTS), b.read(IDSTS), d.write));
        match st {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                let r = self.recover(slot);
                return Err(if r == Error::Dead { r } else { e });
            }
            None => return Err(self.recover(slot)),
        }
        if open {
            // The next command must not meet the CMD12. IDF waits for nothing here and asks the card how it is, which is
            // what counts: a stop that got lost leaves the card outside its transfer state (`sdcard::ready`).
            let _ = reg_wait(&mut self.bus, STOP_US, RINTSTS, INT_STOP_END, true);
        }
        let (lines, len) = d.lines();
        if !d.write && !self.bus.cache_sync(lines, len) {
            return Err(Error::Cache);
        }
        Ok(())
    }
}

/// The chip: the SDMMC registers, kernel RAM through validated buffers, the L1/L2 cache sync, HP_SYS_CLKRST and the
/// SYSTIMER.
pub struct Mmio {
    _p: (),
}
impl Bus for Mmio {
    fn read(&mut self, off: usize) -> u32 {
        // SAFETY: an SDMMC register of this chip (offsets above, all below 0x100).
        unsafe { crate::mmio::read32(BASE + off) }
    }
    fn write(&mut self, off: usize, v: u32) {
        // SAFETY: as `read`; the host is the controller's only owner (`claim`).
        unsafe { crate::mmio::write32(BASE + off, v) }
    }
    fn mem_write(&mut self, addr: u32, v: u32) {
        // SAFETY: `addr` lies in a validated, line-aligned `KernelBuf` the host holds (the table): kernel RAM.
        unsafe { crate::mmio::write32(addr as usize, v) }
    }
    fn mem_read(&mut self, addr: u32) -> u32 {
        // SAFETY: as `mem_write`, a word of a validated `KernelBuf` the caller lent.
        unsafe { crate::mmio::read32(addr as usize) }
    }
    fn cache_sync(&mut self, addr: u32, len: u32) -> bool {
        // SAFETY: cache controller registers; `claim`'s contract makes this host one caller at a time (core 0,
        // outside traps), and the range is a validated `KernelBuf`.
        unsafe { crate::psram::map::cache_writeback_invalidate(addr as usize, len as usize) == 0 }
    }
    fn host_clock(&mut self, src: Source, div: u32) -> bool {
        crate::clock::sdmmc::configure(src, div)
    }
    fn now_us(&mut self) -> Option<u64> {
        crate::psram::systimer::now_us()
    }
    fn delay_us(&mut self, us: u32) {
        let t0 = self.now_us();
        let mut polls = us as u64 * POLLS_PER_US + 1000;
        while let (Some(a), Some(n)) = (t0, self.now_us()) {
            if n.saturating_sub(a) >= us as u64 || polls == 0 {
                return;
            }
            polls -= 1;
        }
        crate::uart::spin(us.saturating_mul(400));
    }
}

#[cfg_attr(not(target_arch = "riscv32"), allow(dead_code))]
static CLAIMED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// The right to own the host: on core 0 (`claim` reads the hart from mhartid, no caller names it), once.
#[cfg_attr(not(target_arch = "riscv32"), allow(dead_code))]
fn claim_from(flag: &core::sync::atomic::AtomicBool, hart: usize) -> bool {
    use core::sync::atomic::Ordering::AcqRel;
    hart == 0 && !flag.swap(true, AcqRel)
}

/// The host, once per boot and only on core 0 (mhartid read here, as `dma::DisplayFb::claim`; review-722 L3):
/// enables the controller's clock and reset (`clock::sdmmc::enable`, whose one owner this is) and brings it up on
/// `table`. None on another core or a second call.
///
/// # Safety
/// Outside any trap handler: the cache sync this host runs takes one caller at a time (as palloc's scrub and the
/// display write-back, all on core 0), and nothing else drives the SDMMC.
#[cfg(target_arch = "riscv32")]
pub unsafe fn claim(table: KernelBuf) -> Option<Result<Host<Mmio>, Error>> {
    if !claim_from(&CLAIMED, crate::trap::mhartid() as usize) {
        return None;
    }
    crate::clock::sdmmc::enable();
    Some(Host::new(Mmio { _p: () }, table))
}

#[cfg(test)]
pub(crate) mod fake;

#[cfg(test)]
mod tests;
