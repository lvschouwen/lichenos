//! SDIO on SDMMC slot 1: the C6 (#722). Card init (CMD5, CMD3, CMD7, CCCR and CIS, function 1, block size, 4-bit,
//! High Speed, the clock ladder), CMD52 and CMD53, and the host side of the ESP SDIO slave's register protocol
//! (`essl`). Ported from IDF 6.1 `components/sdmmc/sdmmc_io.c`, `sdmmc_init.c` and `include/sd_protocol_defs.h`, and
//! from `espressif/esp_serial_slave_link` 1.1.2 `essl_sdio.c` (all Apache-2.0).
//!
//! Polling only: the card's interrupt is read by the caller (`Host::io_int_pending`, or `essl::Link::intr` over the
//! bus), there is no IRQ until #628. Every wait is bounded; IDF's unbounded "function 1 ready" loops are not.
use crate::dma::KernelBuf;
use crate::sdmmc::{self, Bus, Cmd, Data, Host, Resp, Slot, Width};

pub const SLOT: Slot = Slot::C6;

// Commands (sd_protocol_defs.h).
pub const GO_IDLE: u8 = 0;
pub const SEND_RELATIVE_ADDR: u8 = 3;
pub const IO_SEND_OP_COND: u8 = 5;
pub const SELECT_CARD: u8 = 7;
pub const IO_RW_DIRECT: u8 = 52;
pub const IO_RW_EXTENDED: u8 = 53;

// CCCR (function 0) registers and bits.
pub const CCCR_REV: u32 = 0x00;
pub const CCCR_SD_REV: u32 = 0x01;
pub const CCCR_FN_ENABLE: u32 = 0x02;
pub const CCCR_FN_READY: u32 = 0x03;
pub const CCCR_INT_ENABLE: u32 = 0x04;
pub const CCCR_CTL: u32 = 0x06;
pub const CCCR_BUS_WIDTH: u32 = 0x07;
pub const CCCR_CARD_CAP: u32 = 0x08;
pub const CCCR_CISPTR: u32 = 0x09;
pub const CCCR_BLKSIZEL: u32 = 0x10;
pub const CCCR_HIGHSPEED: u32 = 0x13;
const CTL_RES: u8 = 1 << 3;
const BUS_WIDTH_4: u8 = 2;
const CAP_LSC: u8 = 1 << 6;
const CAP_4BLS: u8 = 1 << 7;
const HS_SUPPORT: u8 = 1 << 0;
const HS_ENABLE: u8 = 1 << 1;
/// Function 1's FBR (its block size registers sit at the same offsets as function 0's in the CCCR).
pub const FBR1: u32 = 0x100;
const FN1: u8 = 1 << 1;
/// The CIS lies in 0x1000..0x18000 (SD_IO_CIS_START, SD_IO_CIS_SIZE).
const CIS_START: u32 = 0x1000;
const CIS_END: u32 = 0x18000;
/// How many CIS bytes `read_cis` walks at most: the ESP slave's CIS is a few dozen.
pub const CIS_WALK: u32 = 256;

/// The pause after CMD0 (SDMMC_GO_IDLE_DELAY_MS).
pub const GO_IDLE_PAUSE_US: u32 = 20_000;
/// The OCR window this host offers: 3.2-3.4 V (SD_OCR_3_2_3_3 | SD_OCR_3_3_3_4, IDF `get_host_ocr` at 3.3 V).
pub const HOST_OCR: u32 = 0x0030_0000;
/// CMD5 retries while the card is not ready, and the pause between them (SDMMC_IO_SEND_OP_COND_DELAY_MS).
pub const OP_COND_TRIES: u32 = 100;
pub const OP_COND_PAUSE_US: u32 = 10_000;
/// Polls of FN_READY, a millisecond apart (essl waits forever; one second is far beyond the C6's boot).
pub const READY_TRIES: u32 = 1000;
pub const READY_PAUSE_US: u32 = 1000;

/// CMD52's argument (SD_ARG_CMD52_*): R/W 31, function [30:28], RAW 27, register [25:9], data [7:0].
pub const fn cmd52_arg(write: bool, func: u8, reg: u32, data: u8, raw: bool) -> u32 {
    (write as u32) << 31 | ((func & 7) as u32) << 28 | (raw as u32) << 27 | (reg & 0x1_FFFF) << 9 | data as u32
}

/// CMD53's argument (SD_ARG_CMD53_*): R/W 31, function [30:28], block mode 27, incrementing address 26, register
/// [25:9], count [8:0]: blocks in block mode (1..=511), bytes in byte mode (1..=512, 512 written as 0, SDIO spec
/// 5.3). None for a count out of range or a register past 17 bits.
pub const fn cmd53_arg(write: bool, func: u8, block_mode: bool, incr: bool, reg: u32, count: u32) -> Option<u32> {
    let max = if block_mode { 511 } else { 512 };
    if count == 0 || count > max || reg > 0x1_FFFF || func > 7 {
        return None;
    }
    let c = count & 0x1FF; // byte mode 512 -> 0
    Some((write as u32) << 31 | (func as u32) << 28 | (block_mode as u32) << 27 | (incr as u32) << 26 | reg << 9 | c)
}

/// R5's flags [15:8]: COM_CRC_ERROR 7, ILLEGAL_COMMAND 6, IO_CURRENT_STATE [5:4], ERROR 3, FUNCTION_NUMBER 1,
/// OUT_OF_RANGE 0. The first two report on the previous command, so only ERROR, FUNCTION_NUMBER and OUT_OF_RANGE fail
/// this one (IDF checks none of them).
pub const R5_FAIL: u8 = 0x08 | 0x02 | 0x01;
/// The data byte of an R5, or its failing flags.
pub const fn r5(resp: u32) -> Result<u8, Error> {
    let flags = (resp >> 8) as u8;
    if flags & R5_FAIL != 0 {
        return Err(Error::R5(flags));
    }
    Ok(resp as u8)
}

/// R4 (IO_SEND_OP_COND): C (ready) 31, number of functions [30:28], memory present 27, I/O OCR [23:0].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ocr(pub u32);
impl Ocr {
    pub const fn ready(self) -> bool {
        self.0 & 1 << 31 != 0
    }
    pub const fn functions(self) -> u32 {
        (self.0 >> 28) & 7
    }
    pub const fn memory(self) -> bool {
        self.0 & 1 << 27 != 0
    }
    pub const fn voltages(self) -> u32 {
        self.0 & 0xFF_FFFF
    }
}

/// Why an SDIO step failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Host(sdmmc::Error),
    /// The card flagged the command (`R5_FAIL` bits).
    R5(u8),
    /// No I/O function, or no voltage both sides take: not an SDIO card.
    NotIo,
    /// The card stayed busy (CMD5) or function 1 never became ready.
    NotReady,
    /// The card did not keep the block size written.
    BlockSize(u16),
    /// A request outside what CMD53 or the link can carry.
    Arg,
    /// The slave has no room for the packet, or less data than asked for.
    NoRoom,
}
impl From<sdmmc::Error> for Error {
    fn from(e: sdmmc::Error) -> Error {
        Error::Host(e)
    }
}

/// One CMD52: write `data` (when `write`) to `reg` of `func`, and return the byte the card answers with (the register
/// after the write with `raw`, the written byte without).
pub fn rw_direct<B: Bus>(h: &mut Host<B>, write: bool, func: u8, reg: u32, data: u8, raw: bool) -> Result<u8, Error> {
    let c = Cmd::new(IO_RW_DIRECT, cmd52_arg(write, func, reg, data, raw), Resp::Short);
    let resp = h.transact(SLOT, &c, None)?;
    r5(resp[0])
}
pub fn read_byte<B: Bus>(h: &mut Host<B>, func: u8, reg: u32) -> Result<u8, Error> {
    rw_direct(h, false, func, reg, 0, false)
}
pub fn write_byte<B: Bus>(h: &mut Host<B>, func: u8, reg: u32, v: u8) -> Result<(), Error> {
    rw_direct(h, true, func, reg, v, false).map(|_| ())
}

/// One CMD53 over `len` bytes at `buf + off`: block mode in blocks of `block` when `block_mode`, byte mode (one
/// transfer, at most 512 bytes) otherwise. On a failed data phase the function's transfer is aborted (CCCR I/O abort,
/// as IDF), which fails harmlessly when the card already left the data state.
// The arguments are CMD53's own fields (direction, function, register, address mode, count) plus the buffer range;
// a struct would only rename them for the four callers here.
#[allow(clippy::too_many_arguments)]
pub fn rw_extended<B: Bus>(
    h: &mut Host<B>,
    write: bool,
    func: u8,
    reg: u32,
    incr: bool,
    buf: &KernelBuf,
    off: u32,
    len: u32,
    block: Option<u32>,
) -> Result<u32, Error> {
    let (count, blk) = match block {
        Some(b) if b != 0 && len.is_multiple_of(b) => (len / b, b),
        Some(_) => return Err(Error::Arg),
        None => (len, len),
    };
    let arg = cmd53_arg(write, func, block.is_some(), incr, reg, count).ok_or(Error::Arg)?;
    let d = Data { buf, off, len, block: blk, write };
    match h.transact(SLOT, &Cmd::new(IO_RW_EXTENDED, arg, Resp::Short), Some(&d)) {
        Ok(resp) => r5(resp[0]).map(|_| len),
        Err(e) => {
            if !matches!(e, sdmmc::Error::Dead | sdmmc::Error::Buffer(_) | sdmmc::Error::Cache) {
                let _ = write_byte(h, 0, CCCR_CTL, func & 7);
            }
            Err(e.into())
        }
    }
}

/// What the card init asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// The top of the clock ladder (v2 ran 50 MHz, #583).
    pub max_hz: u32,
    pub four_bit: bool,
    /// Function 1's block size (essl: 512).
    pub block: u16,
}
pub const DEFAULT: Config = Config { max_hz: 50_000_000, four_bit: true, block: 512 };

/// The card as init found and left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Card {
    pub ocr: Ocr,
    pub rca: u16,
    pub cccr_rev: u8,
    pub sd_rev: u8,
    pub caps: u8,
    pub cis: u32,
    /// CISTPL_MANFID: (manufacturer, card id).
    pub manfid: Option<(u16, u16)>,
    pub block: u16,
    pub width: Width,
    pub high_speed: bool,
    pub hz: u32,
}

/// The clock ladder (#722): 400 kHz init, then 20, 40, 50 MHz. Above 25 MHz the card must take High Speed.
pub const LADDER: [u32; 3] = [20_000_000, 40_000_000, 50_000_000];
pub const DEFAULT_SPEED_MAX: u32 = 25_000_000;

/// Bring the C6 up on slot 1 (IDF `sdmmc_card_init` for an I/O-only card, then `essl_sdio_init`). `pins` is called
/// with the bus width each time it changes, after the card and host agree on it (the kernel moves D3 from a driven
/// high to the controller there; IDF does the same). Waits in place; a caller that may not (core 0's serve loop) runs
/// the same steps through `Probe`.
pub fn init<B: Bus>(h: &mut Host<B>, cfg: &Config, pins: &mut dyn FnMut(Width)) -> Result<Card, Error> {
    let mut p = Probe::new();
    loop {
        match p.step(h, cfg, pins) {
            Step::Wait(us) => h.bus().delay_us(us),
            Step::Ready(card) => return Ok(card),
            Step::Failed(e) => return Err(e),
        }
    }
}

/// What `Probe::step` asks of its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Call `step` again after at least this many microseconds.
    Wait(u32),
    Ready(Card),
    Failed(Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// I/O reset and CMD0.
    Reset,
    /// The first CMD5 (the card's functions and voltages).
    Query,
    /// CMD5 with our voltages until the card is ready; `u32` tries left.
    OpCond(u32, u32),
    /// Function 1 enabled, waiting for it; `u32` tries left.
    FnReady(Card, u32),
}

/// The card init as steps: each does a few bounded commands and returns, so the waits of a card that is slow or never
/// becomes ready (up to two seconds in all) pass between the caller's own work.
#[derive(Clone, Copy, Debug)]
pub struct Probe(Stage);

impl Default for Probe {
    fn default() -> Self {
        Self::new()
    }
}

impl Probe {
    pub const fn new() -> Self {
        Probe(Stage::Reset)
    }

    /// The next step. After `Ready` or `Failed` the probe starts over.
    pub fn step<B: Bus>(&mut self, h: &mut Host<B>, cfg: &Config, pins: &mut dyn FnMut(Width)) -> Step {
        match self.advance(h, cfg, pins) {
            Ok(Step::Wait(us)) => Step::Wait(us),
            Ok(done) => {
                self.0 = Stage::Reset;
                done
            }
            Err(e) => {
                self.0 = Stage::Reset;
                Step::Failed(e)
            }
        }
    }

    fn advance<B: Bus>(&mut self, h: &mut Host<B>, cfg: &Config, pins: &mut dyn FnMut(Width)) -> Result<Step, Error> {
        loop {
            match self.0 {
                Stage::Reset => {
                    go_idle(h, pins)?;
                    self.0 = Stage::Query;
                    return Ok(Step::Wait(GO_IDLE_PAUSE_US));
                }
                Stage::Query => self.0 = Stage::OpCond(query(h)?, OP_COND_TRIES),
                Stage::OpCond(want, left) => {
                    let o = Ocr(h.transact(SLOT, &Cmd::new(IO_SEND_OP_COND, want, Resp::ShortNoCrc), None)?[0]);
                    if o.ready() {
                        let rca = select(h)?;
                        let card = read_cccr(h, o, rca)?;
                        enable_function1(h)?;
                        self.0 = Stage::FnReady(card, READY_TRIES);
                        continue;
                    }
                    if left <= 1 {
                        return Err(Error::NotReady);
                    }
                    self.0 = Stage::OpCond(want, left - 1);
                    return Ok(Step::Wait(OP_COND_PAUSE_US));
                }
                Stage::FnReady(card, left) => {
                    if read_byte(h, 0, CCCR_FN_READY)? & FN1 != 0 {
                        return finish(h, cfg, pins, card).map(Step::Ready);
                    }
                    if left <= 1 {
                        return Err(Error::NotReady);
                    }
                    self.0 = Stage::FnReady(card, left - 1);
                    return Ok(Step::Wait(READY_PAUSE_US));
                }
            }
        }
    }
}

/// The slot at the probing clock, one bit wide, then an I/O reset and CMD0.
fn go_idle<B: Bus>(h: &mut Host<B>, pins: &mut dyn FnMut(Width)) -> Result<(), Error> {
    h.set_clock(SLOT, sdmmc::PROBE_HZ)?;
    h.set_width(SLOT, Width::One);
    pins(Width::One);
    // A card that runs from an earlier session answers this; a fresh one may not (IDF ignores the result too).
    let _ = write_byte(h, 0, CCCR_CTL, CTL_RES);
    h.transact(SLOT, &Cmd::new(GO_IDLE, 0, Resp::None), None)?;
    Ok(())
}

/// The first CMD5: the voltages both sides take, for the card that has an I/O function.
fn query<B: Bus>(h: &mut Host<B>) -> Result<u32, Error> {
    let first = Ocr(h.transact(SLOT, &Cmd::new(IO_SEND_OP_COND, 0, Resp::ShortNoCrc), None)?[0]);
    let want = first.voltages() & HOST_OCR;
    if first.functions() == 0 || want == 0 {
        return Err(Error::NotIo);
    }
    Ok(want)
}

/// CMD3, CMD7: the card selected, with the address it chose.
fn select<B: Bus>(h: &mut Host<B>) -> Result<u16, Error> {
    let r6 = h.transact(SLOT, &Cmd::new(SEND_RELATIVE_ADDR, 0, Resp::Short), None)?[0];
    let rca = (r6 >> 16) as u16;
    h.transact(SLOT, &Cmd::new(SELECT_CARD, (rca as u32) << 16, Resp::Short), None)?;
    Ok(rca)
}

/// Function 1 is ready: its interrupt, the block size, the bus width, High Speed and the clock ladder.
fn finish<B: Bus>(h: &mut Host<B>, cfg: &Config, pins: &mut dyn FnMut(Width), mut card: Card) -> Result<Card, Error> {
    // essl: the host polls, but the card only reports through INT_PENDING when these are on.
    let ie = read_byte(h, 0, CCCR_INT_ENABLE)?;
    write_byte(h, 0, CCCR_INT_ENABLE, ie | 1 | FN1)?;
    card.block = set_block_size(h, cfg.block)?;
    if cfg.four_bit && (card.caps & CAP_LSC == 0 || card.caps & CAP_4BLS != 0) {
        write_byte(h, 0, CCCR_BUS_WIDTH, BUS_WIDTH_4)?;
        h.set_width(SLOT, Width::Four);
        pins(Width::Four);
        card.width = Width::Four;
    }
    card.high_speed = cfg.max_hz > DEFAULT_SPEED_MAX && high_speed(h)?;
    card.hz = ladder(h, cfg.max_hz, card.high_speed, card.cccr_rev)?;
    Ok(card)
}

/// CCCR revision, card capabilities and the common CIS (its manufacturer tuple).
fn read_cccr<B: Bus>(h: &mut Host<B>, ocr: Ocr, rca: u16) -> Result<Card, Error> {
    let cccr_rev = read_byte(h, 0, CCCR_REV)?;
    let sd_rev = read_byte(h, 0, CCCR_SD_REV)?;
    let caps = read_byte(h, 0, CCCR_CARD_CAP)?;
    let mut cis = 0;
    for i in 0..3 {
        cis |= (read_byte(h, 0, CCCR_CISPTR + i)? as u32) << (8 * i);
    }
    let manfid = if (CIS_START..CIS_END).contains(&cis) { read_manfid(h, cis)? } else { None };
    Ok(Card {
        ocr,
        rca,
        cccr_rev,
        sd_rev,
        caps,
        cis,
        manfid,
        block: 0,
        width: Width::One,
        high_speed: false,
        hz: sdmmc::PROBE_HZ,
    })
}

/// CIS tuple codes (SDIO spec 16.5).
const CISTPL_NULL: u8 = 0x00;
const CISTPL_MANFID: u8 = 0x20;
const CISTPL_END: u8 = 0xFF;

/// Walk the CIS tuples from `cis` (at most `CIS_WALK` bytes) for CISTPL_MANFID. None when the chain ends first.
fn read_manfid<B: Bus>(h: &mut Host<B>, cis: u32) -> Result<Option<(u16, u16)>, Error> {
    let mut at = cis;
    while at < cis + CIS_WALK {
        let code = read_byte(h, 0, at)?;
        match code {
            CISTPL_END => return Ok(None),
            CISTPL_NULL => {
                at += 1;
                continue;
            }
            _ => {}
        }
        let len = read_byte(h, 0, at + 1)? as u32;
        if code == CISTPL_MANFID && len >= 4 {
            let mut b = [0u8; 4];
            for (i, v) in b.iter_mut().enumerate() {
                *v = read_byte(h, 0, at + 2 + i as u32)?;
            }
            return Ok(Some((u16::from_le_bytes([b[0], b[1]]), u16::from_le_bytes([b[2], b[3]]))));
        }
        at += 2 + len;
    }
    Ok(None)
}

/// Enable function 1 (`Probe` then waits for it).
fn enable_function1<B: Bus>(h: &mut Host<B>) -> Result<(), Error> {
    let ioe = read_byte(h, 0, CCCR_FN_ENABLE)?;
    write_byte(h, 0, CCCR_FN_ENABLE, ioe | FN1)
}

/// Block size `block` for function 0 and function 1, read back (essl). Function 1's is what CMD53 block mode uses.
fn set_block_size<B: Bus>(h: &mut Host<B>, block: u16) -> Result<u16, Error> {
    if block == 0 || block > 2048 {
        return Err(Error::Arg);
    }
    let [lo, hi] = block.to_le_bytes();
    let mut got = 0;
    for base in [0, FBR1] {
        write_byte(h, 0, base + CCCR_BLKSIZEL, lo)?;
        write_byte(h, 0, base + CCCR_BLKSIZEL + 1, hi)?;
        got = u16::from_le_bytes([read_byte(h, 0, base + CCCR_BLKSIZEL)?, read_byte(h, 0, base + CCCR_BLKSIZEL + 1)?]);
        if got != block {
            return Err(Error::BlockSize(got));
        }
    }
    Ok(got)
}

/// Ask for High Speed (CMD52 read-after-write of EHS): true when the card reports both SHS and EHS.
fn high_speed<B: Bus>(h: &mut Host<B>) -> Result<bool, Error> {
    let v = rw_direct(h, true, 0, CCCR_HIGHSPEED, HS_ENABLE, true)?;
    Ok(v & (HS_SUPPORT | HS_ENABLE) == HS_SUPPORT | HS_ENABLE)
}

/// The rungs `ladder` climbs for a top of `max_hz`: each LADDER step up to it, those above 25 MHz only in High
/// Speed. 0 ends the list.
pub const fn rungs(max_hz: u32, hs: bool) -> [u32; 3] {
    let mut out = [0; 3];
    let mut n = 0;
    let mut i = 0;
    while i < LADDER.len() {
        let hz = LADDER[i];
        if hz <= max_hz && (hs || hz <= DEFAULT_SPEED_MAX) {
            out[n] = hz;
            n += 1;
        }
        i += 1;
    }
    out
}

/// Climb the clock ladder: at each rung read the CCCR revision back; a rung that fails (or a source the chip cannot
/// make) drops back to the one before and stops there. Returns the clock the slot runs at.
fn ladder<B: Bus>(h: &mut Host<B>, max_hz: u32, hs: bool, rev: u8) -> Result<u32, Error> {
    let mut good = h.clock(SLOT);
    for hz in rungs(max_hz, hs) {
        if hz == 0 {
            break;
        }
        let ok = h.set_clock(SLOT, hz).is_ok() && read_byte(h, 0, CCCR_REV).is_ok_and(|v| v == rev);
        if !ok {
            if h.is_dead() {
                return Err(Error::Host(sdmmc::Error::Dead));
            }
            h.set_clock(SLOT, good)?;
            read_byte(h, 0, CCCR_REV)?;
            break;
        }
        good = h.clock(SLOT);
    }
    Ok(good)
}

/// Slot 1's pads on the badge (v2 `sdkconfig.defaults`: CONFIG_ESP_HOSTED_HOST_SDIO_PIN_*): CLK, CMD, D0..D3.
pub const PIN_CLK: u32 = 32;
pub const PIN_CMD: u32 = 33;
pub const PIN_D: [u32; 4] = [28, 31, 30, 29];

/// Route slot 1 through the GPIO matrix (IDF `sdmmc_slot_io_config` with the matrix): CLK out, CMD and D0..D2 both
/// ways with pull-ups. D3 is driven high by GPIO until the bus is 4-bit (a low D3 at CMD0 would put the slave in SPI
/// mode), then handed to the controller: call with `Width::One` before `init` and pass this as its `pins`.
pub fn route_pins(w: Width) -> Result<(), crate::gpio::RouteError> {
    use crate::gpio::{self, sig, Drive, Oen, Pad, Pull};
    let io = Pad { input: true, pull: Pull::Up, drive: Drive::Cap2 };
    gpio::configure_pad(PIN_CLK, Pad { input: false, pull: Pull::None, drive: Drive::Cap2 })?;
    gpio::route_output(PIN_CLK, sig::SD1_CCLK_OUT, Oen::Peripheral, false)?;
    let mut lines = [(PIN_CMD, sig::SD1_CCMD); 5];
    for (n, pin) in PIN_D.iter().enumerate() {
        lines[n + 1] = (*pin, sig::sd1_data(n as u32));
    }
    let used = if w == Width::Four { 5 } else { 4 };
    for &(pin, s) in &lines[..used] {
        gpio::configure_pad(pin, io)?;
        gpio::route_output(pin, s, Oen::Peripheral, false)?;
        gpio::route_input(pin, s, false)?;
    }
    // No card-detect, write-protect or interrupt lines on this slot: present, writable, and the SDIO interrupt edge
    // left to DAT1 (IDF: the interrupt is ~(int_n | card_int | card_detect), so INT_N and CD must sit high and low).
    gpio::tie_input(sig::SD1_DETECT_N_IN, false)?;
    gpio::tie_input(sig::SD1_WRITE_PRT_IN, false)?;
    gpio::tie_input(sig::SD1_INT_N_IN, true)?;
    if w == Width::One {
        gpio::configure_pad(PIN_D[3], io)?;
        gpio::output(PIN_D[3], true);
    }
    Ok(())
}

/// The host side of the ESP SDIO slave (`essl_sdio.c`): its SLCHOST registers in function 1, the transmit token and
/// receive length counters, the interrupt registers, and packets at the end of the CMD53 window.
pub mod essl {
    use super::*;

    // SLCHOST registers (essl_sdio.c; the slave decodes only the low 10 bits, so its base does not matter).
    pub const TOKEN_RDATA: u32 = 0x44;
    pub const INT_RAW: u32 = 0x50;
    pub const INT_ST: u32 = 0x58;
    pub const PKT_LEN: u32 = 0x60;
    pub const CONF_W0: u32 = 0x6C;
    pub const CONF_W7: u32 = 0x8C;
    pub const INT_CLR: u32 = 0xD4;
    pub const FUNC1_INT_ENA: u32 = 0xDC;
    /// Packets end at this address: a packet of n bytes is written to or read from `END - n`.
    pub const END: u32 = 0x1F800;
    pub const TX_BUFFER_MAX: u32 = 0x1000;
    pub const RX_BYTE_MAX: u32 = 0x10_0000;
    /// ESSL_SDIO_DEF_ESP32C6.new_packet_intr_mask.
    pub const NEW_PACKET_INTR: u32 = 1 << 23;
    /// The slave's block size (essl: "our driver doesn't support block size other than 512").
    pub const BLOCK: u32 = 512;

    /// The address of shared register `pos` (0..60; essl: W7 is the interrupt register, so 28.. skip it).
    pub const fn conf_w(pos: u32) -> Option<u32> {
        if pos >= 60 {
            return None;
        }
        let p = if pos >= 28 { pos + 4 } else { pos };
        Some(CONF_W0 + p + if p > 23 { 4 } else { 0 } + if p > 31 { 12 } else { 0 })
    }
    /// TOKEN_RDATA's buffer counter [27:16].
    pub const fn token(word: u32) -> u32 {
        (word >> 16) & (TX_BUFFER_MAX - 1)
    }
    /// PKT_LEN's byte counter [19:0].
    pub const fn pkt_len(word: u32) -> u32 {
        word & (RX_BYTE_MAX - 1)
    }
    /// Slave buffers free: what it loaded less what the host used, modulo the 12-bit counter.
    pub const fn tx_free(latest: u32, sent: u32) -> u32 {
        (latest + TX_BUFFER_MAX - sent % TX_BUFFER_MAX) % TX_BUFFER_MAX
    }
    /// Bytes waiting: what the slave queued less what the host read, modulo the 20-bit counter.
    pub const fn rx_pending(latest: u32, got: u32) -> u32 {
        (latest + RX_BYTE_MAX - got % RX_BYTE_MAX) % RX_BYTE_MAX
    }

    /// One CMD53 of a packet: `len` bytes from `off` of the packet, at `addr`, in blocks or bytes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Part {
        pub off: u32,
        pub addr: u32,
        pub len: u32,
        pub blocks: bool,
    }
    /// essl's split of an n-byte packet: the whole blocks first, then the rest rounded up to words (the slave drops
    /// what lies past the packet's end address). None for 0 or a rest that a byte-mode CMD53 cannot carry.
    pub const fn plan(n: u32) -> Option<[Option<Part>; 2]> {
        if n == 0 || n >= END {
            return None;
        }
        let whole = n / BLOCK * BLOCK;
        let rest = n - whole;
        let a = if whole > 0 { Some(Part { off: 0, addr: END - n, len: whole, blocks: true }) } else { None };
        let b = if rest > 0 {
            Some(Part { off: whole, addr: END - rest, len: (rest + 3) & !3, blocks: false })
        } else {
            None
        };
        Some([a, b])
    }

    /// One packet of `len` bytes between `buf` and the slave, in `plan`'s CMD53s. The counters are the caller's (the
    /// P4 link session keeps its own, `lichen-link-host`); `Link::send` and `recv` do both.
    pub fn packet<B: Bus>(h: &mut Host<B>, write: bool, buf: &KernelBuf, len: u32) -> Result<(), Error> {
        for p in plan(len).ok_or(Error::Arg)?.into_iter().flatten() {
            let block = if p.blocks { Some(BLOCK) } else { None };
            rw_extended(h, write, 1, p.addr, true, buf, p.off, p.len, block)?;
        }
        Ok(())
    }

    /// Copy `data` into the start of `buf` (words, the tail zero padded) for a following `packet` write.
    pub fn fill<B: Bus>(h: &mut Host<B>, buf: &KernelBuf, data: &[u8]) -> Result<(), Error> {
        if data.len() > buf.len() as usize {
            return Err(Error::Arg);
        }
        for (i, c) in data.chunks(4).enumerate() {
            let mut w = [0u8; 4];
            w[..c.len()].copy_from_slice(c);
            h.bus().mem_write(buf.addr() + 4 * i as u32, u32::from_le_bytes(w));
        }
        Ok(())
    }

    /// Copy the start of `buf` into `out`, after a `packet` read.
    pub fn drain<B: Bus>(h: &mut Host<B>, buf: &KernelBuf, out: &mut [u8]) -> Result<(), Error> {
        if out.len() > buf.len() as usize {
            return Err(Error::Arg);
        }
        for (i, c) in out.chunks_mut(4).enumerate() {
            let w = h.bus().mem_read(buf.addr() + 4 * i as u32).to_le_bytes();
            let n = c.len();
            c.copy_from_slice(w.get(..n).unwrap_or(&[]));
        }
        Ok(())
    }

    /// The counters of one link (`essl_sdio_context_t`). `buffer` is the slave's receive buffer size, agreed
    /// beforehand: a packet costs one slave buffer per started `buffer` bytes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Link {
        pub buffer: u32,
        pub tx_sent: u32,
        pub tx_latest: u32,
        pub rx_got: u32,
        pub rx_latest: u32,
    }

    impl Link {
        pub const fn new(buffer: u32) -> Link {
            Link { buffer, tx_sent: 0, tx_latest: 0, rx_got: 0, rx_latest: 0 }
        }

        /// A 32-bit SLCHOST register, read in one CMD53 so the counters cannot tear. `scratch` is a line of the
        /// caller's DMA memory.
        pub fn read_reg<B: Bus>(h: &mut Host<B>, scratch: &KernelBuf, reg: u32) -> Result<u32, Error> {
            rw_extended(h, false, 1, reg, true, scratch, 0, 4, None)?;
            Ok(h.bus().mem_read(scratch.addr()))
        }
        pub fn write_reg<B: Bus>(h: &mut Host<B>, scratch: &KernelBuf, reg: u32, v: u32) -> Result<(), Error> {
            if scratch.len() < 4 {
                return Err(Error::Arg);
            }
            h.bus().mem_write(scratch.addr(), v);
            rw_extended(h, true, 1, reg, true, scratch, 0, 4, None).map(|_| ())
        }

        /// Re-read the slave's buffer counter; returns the free buffers.
        pub fn update_tx<B: Bus>(&mut self, h: &mut Host<B>, scratch: &KernelBuf) -> Result<u32, Error> {
            self.tx_latest = token(Self::read_reg(h, scratch, TOKEN_RDATA)?);
            Ok(tx_free(self.tx_latest, self.tx_sent))
        }
        /// Re-read the slave's byte counter; returns the bytes waiting.
        pub fn update_rx<B: Bus>(&mut self, h: &mut Host<B>, scratch: &KernelBuf) -> Result<u32, Error> {
            self.rx_latest = pkt_len(Self::read_reg(h, scratch, PKT_LEN)?);
            Ok(rx_pending(self.rx_latest, self.rx_got))
        }

        /// Send `len` bytes at the start of `buf` (rounded up to words inside it). Refused without enough slave
        /// buffers after one counter update.
        pub fn send<B: Bus>(
            &mut self,
            h: &mut Host<B>,
            scratch: &KernelBuf,
            buf: &KernelBuf,
            len: u32,
        ) -> Result<(), Error> {
            let need = len.div_ceil(self.buffer.max(1));
            if tx_free(self.tx_latest, self.tx_sent) < need && self.update_tx(h, scratch)? < need {
                return Err(Error::NoRoom);
            }
            self.parts(h, true, buf, len)?;
            self.tx_sent = (self.tx_sent + need) % TX_BUFFER_MAX;
            Ok(())
        }

        /// Read `len` bytes into the start of `buf`. Refused when fewer are waiting after one counter update.
        pub fn recv<B: Bus>(
            &mut self,
            h: &mut Host<B>,
            scratch: &KernelBuf,
            buf: &KernelBuf,
            len: u32,
        ) -> Result<(), Error> {
            if rx_pending(self.rx_latest, self.rx_got) < len && self.update_rx(h, scratch)? < len {
                return Err(Error::NoRoom);
            }
            self.parts(h, false, buf, len)?;
            self.rx_got = (self.rx_got + len) % RX_BYTE_MAX;
            Ok(())
        }

        fn parts<B: Bus>(&self, h: &mut Host<B>, write: bool, buf: &KernelBuf, len: u32) -> Result<(), Error> {
            packet(h, write, buf, len)
        }

        /// INT_RAW and INT_ST of the slave's host interrupt (the caller's poll; `NEW_PACKET_INTR` is a packet).
        pub fn intr<B: Bus>(h: &mut Host<B>, scratch: &KernelBuf) -> Result<(u32, u32), Error> {
            Ok((Self::read_reg(h, scratch, INT_RAW)?, Self::read_reg(h, scratch, INT_ST)?))
        }
        pub fn clear_intr<B: Bus>(h: &mut Host<B>, scratch: &KernelBuf, mask: u32) -> Result<(), Error> {
            Self::write_reg(h, scratch, INT_CLR, mask)
        }
        pub fn set_intr_ena<B: Bus>(h: &mut Host<B>, scratch: &KernelBuf, mask: u32) -> Result<(), Error> {
            Self::write_reg(h, scratch, FUNC1_INT_ENA, mask)
        }
        /// Raise slave interrupts 0..7 (CONF_W7, one byte).
        pub fn send_slave_intr<B: Bus>(h: &mut Host<B>, mask: u8) -> Result<(), Error> {
            write_byte(h, 1, CONF_W7, mask)
        }
        /// Shared register `pos` (`conf_w`), one byte by CMD52.
        pub fn read_conf<B: Bus>(h: &mut Host<B>, pos: u32) -> Result<u8, Error> {
            read_byte(h, 1, conf_w(pos).ok_or(Error::Arg)?)
        }
        pub fn write_conf<B: Bus>(h: &mut Host<B>, pos: u32, v: u8) -> Result<(), Error> {
            write_byte(h, 1, conf_w(pos).ok_or(Error::Arg)?, v)
        }
    }
}

#[cfg(test)]
mod tests;
