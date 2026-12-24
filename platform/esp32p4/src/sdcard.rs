//! The SD memory card on SDMMC slot 0 (#630), on the #722 host core. Ported from IDF 6.1's `sdmmc_init.c`,
//! `sdmmc_cmd.c`, `sdmmc_sd.c` and `sd_pwr_ctrl_by_on_chip_ldo.c` (Apache-2.0); the pins, the LDO channel and the bus
//! choices are v2's (`firmware/components/sdcard/sdcard.c`, #60, #121, #583).
//!
//! What this driver does differently from IDF:
//! - Bring-up is a step machine (`Probe::step`): each step runs a bounded handful of commands and says how long to
//!   wait before the next, so core 0's serve loop never spins through ACMD41's up-to-a-second power-up.
//! - No card-detect line on this slot (CD is tied to "present", `route_pins`): a card that never answers CMD55 is
//!   `Error::Absent`, a normal outcome the kernel reports, never a fault.
//! - A transfer is a run of 1 to `RUN_MAX` blocks (#830): CMD17 / CMD24 for one, CMD18 / CMD25 for more, which the host
//!   core ends with CMD12 by itself. Nothing is refilled on the way: the descriptor table bounds the run.
//! - Data moves only through a caller's `KernelBuf` (kernel internal RAM, never PSRAM: #121, #260).
//! - A run that fails is stopped on the card too (`stop`), so that the next command finds the card in its transfer state.
//!   How much of a failed write the card has is not known.
//! - Default speed only: 20 MHz (PLL_F160M / 4 / 2) over four lines. High speed (CMD6 function 1, then 40 MHz; v2 #583) would
//!   go into `finish`, behind the status read that proves this clock: not done yet, it needs bench rows of its own (#830).
//!   VO4 is the card's VDD too, so there is no 1.8 V UHS-I switch either (v2 #60).
use crate::dma::KernelBuf;
use crate::sdmmc::{self, Bus, Cmd, Data, Host, Resp, Slot, Width};

/// The card's slot: IO_MUX pads 39..44, function 0 (`sdmmc_pins.h`: CLK 43, CMD 44, D0..D3 39..42).
pub const SLOT: Slot = Slot::Card;
pub const PIN_CLK: u32 = 43;
pub const PIN_CMD: u32 = 44;
pub const PIN_D: [u32; 4] = [39, 40, 41, 42];
/// SDMMC_LL_IOMUX_FUNC: slot 0's IO_MUX function on its pads.
pub const IOMUX_FUNC: u32 = 0;

/// Bytes per block (SDHC/SDXC fix it, an SDSC card is set to it with CMD16).
pub const BLOCK: u32 = 512;
/// The most blocks of one run: what the host's descriptor table carries.
pub const RUN_MAX: u32 = sdmmc::XFER_MAX / BLOCK;

// SD commands (Physical Layer Simplified Specification 4.7.4).
pub const GO_IDLE: u8 = 0;
pub const ALL_SEND_CID: u8 = 2;
pub const SEND_RELATIVE_ADDR: u8 = 3;
pub const SELECT_CARD: u8 = 7;
pub const SEND_IF_COND: u8 = 8;
pub const SEND_CSD: u8 = 9;
pub const SEND_STATUS: u8 = 13;
pub const SET_BLOCKLEN: u8 = 16;
pub const READ_SINGLE: u8 = 17;
pub const WRITE_SINGLE: u8 = 24;
pub const APP_CMD: u8 = 55;
/// Application commands (after APP_CMD).
pub const ACMD_SET_BUS_WIDTH: u8 = 6;
pub const ACMD_SEND_OP_COND: u8 = 41;

/// CMD8's argument: 2.7-3.6 V and the check pattern 0xAA; a v2 card echoes it.
pub const IF_COND_ARG: u32 = 0x1AA;
/// OCR: the 2.7-3.6 V window, HCS (the host takes high capacity), busy (clear while powering up, `OCR_READY` once up).
pub const OCR_VOLTAGES: u32 = 0x00FF_8000;
pub const OCR_HCS: u32 = 1 << 30;
pub const OCR_READY: u32 = 1 << 31;
/// R1's error bits (IDF `SD_R1_ERRORS`... spelled out: out of range 31, address 30, block length 29, erase sequence
/// 28, erase parameter 27, write protect 26, lock 24, CRC 23, illegal command 22, ECC 21, CC 20, error 19, CSD
/// overwrite 16, WP erase skip 15, AKE sequence 3).
pub const R1_ERRORS: u32 = 0xFDF9_8008;
const R1_OUT_OF_RANGE: u32 = 1 << 31;
/// R1 CURRENT_STATE [12:9]: transfer.
pub const R1_STATE_TRAN: u32 = 4;
/// R1 CURRENT_STATE: programming what was written.
pub const R1_STATE_PRG: u32 = 7;
/// R1 READY_FOR_DATA [8].
pub const R1_READY: u32 = 1 << 8;
/// The pause between two looks at a card that programs.
const LOOK_PAUSE_US: u32 = 50;
/// R6's error bits (its status part: CRC 15, illegal command 14, error 13).
pub const R6_ERRORS: u32 = 0xE000;
/// ACMD6's argument for four data lines.
pub const BUS_WIDTH_4: u32 = 2;

/// ACMD41 rounds and the pause between them: a card has a second to power up (spec 4.2.3.1), as IDF's 100 x 10 ms.
pub const OP_COND_TRIES: u32 = 100;
pub const OP_COND_PAUSE_US: u32 = 10_000;
/// The card's VDD ramp before the first command (v2 SD_POWER_UP_MS), and the pause after CMD0.
pub const POWER_UP_US: u32 = 10_000;
pub const GO_IDLE_PAUSE_US: u32 = 1_000;
/// The data clock: PLL_F160M / 4 / 2 (`sdmmc::dividers`). Default speed (at most 25 MHz) needs no CMD6; v2 ran 20 MHz before #583.
pub const DATA_HZ: u32 = 20_000_000;

/// Why the card is not usable, or a block transfer failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Host(sdmmc::Error),
    /// Nothing answered APP_CMD at the first ACMD41 round: no card in the slot (or no power to it).
    Absent,
    /// The card answered CMD8 with another pattern or voltage, or its OCR shares no voltage with the host.
    Unusable,
    /// ACMD41 never reported the card powered up.
    NotReady,
    /// The card flagged an error in its R1 / R6 status (the raw word).
    Status(u32),
    /// The CSD is a structure this driver does not read (SDUC), or describes no capacity.
    Csd,
    /// A block outside the card, or an address the command cannot carry.
    Range,
}
impl From<sdmmc::Error> for Error {
    fn from(e: sdmmc::Error) -> Error {
        Error::Host(e)
    }
}

/// A card that came up: selected, four bits wide, at `hz`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Card {
    pub rca: u16,
    /// SDHC / SDXC: block addressing (an SDSC card takes byte addresses).
    pub high_capacity: bool,
    /// 512-byte blocks.
    pub sectors: u64,
    pub width: Width,
    pub hz: u32,
    pub cid: [u32; 4],
    /// The CSD's permanent or temporary write protection.
    pub write_protected: bool,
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
enum State {
    Start,
    OpCond { v2: bool, round: u32 },
    Done,
}

/// The card's bring-up (IDF `sdmmc_card_init` for a memory card) as steps. A step is at most CMD0 + CMD8, or one
/// ACMD41 round, or the final enumeration (CMD2, CMD3, CMD9, CMD7, CMD16, ACMD6, CMD13): each command is bounded by
/// the host core's deadlines, so a step without a card costs a few response timeouts (255 clocks at 400 kHz each).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Probe {
    state: State,
}
impl Default for Probe {
    fn default() -> Probe {
        Probe::new()
    }
}

impl Probe {
    pub const fn new() -> Probe {
        Probe { state: State::Start }
    }

    /// One step; after `Ready` or `Failed` every further call answers `Failed(NotReady)` (start a new `Probe`).
    pub fn step<B: Bus>(&mut self, h: &mut Host<B>) -> Step {
        let r = match self.state {
            State::Start => self.start(h),
            State::OpCond { v2, round } => self.op_cond(h, v2, round),
            State::Done => return Step::Failed(Error::NotReady),
        };
        match r {
            Ok(s) => {
                if !matches!(s, Step::Wait(_)) {
                    self.state = State::Done;
                }
                s
            }
            Err(e) => {
                self.state = State::Done;
                Step::Failed(e)
            }
        }
    }

    /// The probing clock, one line, CMD0, then CMD8: an echo is a v2 card, no answer a v1 card (or none at all,
    /// which the first ACMD41 round tells).
    fn start<B: Bus>(&mut self, h: &mut Host<B>) -> Result<Step, Error> {
        h.set_clock(SLOT, sdmmc::PROBE_HZ)?;
        h.set_width(SLOT, Width::One);
        h.transact(SLOT, &Cmd::new(GO_IDLE, 0, Resp::None), None)?;
        h.programmed();
        h.bus().delay_us(GO_IDLE_PAUSE_US);
        let v2 = match h.transact(SLOT, &Cmd::new(SEND_IF_COND, IF_COND_ARG, Resp::Short), None) {
            Ok(r) if r[0] & 0xFFF == IF_COND_ARG => true,
            Ok(_) => return Err(Error::Unusable),
            Err(sdmmc::Error::CmdTimeout) => false,
            Err(e) => return Err(e.into()),
        };
        self.state = State::OpCond { v2, round: 0 };
        self.op_cond(h, v2, 0)
    }

    /// One ACMD41 round. No answer to the first APP_CMD is an empty slot.
    fn op_cond<B: Bus>(&mut self, h: &mut Host<B>, v2: bool, round: u32) -> Result<Step, Error> {
        let arg = OCR_VOLTAGES | if v2 { OCR_HCS } else { 0 };
        match h.transact(SLOT, &Cmd::new(APP_CMD, 0, Resp::Short), None) {
            Ok(_) => {}
            Err(sdmmc::Error::CmdTimeout) if round == 0 => return Err(Error::Absent),
            Err(e) => return Err(e.into()),
        }
        let ocr = h.transact(SLOT, &Cmd::new(ACMD_SEND_OP_COND, arg, Resp::ShortNoCrc), None)?[0];
        if ocr & OCR_VOLTAGES == 0 {
            return Err(Error::Unusable);
        }
        if ocr & OCR_READY != 0 {
            return finish(h, v2 && ocr & OCR_HCS != 0).map(Step::Ready);
        }
        if round + 1 >= OP_COND_TRIES {
            return Err(Error::NotReady);
        }
        self.state = State::OpCond { v2, round: round + 1 };
        Ok(Step::Wait(OP_COND_PAUSE_US))
    }
}

/// From powered up to selected, four bits wide, at `DATA_HZ`: CID, RCA, CSD, select, block length (SDSC), bus width,
/// then a status read at the new clock (the first transaction that runs it).
fn finish<B: Bus>(h: &mut Host<B>, high_capacity: bool) -> Result<Card, Error> {
    let cid = h.transact(SLOT, &Cmd::new(ALL_SEND_CID, 0, Resp::Long), None)?;
    let r6 = h.transact(SLOT, &Cmd::new(SEND_RELATIVE_ADDR, 0, Resp::Short), None)?[0];
    if r6 & R6_ERRORS != 0 {
        return Err(Error::Status(r6));
    }
    let rca = (r6 >> 16) as u16;
    let arg = (rca as u32) << 16;
    let csd = h.transact(SLOT, &Cmd::new(SEND_CSD, arg, Resp::Long), None)?;
    let sectors = csd_sectors(&csd).ok_or(Error::Csd)?;
    // (one place that sends and checks, for KCOLD's sake)
    for (index, arg) in [(SELECT_CARD, arg), (SET_BLOCKLEN, BLOCK), (APP_CMD, arg), (ACMD_SET_BUS_WIDTH, BUS_WIDTH_4)] {
        if index != SET_BLOCKLEN || !high_capacity {
            let c = Cmd { index, arg, resp: Resp::Short, busy: index == SELECT_CARD };
            r1(h.transact(SLOT, &c, None)?[0])?;
        }
    }
    h.set_width(SLOT, Width::Four);
    let hz = h.set_clock(SLOT, DATA_HZ)?;
    wait(h, rca, 0)?;
    Ok(Card {
        rca,
        high_capacity,
        sectors,
        width: Width::Four,
        hz,
        cid,
        write_protected: csd_bits(&csd, 13, 1) | csd_bits(&csd, 12, 1) != 0,
    })
}

/// An R1 with an error bit is `Status`.
pub const fn r1(r: u32) -> Result<u32, Error> {
    if r & R1_ERRORS != 0 {
        Err(Error::Status(r))
    } else {
        Ok(r)
    }
}

/// `len` bits of a 128-bit register (CID, CSD) from bit `start`, in the specification's numbering: `r[0]` holds bits
/// 31..0 (as the controller's RESP0..3 and IDF's `MMC_RSP_BITS`). `len` is at most 32.
pub const fn csd_bits(r: &[u32; 4], start: u32, len: u32) -> u32 {
    let w = (start / 32) as usize;
    let sh = start % 32;
    let mut v = (r[w] >> sh) as u64;
    if sh + len > 32 && w + 1 < 4 {
        v |= (r[w + 1] as u64) << (32 - sh);
    }
    let mask = if len >= 32 { u32::MAX as u64 } else { (1u64 << len) - 1 };
    (v & mask) as u32
}

/// The card's 512-byte blocks from its CSD (IDF `sdmmc_decode_csd`): structure 1 (SDHC / SDXC) is
/// (C_SIZE + 1) x 512 KiB; structure 0 (SDSC) is (C_SIZE + 1) x 2^(C_SIZE_MULT + 2) blocks of 2^READ_BL_LEN bytes.
/// None for SDUC (structure 2) or a READ_BL_LEN outside 9..=11.
pub const fn csd_sectors(r: &[u32; 4]) -> Option<u64> {
    match csd_bits(r, 126, 2) {
        1 => Some((csd_bits(r, 48, 22) as u64 + 1) * 1024),
        0 => {
            let bl_len = csd_bits(r, 80, 4);
            if bl_len < 9 || bl_len > 11 {
                return None;
            }
            let blocks = (csd_bits(r, 62, 12) as u64 + 1) << (csd_bits(r, 47, 3) + 2);
            Some(blocks << (bl_len - 9))
        }
        _ => None,
    }
}

/// The address a run of `count` blocks from `lba` starts at: the block number on a high-capacity card, the byte offset on
/// SDSC. `Range` for a run that is empty, longer than `RUN_MAX`, or not wholly inside the card.
pub fn run_arg(card: &Card, lba: u64, count: u32) -> Result<u32, Error> {
    let end = lba.checked_add(count as u64).ok_or(Error::Range)?;
    if count == 0 || count > RUN_MAX || end > card.sectors {
        return Err(Error::Range);
    }
    let unit = if card.high_capacity { 1 } else { BLOCK as u64 };
    // the last block's address has to fit as well: the card counts on from the first
    match (end - 1).checked_mul(unit) {
        Some(last) if last <= u32::MAX as u64 => Ok((lba * unit) as u32),
        _ => Err(Error::Range),
    }
}

/// One run through `bounce`, its data phase done. The card may still be programming what it was sent.
fn run<B: Bus>(
    h: &mut Host<B>,
    card: &Card,
    lba: u64,
    count: u32,
    bounce: &KernelBuf,
    write: bool,
) -> Result<(), Error> {
    let arg = run_arg(card, lba, count)?;
    let index = match (write, count) {
        (false, 1) => READ_SINGLE,
        (false, _) => sdmmc::READ_MULTIPLE,
        (true, 1) => WRITE_SINGLE,
        (true, _) => sdmmc::WRITE_MULTIPLE,
    };
    let d = Data { buf: bounce, off: 0, len: count * BLOCK, block: BLOCK, write };
    let r = h.transact(SLOT, &Cmd::new(index, arg, Resp::Short), Some(&d)).map_err(Error::from);
    let r = r.and_then(|r| r1(r[0]).map(|_| ()));
    // a write of one block that breaks off leaves the card waiting for the rest as well
    if r.is_err() && (write || count > 1) {
        stop(h, card);
    }
    r
}

/// Read `count` blocks from `lba` into the start of `bounce`.
pub fn read_run<B: Bus>(h: &mut Host<B>, card: &Card, lba: u64, count: u32, bounce: &KernelBuf) -> Result<(), Error> {
    run(h, card, lba, count, bounce, false)?;
    // one block has its CRC; the end of a longer run is the card's word that it took the stop
    if count > 1 {
        // The card reads ahead until the stop reaches it. After the last sector that is past its end, which it may report, and
        // which the specification tells hosts to ignore there: every block of the run has come, with its CRC.
        let ignore = if lba + count as u64 == card.sectors { R1_OUT_OF_RANGE } else { 0 };
        settle(h, card, ignore)?;
    }
    Ok(())
}

/// Send the first `count` blocks of `bounce` to `lba`. `bounce` is free again after this, but the blocks are written only
/// once `ready` says so, and until then the card takes no other transfer.
pub fn write_run<B: Bus>(h: &mut Host<B>, card: &Card, lba: u64, count: u32, bounce: &KernelBuf) -> Result<(), Error> {
    run(h, card, lba, count, bounce, true)
}

/// Is the card done with what it was sent? One look, for a caller that has other work meanwhile. Any error it met on the way
/// is `Status`, and it is in its transfer state again after that too.
pub fn ready<B: Bus>(h: &mut Host<B>, card: &Card) -> Result<bool, Error> {
    look(h, card.rca, 0).inspect_err(|_| stop(h, card))
}

/// Wait until the card is `ready`, at most about `sdmmc::BUSY_US`. The error bits in `ignore` are none here.
fn settle<B: Bus>(h: &mut Host<B>, card: &Card, ignore: u32) -> Result<(), Error> {
    let r = wait(h, card.rca, ignore);
    // one that is still busy had its time: not the same wait again
    if !matches!(r, Ok(()) | Err(Error::Host(sdmmc::Error::Busy))) {
        stop(h, card);
    }
    r
}

/// The card's own word (CMD13), and not the controller's busy bit: STATUS shows the DAT0 of the slot that was used last,
/// which is the C6's as soon as its driver ran in between, and it says nothing of how the programming ended. IDF asks the
/// same way (`sdmmc_wait_for_idle`).
fn look<B: Bus>(h: &mut Host<B>, rca: u16, ignore: u32) -> Result<bool, Error> {
    let r = h.transact(SLOT, &Cmd::new(SEND_STATUS, (rca as u32) << 16, Resp::Short), None)?[0];
    let r = r1(r & !ignore)?;
    match (r >> 9) & 0xF {
        R1_STATE_TRAN if r & R1_READY != 0 => {
            h.programmed();
            Ok(true)
        }
        R1_STATE_TRAN | R1_STATE_PRG => Ok(false),
        _ => Err(Error::Status(r)),
    }
}

/// The count of the pauses is the bound, so it holds without a clock too.
fn wait<B: Bus>(h: &mut Host<B>, rca: u16, ignore: u32) -> Result<(), Error> {
    for _ in 0..sdmmc::BUSY_US as u32 / LOOK_PAUSE_US {
        if look(h, rca, ignore)? {
            return Ok(());
        }
        h.bus().delay_us(LOOK_PAUSE_US);
    }
    Err(Error::Host(sdmmc::Error::Busy))
}

/// Get the card out of a run that failed: the controller was reset, but the card still sends, or waits for more. What it
/// answers does not matter, a card that is gone answers nothing: the run failed anyway. The first look after CMD12 also takes
/// the error bits with it that would otherwise be in the next command's response. A controller that had to be reset again on
/// the way ends it: each reset may take 0.6 s, and the serve loop waits here.
fn stop<B: Bus>(h: &mut Host<B>, card: &Card) {
    let r = h.transact(SLOT, &Cmd::new(sdmmc::STOP, 0, Resp::Short), None);
    if matches!(r, Err(sdmmc::Error::Stuck | sdmmc::Error::Dead)) {
        return;
    }
    if !matches!(look(h, card.rca, 0), Err(Error::Host(sdmmc::Error::Stuck | sdmmc::Error::Dead))) {
        let _ = wait(h, card.rca, 0);
    }
}

/// Slot 0's pads on their IO_MUX function (IDF `configure_pin_iomux`: no pull-down, input on, drive 3), the internal
/// pull-ups on CMD and data on top of the board's (v2 SDMMC_SLOT_FLAG_INTERNAL_PULLUP), and the slot's matrix inputs
/// tied: card present, not write protected, no SDIO interrupt. All four data pads from the start, as IDF: in 1-bit
/// mode the controller leaves D3 to its pull-up, which keeps the card out of SPI mode at CMD0. Call after `power_on`
/// (VO4 is these pads' supply).
pub fn route_pins() -> Result<(), crate::gpio::RouteError> {
    use crate::gpio::{self, sig, Drive, Pad, Pull};
    gpio::configure_iomux(PIN_CLK, IOMUX_FUNC, Pad { input: true, pull: Pull::None, drive: Drive::Cap3 })?;
    let io = Pad { input: true, pull: Pull::Up, drive: Drive::Cap3 };
    gpio::configure_iomux(PIN_CMD, IOMUX_FUNC, io)?;
    for pin in PIN_D {
        gpio::configure_iomux(pin, IOMUX_FUNC, io)?;
    }
    gpio::tie_input(sig::SD0_DETECT_N_IN, false)?;
    gpio::tie_input(sig::SD0_WRITE_PRT_IN, false)?;
    gpio::tie_input(sig::SD0_INT_N_IN, true)
}

/// LDO channel 4 (VO4): VDD_IO_5 (GPIO39..48) and the card's VDD (v2 SD_LDO_CHAN, the M.2 card's schematic).
pub mod vo4 {
    const PMU: usize = 0x5011_5000; // DR_REG_PMU_BASE
    /// `PMU.ext_ldo[4]` (`ldo_ll` index_array {0, 3, 1, 4}: unit 3 = channel 4), two words: pmu_ext_ldo, _ana.
    const LDO: usize = PMU + 0x1B8 + 4 * 8;
    const ANA: usize = LDO + 4;
    // pmu_ext_ldo: force_tieh_sel 7, xpd 8, tieh_sel [11:9], tieh 14. pmu_ext_ldo_ana: en_vdet 26, en_cur_lim 27.
    const FORCE_TIEH_SEL: u32 = 1 << 7;
    const XPD: u32 = 1 << 8;
    const TIEH_SEL: u32 = 7 << 9;
    const TIEH: u32 = 1 << 14;
    const EN_VDET: u32 = 1 << 26;
    const EN_CUR_LIM: u32 = 1 << 27;
    /// ESP_LDO_VOLTAGE_STABLE_DELAY_US.
    pub const STABLE_US: u32 = 200;

    /// Whether VO4 already gives the 3.3 V rail (software-owned, bypassed, on), from its raw word.
    pub const fn is_rail(ldo: u32) -> bool {
        ldo & (FORCE_TIEH_SEL | XPD | TIEH_SEL | TIEH) == FORCE_TIEH_SEL | XPD | TIEH
    }

    /// The raw pmu_ext_ldo word of VO4.
    pub fn word() -> u32 {
        // SAFETY: a PMU ext_ldo register, a read without side effects.
        unsafe { crate::mmio::read32(LDO) }
    }

    /// VO4 at 3300 mV as `sd_pwr_ctrl_new_on_chip_ldo` gets it (`esp_ldo_acquire_channel`: 3300 is the rail itself,
    /// so the LDO is bypassed): current limit on, tieh (the 3.3 V rail), owner software, ripple suppression, enable,
    /// current limit off, then the stable delay. Nothing when it is that already. Returns whether it switched it.
    ///
    /// # Safety
    /// Core 0, once per boot before slot 0's pads are used: VO4 also feeds the pads of GPIO39..48.
    pub unsafe fn on(delay_us: &mut dyn FnMut(u32)) -> bool {
        unsafe {
            use crate::mmio::modify32;
            if is_rail(word()) {
                return false;
            }
            modify32(ANA, 0, EN_CUR_LIM);
            modify32(LDO, 0, TIEH);
            modify32(LDO, TIEH_SEL, FORCE_TIEH_SEL);
            modify32(ANA, 0, EN_VDET);
            modify32(LDO, 0, XPD);
            modify32(ANA, EN_CUR_LIM, 0);
            delay_us(STABLE_US);
            true
        }
    }
}

#[cfg(test)]
mod tests;
