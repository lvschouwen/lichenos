//! The kernel's SPI flash driver (#665): register-level user transactions on SPI1, the MSPI's register port to the
//! flash (SPI0 is the cache port, which the kernel never uses: it maps no flash, #662). Read, 4 KB sector erase and
//! page program, plain 1-1-1 commands with 24-bit addresses (03, 05, 06, 20, 02, 9F), every wait bounded by SYSTIMER
//! time. It never writes the status register and never touches the eFuse controller.
//!
//! Registers from the v1.0 headers (soc/esp32p4/register/hw_ver1/soc/spi1_mem_c_reg.h, reg_base.h); the transaction
//! is IDF's `spi_flash_hal_common_command` (esp_hal_mspi/spi_flash_hal_common.inc, the path IDF itself uses for the
//! 4-byte-address erase and program): command, address and data phases in USER/USER1/USER2, data in W0..W15 (64 B),
//! start with CMD.usr (plus CMD.flash_pe for erase and program), done when CMD reads 0.
//!
//! Each transaction saves CTRL, CLOCK, USER, USER1, USER2 and CACHE_FCTRL, sets single-line phases and a slow SPI
//! clock (at most `MAX_SPI_MHZ`, computed from the flash core clock it reads, so neither the ROM's DIO setup nor the
//! kernel's clock switch matters), and restores them afterwards.
//!
//! Writes outside bootstate A/B (0x9000..0xB000), the writable places of the sysdata sector map
//! (`lichen_kcore::sysdata`, #757) and the one kernel slot armed for the updater (#640, `arm_slot`) stop at an assert
//! (release builds too) in the innermost functions that issue 0x20 and 0x02. The rest of sysdata and the whole crash
//! partition stay refused. A kernel slot is writable only while armed, and only the slot the stage did not boot
//! (`set_booted`, once, from the validated BootInfo): a load-ram kernel, which no slot booted, can never arm one.
//!
//! Everything that runs during an operation lives in `.text.ram.flash` (L2MEM, never flash or PSRAM): the
//! transaction, the waits and the guards are `#[inline(never)]` there, and the register accessors are inlined.
use crate::mmio::{read32, write32};
use crate::psram::systimer;
use boot_core::bootstate_write::FlashWrite;
use boot_core::flash::{FlashError, FlashRead};
use boot_core::layout::{self, Part};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use lichen_kcore::sysdata;

/// DR_REG_FLASH_SPI1_BASE: DR_REG_HPPERIPH0_BASE 0x5000_0000 + 0x8D000.
const SPI1: usize = 0x5008_D000;
const CMD: usize = SPI1;
const ADDR: usize = SPI1 + 0x04;
const CTRL: usize = SPI1 + 0x08;
const CLOCK: usize = SPI1 + 0x14;
const USER: usize = SPI1 + 0x18;
const USER1: usize = SPI1 + 0x1C;
const USER2: usize = SPI1 + 0x20;
const MOSI_DLEN: usize = SPI1 + 0x24;
const MISO_DLEN: usize = SPI1 + 0x28;
const MISC: usize = SPI1 + 0x34;
const CACHE_FCTRL: usize = SPI1 + 0x3C;
const W0: usize = SPI1 + 0x58;
const SUS_CTRL: usize = SPI1 + 0x9C;

const CMD_PE: u32 = 1 << 17;
const CMD_USR: u32 = 1 << 18;
const USER_MOSI: u32 = 1 << 27;
const USER_MISO: u32 = 1 << 28;
const USER_ADDR: u32 = 1 << 30;
const USER_COMMAND: u32 = 1 << 31;
const USER1_ADDR_BITLEN_S: u32 = 26;
const USER2_COMMAND_BITLEN_S: u32 = 28;
/// CTRL bits that make a phase dual, quad or octal, or add CRC: fdout_oct 4, fdin_oct 5, faddr_oct 6, fcmd_quad 8,
/// fcmd_oct 9, fcs_crc_en 10, tx_crc_en 11, fastrd_mode 13, fread_dual 14, fread_quad 20, fread_dio 23, fread_qio 24.
const CTRL_MULTI: u32 = (1 << 4)
    | (1 << 5)
    | (1 << 6)
    | (1 << 8)
    | (1 << 9)
    | (1 << 10)
    | (1 << 11)
    | (1 << 13)
    | (1 << 14)
    | (1 << 20)
    | (1 << 23)
    | (1 << 24);
/// CACHE_FCTRL: cache_usr_addr_4byte 1, fdin/fdout/faddr dual 3..5, quad 6..8 ("the same as fread_dio/qio").
const FCTRL_MULTI: u32 = (1 << 1) | (0x3F << 3);
const MISC_CS0_DIS: u32 = 1 << 0;
const CLK_EQU_SYSCLK: u32 = 1 << 31;

/// HP_SYS_CLKRST PERI_CLK_CTRL00 (DR_REG_HP_SYS_CLKRST_BASE 0x500E_6000 + 0x30): flash_clk_src_sel [1:0]
/// (0 XTAL, 1 SPLL 480 MHz, 2 CPLL 400 MHz), flash_core_clk_div_num [11:4].
const PERI_CLK_CTRL00: usize = 0x500E_6030;

const OP_PP: u8 = 0x02;
const OP_READ: u8 = 0x03;
const OP_RDSR: u8 = 0x05;
const OP_WREN: u8 = 0x06;
const OP_SE: u8 = 0x20;
const OP_RDID: u8 = 0x9F;
const SR_WIP: u8 = 1 << 0;
const SR_WEL: u8 = 1 << 1;
/// BP0..BP2: any block protection set means this driver does not write (it never writes the status register).
const SR_BP: u8 = 0x1C;

/// The SPI1 clock ceiling: slow enough for a plain 0x03 read on any part, no input timing to tune.
pub const MAX_SPI_MHZ: u32 = 20;
pub const SECTOR: u32 = 0x1000;
pub const PAGE: u32 = 256;
/// W0..W15.
pub const BUF: usize = 64;

/// Datasheet maxima with margin (sector erase 400 ms, page program 3 ms on the common 16 MB parts).
const XFER_US: u64 = 10_000;
const IDLE_US: u64 = 20_000;
const PROGRAM_US: u64 = 20_000;
const ERASE_US: u64 = 2_000_000;

// The guard's ranges are the #734 layout's; a layout change must not widen what this driver may write.
const _: () = assert!(layout::BOOTSTATE.offset == 0x9000 && layout::BOOTSTATE.size == 0x2000);
const _: () = assert!(layout::SYSDATA.offset == 0xC1_0000 && layout::CRASH.offset == 0xC5_0000);
// The sector map covers the whole partition, no more.
const _: () = assert!(layout::SYSDATA.size == sysdata::SECTORS * sysdata::SECTOR);

/// Why the last operation failed (`SpiFlash::last`); the boot-core trait only carries `FlashError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fail {
    /// Outside the writable ranges, or a read past the flash.
    Refused,
    /// SPI1 was busy before the transaction, or CS0 is disabled.
    Busy,
    /// A transaction or the flash's busy bit outlasted its bound.
    Timeout,
    /// SYSTIMER did not answer: no time base for the bounds.
    NoClock,
    /// WREN did not set WEL.
    NoWel,
    /// Block protection bits are set in the status register.
    Protected,
}

fn inside(p: Part, offset: u32, end: u32) -> bool {
    offset >= p.offset && end <= p.offset + p.size
}

/// No slot: nothing booted from one (yet), or nothing armed.
const NO_SLOT: u8 = 0xFF;
/// The kernel slot the stage booted (`set_booted`), `NO_SLOT` under load-ram.
static BOOTED: AtomicU8 = AtomicU8::new(NO_SLOT);
/// The kernel slot the updater may write now (`arm_slot`), `NO_SLOT` when none.
static ARMED: AtomicU8 = AtomicU8::new(NO_SLOT);

/// The slot the stage booted, from the validated BootInfo: set once, at boot, before anything may arm a slot.
pub fn set_booted(slot: u8) {
    if slot <= 1 {
        let _ = BOOTED.compare_exchange(NO_SLOT, slot, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// May `slot` be armed while `booted` runs? Only the other one of the two, and only when a slot booted.
pub const fn may_arm(slot: u8, booted: u8) -> bool {
    slot <= 1 && booted <= 1 && slot != booted
}

/// Let the updater (#640) erase and program kernel slot `slot` until `disarm_slot`: never the booted slot, never
/// without a booted slot (load-ram).
pub fn arm_slot(slot: u8) -> Result<(), Fail> {
    if !may_arm(slot, BOOTED.load(Ordering::Acquire)) {
        return Err(Fail::Refused);
    }
    ARMED.store(slot, Ordering::Release);
    Ok(())
}

/// No kernel slot is writable any more.
pub fn disarm_slot() {
    ARMED.store(NO_SLOT, Ordering::Release);
}

/// The armed kernel slot's partition, checked against the booted slot again at every write.
#[inline(always)]
fn armed_slot() -> Option<Part> {
    let (a, b) = (ARMED.load(Ordering::Acquire), BOOTED.load(Ordering::Acquire));
    if may_arm(a, b) {
        Some(layout::KERNEL_SLOTS[a as usize])
    } else {
        None
    }
}

/// May `[offset, offset + len)` be erased or programmed? Bootstate A/B, one writable place of the sysdata map, or the
/// armed kernel slot.
#[inline(never)]
#[unsafe(link_section = ".text.ram.flash")]
pub fn write_allowed(offset: u32, len: u32) -> bool {
    allowed_with(offset, len, armed_slot())
}

#[inline(always)]
fn allowed_with(offset: u32, len: u32, slot: Option<Part>) -> bool {
    let Some(end) = offset.checked_add(len) else { return false };
    len > 0
        && (inside(layout::BOOTSTATE, offset, end)
            || (inside(layout::SYSDATA, offset, end) && sysdata::write_allowed(offset - layout::SYSDATA.offset, len))
            || slot.is_some_and(|p| inside(p, offset, end)))
}

/// A sector erase at `offset`: aligned and writable.
pub fn erase_allowed(offset: u32) -> bool {
    offset.is_multiple_of(SECTOR) && write_allowed(offset, SECTOR)
}

/// One page program: 1..=64 bytes inside one 256-byte page, writable.
pub fn program_allowed(offset: u32, len: u32) -> bool {
    (1..=BUF as u32).contains(&len) && (offset % PAGE) + len <= PAGE && write_allowed(offset, len)
}

/// The next program chunk at `offset` with `left` bytes to go: at most 64 and never across a page boundary.
pub fn program_chunk(offset: u32, left: usize) -> usize {
    left.min(BUF).min((PAGE - offset % PAGE) as usize)
}

/// Reads stay inside the 16 MB flash.
pub fn read_allowed(offset: u32, len: usize) -> bool {
    u32::try_from(len).ok().and_then(|l| offset.checked_add(l)).is_some_and(|end| end <= layout::FLASH_SIZE)
}

/// The flash core clock in MHz from PERI_CLK_CTRL00 (IDF `spimem_flash_ll_get_source_freq_mhz`). XTAL is 40 MHz on
/// this board; an unknown selector counts as the fastest source, so the divider errs slow.
pub fn core_clock_mhz(ctrl00: u32) -> u32 {
    let src = match ctrl00 & 3 {
        0 => 40,
        2 => 400,
        _ => 480,
    };
    src / (((ctrl00 >> 4) & 0xFF) + 1)
}

/// The SPI1 CLOCK value for at most `MAX_SPI_MHZ` from `core_mhz` (IDF `spimem_flash_ll_calculate_clock_reg`).
pub fn clock_reg(core_mhz: u32) -> u32 {
    let div = core_mhz.div_ceil(MAX_SPI_MHZ).clamp(1, 256);
    if div == 1 {
        CLK_EQU_SYSCLK
    } else {
        let n = div - 1;
        n | (((n / 2) & 0xFF) << 8) | ((n & 0xFF) << 16)
    }
}

/// SYSTIMER ticks (16 MHz, XTAL), inlined so the waits stay in this module's RAM text.
#[inline(always)]
fn ticks() -> Option<u64> {
    // SAFETY: SYSTIMER unit 0: the clock gate, the update strobe and reads of the latched value (as systimer.rs).
    unsafe {
        write32(systimer::CONF, read32(systimer::CONF) | 1 << 31);
        write32(systimer::OP, read32(systimer::OP) | 1 << 30);
        let mut n = 0u32;
        while read32(systimer::OP) & (1 << 29) == 0 {
            n += 1;
            if n > 100_000 {
                return None;
            }
        }
        Some((((read32(systimer::HI) & 0xF_FFFF) as u64) << 32) | read32(systimer::LO) as u64)
    }
}

/// Spin until SPI1's CMD reads 0 (the transaction is over), at most `us`.
#[inline(never)]
#[unsafe(link_section = ".text.ram.flash")]
fn wait_cmd_done(us: u64) -> Result<(), Fail> {
    let t0 = ticks().ok_or(Fail::NoClock)?;
    loop {
        // SAFETY: SPI1 CMD, a read without side effects.
        if unsafe { read32(CMD) } == 0 {
            return Ok(());
        }
        let now = ticks().ok_or(Fail::NoClock)?;
        if now.saturating_sub(t0) > us * systimer::TICKS_PER_US {
            return Err(Fail::Timeout);
        }
    }
}

/// One user transaction: `op`, an optional 24-bit address, then `mosi` out or `miso` in (at most 64 bytes, not both).
#[inline(never)]
#[unsafe(link_section = ".text.ram.flash")]
fn xfer(op: u8, addr: Option<u32>, mosi: &[u8], miso: &mut [u8], pe: bool, us: u64) -> Result<(), Fail> {
    if mosi.len() > BUF || miso.len() > BUF {
        return Err(Fail::Refused);
    }
    // SAFETY: SPI1 registers only. The kernel owns SPI1 (`SpiFlash::take`, core 0); SPI0 and the cache never reach
    // the flash because nothing is mapped. Every register this changes is restored before returning.
    unsafe {
        if read32(CMD) != 0 || read32(MISC) & MISC_CS0_DIS != 0 {
            return Err(Fail::Busy);
        }
        let saved = [read32(CTRL), read32(CLOCK), read32(USER), read32(USER1), read32(USER2), read32(CACHE_FCTRL)];
        write32(CTRL, saved[0] & !CTRL_MULTI);
        write32(CACHE_FCTRL, saved[5] & !FCTRL_MULTI);
        write32(CLOCK, clock_reg(core_clock_mhz(read32(PERI_CLK_CTRL00))));
        let mut user = USER_COMMAND;
        let mut user1 = 0;
        if let Some(a) = addr {
            user |= USER_ADDR;
            user1 = 23 << USER1_ADDR_BITLEN_S;
            write32(ADDR, a & 0xFF_FFFF);
        }
        if !mosi.is_empty() {
            user |= USER_MOSI;
            write32(MOSI_DLEN, mosi.len() as u32 * 8 - 1);
            let mut words = [0u32; BUF / 4];
            for (k, &b) in mosi.iter().enumerate() {
                if let Some(w) = words.get_mut(k / 4) {
                    *w |= (b as u32) << (8 * (k % 4));
                }
            }
            for (i, w) in words.iter().enumerate().take(mosi.len().div_ceil(4)) {
                write32(W0 + 4 * i, *w);
            }
        }
        if !miso.is_empty() {
            user |= USER_MISO;
            write32(MISO_DLEN, miso.len() as u32 * 8 - 1);
        }
        write32(USER, user);
        write32(USER1, user1);
        write32(USER2, (7 << USER2_COMMAND_BITLEN_S) | op as u32);
        #[cfg(target_arch = "riscv32")]
        core::arch::asm!("fence iorw, iorw", options(nostack));
        write32(CMD, CMD_USR | if pe { CMD_PE } else { 0 });
        let done = wait_cmd_done(us);
        if done.is_ok() {
            for (k, b) in miso.iter_mut().enumerate() {
                *b = (read32(W0 + 4 * (k / 4)) >> (8 * (k % 4))) as u8;
            }
        }
        // A timed-out transaction is left running: restoring under it is no worse than leaving our setup behind.
        write32(CTRL, saved[0]);
        write32(CLOCK, saved[1]);
        write32(USER, saved[2]);
        write32(USER1, saved[3]);
        write32(USER2, saved[4]);
        write32(CACHE_FCTRL, saved[5]);
        done
    }
}

#[inline(never)]
#[unsafe(link_section = ".text.ram.flash")]
fn read_status() -> Result<u8, Fail> {
    let mut sr = [0u8; 1];
    xfer(OP_RDSR, None, &[], &mut sr, false, XFER_US)?;
    Ok(sr[0])
}

/// Poll the status register until the flash is not busy, at most `us`; returns the last status.
#[inline(never)]
#[unsafe(link_section = ".text.ram.flash")]
fn wait_idle(us: u64) -> Result<u8, Fail> {
    let t0 = ticks().ok_or(Fail::NoClock)?;
    loop {
        let sr = read_status()?;
        if sr & SR_WIP == 0 {
            return Ok(sr);
        }
        if ticks().ok_or(Fail::NoClock)?.saturating_sub(t0) > us * systimer::TICKS_PER_US {
            return Err(Fail::Timeout);
        }
    }
}

/// Idle, unprotected, then WREN with WEL read back.
#[inline(never)]
#[unsafe(link_section = ".text.ram.flash")]
fn write_enable() -> Result<(), Fail> {
    if wait_idle(IDLE_US)? & SR_BP != 0 {
        return Err(Fail::Protected);
    }
    xfer(OP_WREN, None, &[], &mut [], false, XFER_US)?;
    if read_status()? & SR_WEL == 0 {
        return Err(Fail::NoWel);
    }
    Ok(())
}

/// The only place 0x20 is issued: the range guard comes first.
#[inline(never)]
#[unsafe(link_section = ".text.ram.flash")]
fn erase_raw(offset: u32) -> Result<(), Fail> {
    let ok = erase_allowed(offset);
    // Kept in release builds (review-665 L1): a write outside the range is a kernel bug, never a recoverable error.
    assert!(ok, "flash erase outside the writable ranges");
    write_enable()?;
    xfer(OP_SE, Some(offset), &[], &mut [], true, ERASE_US)?;
    wait_idle(ERASE_US).map(|_| ())
}

/// The only place 0x02 is issued: the range guard comes first.
#[inline(never)]
#[unsafe(link_section = ".text.ram.flash")]
fn program_raw(offset: u32, data: &[u8]) -> Result<(), Fail> {
    let ok = program_allowed(offset, data.len() as u32);
    // Kept in release builds (review-665 L1): a write outside the range is a kernel bug, never a recoverable error.
    assert!(ok, "flash program outside the writable ranges or a page");
    write_enable()?;
    xfer(OP_PP, Some(offset), data, &mut [], true, PROGRAM_US)?;
    wait_idle(PROGRAM_US).map(|_| ())
}

static TAKEN: AtomicBool = AtomicBool::new(false);

/// The SPI1 registers that decide how a transaction looks, for the bench row.
#[derive(Debug, Clone, Copy)]
pub struct Regs {
    pub clk_ctrl00: u32,
    pub clock: u32,
    pub ctrl: u32,
    pub user: u32,
    pub misc: u32,
    pub sus_ctrl: u32,
}

/// The one handle to the flash (core 0). `last` names the cause of the last `FlashError`.
pub struct SpiFlash {
    pub last: Option<Fail>,
}

impl SpiFlash {
    /// `None` while another handle exists.
    pub fn take() -> Option<SpiFlash> {
        if TAKEN.swap(true, Ordering::Acquire) {
            return None;
        }
        Some(SpiFlash { last: None })
    }

    fn note<T>(&mut self, r: Result<T, Fail>) -> Result<T, FlashError> {
        r.map_err(|e| {
            self.last = Some(e);
            FlashError
        })
    }

    /// JEDEC id: manufacturer << 16 | type << 8 | capacity (0x18 = 16 MB).
    pub fn jedec_id(&mut self) -> Result<u32, FlashError> {
        let mut id = [0u8; 3];
        let r = xfer(OP_RDID, None, &[], &mut id, false, XFER_US);
        self.note(r).map(|_| (id[0] as u32) << 16 | (id[1] as u32) << 8 | id[2] as u32)
    }

    pub fn status(&mut self) -> Result<u8, FlashError> {
        let r = read_status();
        self.note(r)
    }

    pub fn regs(&self) -> Regs {
        // SAFETY: reads of clock and SPI1 configuration registers, no side effects.
        unsafe {
            Regs {
                clk_ctrl00: read32(PERI_CLK_CTRL00),
                clock: read32(CLOCK),
                ctrl: read32(CTRL),
                user: read32(USER),
                misc: read32(MISC),
                sus_ctrl: read32(SUS_CTRL),
            }
        }
    }
}

impl Drop for SpiFlash {
    fn drop(&mut self) {
        TAKEN.store(false, Ordering::Release);
    }
}

impl FlashRead for SpiFlash {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        if !read_allowed(offset, buf.len()) {
            self.last = Some(Fail::Refused);
            return Err(FlashError);
        }
        let mut at = offset;
        for chunk in buf.chunks_mut(BUF) {
            let r = xfer(OP_READ, Some(at), &[], chunk, false, XFER_US);
            self.note(r)?;
            at += chunk.len() as u32;
        }
        Ok(())
    }
}

impl FlashWrite for SpiFlash {
    fn erase_sector(&mut self, offset: u32) -> Result<(), FlashError> {
        let r = erase_raw(offset);
        self.note(r)
    }

    fn program(&mut self, offset: u32, data: &[u8]) -> Result<(), FlashError> {
        let mut at = offset;
        let mut rest = data;
        while !rest.is_empty() {
            let Some((now, later)) = rest.split_at_checked(program_chunk(at, rest.len())) else {
                // never: program_chunk is at most rest.len(); not Ok with bytes unwritten (review-665 L2)
                self.last = Some(Fail::Refused);
                return Err(FlashError);
            };
            let r = program_raw(at, now);
            self.note(r)?;
            at += now.len() as u32;
            rest = later;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// review-665 L1: the guard holds in release builds too; it stops before any register access.
    #[test]
    #[should_panic(expected = "flash erase outside the writable ranges")]
    fn an_erase_outside_the_range_stops() {
        let _ = erase_raw(0x8000);
    }

    #[test]
    #[should_panic(expected = "flash program outside the writable ranges or a page")]
    fn a_program_outside_the_range_stops() {
        let _ = program_raw(0xB000, &[0]);
    }

    #[test]
    fn only_bootstate_and_the_writable_sysdata_places_are_writable() {
        assert!(write_allowed(0x9000, 0x2000));
        assert!(write_allowed(0xA000, 0x1000));
        assert!(write_allowed(0xAFFF, 1));
        // #757: the install record (sectors 0-1) and the settings log (2-3) of sysdata
        assert!(write_allowed(0xC1_0000, 0x2000) && write_allowed(0xC1_2000, 0x2000) && write_allowed(0xC1_3FFF, 1));
        assert!(erase_allowed(0xC1_2000) && program_allowed(0xC1_3F00, 64));
        // #863: the Wi-Fi key (sectors 6-7) and the sealed networks (8-9)
        assert!(write_allowed(0xC1_6000, 0x2000) && write_allowed(0xC1_8000, 0x2000) && write_allowed(0xC1_9FFF, 1));
        // #772: the app secrets, their key and the pins (sectors 12-17)
        assert!(
            write_allowed(0xC1_C000, 0x2000) && write_allowed(0xC1_E000, 0x2000) && write_allowed(0xC2_0000, 0x2000)
        );
        for (o, l) in [
            (0x8FFF, 1),         // the partition table's last byte
            (0x8000, 0x1000),    // the partition table
            (0xB000, 1),         // reserved-boot
            (0xAFFF, 2),         // runs past B
            (0x9000, 0),         // empty
            (0x0, 0x1000),       // the boot area
            (0x2000, 0x6000),    // the stage
            (0x1_0000, 0x100),   // kernel_a
            (0x1_1000, 0x1000),  // v2 phy_init
            (0xC1_4000, 0x1000), // sysdata's crash log place: closed
            (0xC1_A000, 0x1000), // sysdata's free sectors
            (0xC2_2000, 0x1000), // and past the secret places
            (0xC1_5000, 0x2000), // from the crash log into the Wi-Fi key place
            (0xC4_F000, 0x1000), // sysdata's last sector
            (0xC1_1000, 0x2000), // across the install record and the settings
            (0xC0_F000, 0x2000), // from kernel_b into sysdata
            (0xC5_0000, 0x1000), // crash: closed
            (0xC5_0000, 1),      // crash
            (u32::MAX, 2),       // wraps
            (0xA000, u32::MAX),  // wraps
        ] {
            assert!(!write_allowed(o, l), "{o:#x}+{l:#x}");
        }
    }

    /// #640: a kernel slot only while armed, only the slot that did not boot, and nothing outside it.
    #[test]
    fn only_the_armed_slot_that_did_not_boot_is_writable() {
        for (slot, booted) in [(0u8, 1u8), (1, 0)] {
            assert!(may_arm(slot, booted));
            let p = layout::KERNEL_SLOTS[slot as usize];
            let on = |o: u32, l: u32| allowed_with(o, l, Some(p));
            assert!(on(p.offset, 0x1000) && on(p.offset + p.size - 1, 1) && on(p.offset, p.size));
            assert!(!on(p.offset - 1, 2) && !on(p.offset + p.size - 1, 2));
            // arming adds nothing outside the slot (kernel_b's next byte is sysdata's writable install record)
            for o in [p.offset - 1, p.offset + p.size] {
                assert_eq!(on(o, 1), allowed_with(o, 1, None), "{o:#x}");
            }
            let other = layout::KERNEL_SLOTS[booted as usize];
            assert!(!on(other.offset, 0x1000) && !on(other.offset + other.size - 1, 1));
            assert!(on(0x9000, 0x1000), "bootstate stays writable");
            assert!(!on(0x8000, 0x1000) && !on(0xC5_0000, 1) && !on(layout::C6REC.offset, 1));
            assert!(!allowed_with(p.offset, 0x1000, None));
        }
        // the booted slot, no booted slot (load-ram), no such slot
        for (slot, booted) in [(0u8, 0u8), (1, 1), (0, NO_SLOT), (1, NO_SLOT), (2, 0), (NO_SLOT, 0)] {
            assert!(!may_arm(slot, booted), "{slot} {booted}");
        }
        // nothing armed in this test binary: the global guard refuses both slots
        for p in layout::KERNEL_SLOTS {
            assert!(!write_allowed(p.offset, 0x1000) && !erase_allowed(p.offset));
        }
    }

    /// #886: the boot area holds the stage and its release keys. No armed slot opens a byte of it, so neither an update
    /// nor anything else that goes through this driver can bring a key.
    #[test]
    fn the_stage_and_its_keys_are_never_writable() {
        const { assert!(layout::STAGE_OFFSET == 0x2000 && layout::STAGE_OFFSET + layout::STAGE_SIZE == 0x8000) };
        for slot in [None, Some(layout::KERNEL_A), Some(layout::KERNEL_B)] {
            for o in 0..layout::BOOTSTATE.offset {
                assert!(!allowed_with(o, 1, slot), "{o:#x}");
            }
            // a range that starts below, inside or ends past it
            for (o, l) in [(0, 0x9000), (0x1000, 0x1000), (0x2020, 80), (0x7000, 0x3000), (0, layout::FLASH_SIZE)] {
                assert!(!allowed_with(o, l, slot), "{o:#x}+{l:#x}");
            }
        }
    }

    #[test]
    fn erase_and_program_shapes() {
        assert!(erase_allowed(0x9000) && erase_allowed(0xA000));
        assert!(!erase_allowed(0x9800) && !erase_allowed(0xB000) && !erase_allowed(0x8000));
        assert!(program_allowed(0x9000, 64) && program_allowed(0x90C0, 64) && program_allowed(0xAFFF, 1));
        assert!(!program_allowed(0x9000, 65), "more than W0..W15");
        assert!(!program_allowed(0x90F0, 32), "crosses a page");
        assert!(!program_allowed(0x9000, 0));
        assert!(!program_allowed(0xB000, 4));
    }

    #[test]
    fn chunks_stop_at_64_bytes_and_page_ends() {
        assert_eq!(program_chunk(0x9000, 72), 64);
        assert_eq!(program_chunk(0x9040, 8), 8);
        assert_eq!(program_chunk(0x90F8, 40), 8);
        assert_eq!(program_chunk(0x9000, 0), 0);
        // a split of a 300-byte write covers it exactly, every chunk program_allowed
        let (mut at, mut left) = (0x9010u32, 300usize);
        while left > 0 {
            let n = program_chunk(at, left);
            assert!(program_allowed(at, n as u32), "{at:#x}+{n}");
            at += n as u32;
            left -= n;
        }
        assert_eq!(at, 0x9010 + 300);
    }

    #[test]
    fn reads_stay_in_the_flash() {
        assert!(read_allowed(0, 16) && read_allowed(0xFF_FFF0, 16));
        assert!(!read_allowed(0xFF_FFF0, 17) && !read_allowed(u32::MAX, 1));
    }

    #[test]
    fn spi_clock_is_at_most_20_mhz() {
        assert_eq!(core_clock_mhz(0), 40); // XTAL, div 1
        assert_eq!(core_clock_mhz(1 | (5 << 4)), 80); // SPLL / 6
        assert_eq!(core_clock_mhz(2 | (4 << 4)), 80); // CPLL / 5
        assert_eq!(core_clock_mhz(3), 480); // unknown: assume the fastest
                                            // IDF's formula: N = div - 1, H = N / 2, L = N
        assert_eq!(clock_reg(40), 1 | (1 << 16));
        assert_eq!(clock_reg(80), 3 | (1 << 8) | (3 << 16));
        assert_eq!(clock_reg(20), CLK_EQU_SYSCLK);
        assert_eq!(clock_reg(10), CLK_EQU_SYSCLK);
        for mhz in [1u32, 20, 21, 40, 80, 120, 400, 480, 5000] {
            let r = clock_reg(mhz);
            let div = if r & CLK_EQU_SYSCLK != 0 { 1 } else { ((r >> 16) & 0xFF) + 1 };
            assert!(mhz / div <= MAX_SPI_MHZ || div == 256, "{mhz} MHz / {div}");
        }
    }
}
