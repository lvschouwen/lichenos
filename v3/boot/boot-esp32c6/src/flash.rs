//! The C6's SPI flash from the stage: single-line commands on SPI1 (RDID, RDSR, the one quad-enable write), the ROM's
//! read, and the ROM's QIO switch. The quad-enable decision is boot_core::c6flash (host-tested); this file only moves
//! bytes. IDF references: bootloader_flash.c `bootloader_flash_execute_command_common`, flash_qio_mode.c
//! `enable_qio_mode`, bootloader_flash_config_esp32c6.c. Registers: soc/esp32c6/register/soc/spi_mem_reg.h
//! (SPI1 = DR_REG_SPI1_BASE 0x6000_3000; the C6 TRM chapter "SPI Memory Controller").
use crate::hw::{rd, wr};
use boot_core::c6flash::{QeMethod, OP_RDSR, OP_RDSR2, OP_RDSR3, OP_WREN, OP_WRSR, SR_WIP};
use boot_core::flash::{FlashError, FlashRead};

const SPI1: usize = 0x6000_3000;
const CMD: usize = SPI1;
const CTRL: usize = SPI1 + 0x08;
const USER: usize = SPI1 + 0x18;
const USER1: usize = SPI1 + 0x1C;
const USER2: usize = SPI1 + 0x20;
const MOSI_DLEN: usize = SPI1 + 0x24;
const MISO_DLEN: usize = SPI1 + 0x28;
const W0: usize = SPI1 + 0x58;
const CMD_USR: u32 = 1 << 18;
const CTRL_WP: u32 = 1 << 21; // SPI_MEM_WP_REG: WP# high while idle (IDF sets it for every command)
const USER_MOSI: u32 = 1 << 27;
const USER_MISO: u32 = 1 << 28;
const USER_DUMMY: u32 = 1 << 29;
const USER_ADDR: u32 = 1 << 30;
const USER_COMMAND: u32 = 1 << 31;

// ---- ROM (esp32c6.rom.ld) ----
const ROM_SPIFLASH_WAIT_IDLE: usize = 0x4000_0110;
const ROM_SPIFLASH_READ: usize = 0x4000_0150;
const ROM_SPIFLASH_CONFIG_PARAM: usize = 0x4000_0160;
const ROM_SPIFLASH_SELECT_QIO_PINS: usize = 0x4000_0168;
const ROM_SPIFLASH_CONFIG_CLK: usize = 0x4000_0178;
const ROM_SPIFLASH_CONFIG_READMODE: usize = 0x4000_017C;
const ROM_SPI_DUMMY_LEN_FIX: usize = 0x4000_01D0; // esp_rom_spiflash_fix_dummylen
/// `rom_spiflash_legacy_data` (a pointer in the ROM's data): esp_rom_spiflash_legacy_data_t, the ROM's chip struct
/// (esp_rom_spiflash_chip_t: six u32, 24 bytes) then dummy_len_plus[3].
const ROM_LEGACY_DATA_PTR: usize = 0x4087_FFEC;
/// esp_rom_spiflash_read_mode_t
pub const MODE_QIO: u32 = 0;
pub const MODE_DIO: u32 = 2;
/// The badge's C6 module carries 8 MB (c6/sdkconfig.defaults CONFIG_ESPTOOLPY_FLASHSIZE_8MB, boot_core c6img).
const FLASH_SIZE: u32 = 8 * 1024 * 1024;

fn legacy_data() -> usize {
    // SAFETY: the ROM's own pointer word in its reserved data (boot_core::c6::ROM_RESERVED), a read.
    unsafe { rd(ROM_LEGACY_DATA_PTR) as usize }
}

/// The extra dummy cycles the ROM adds on SPI1 reads at this clock (after `fix_dummylen`).
fn dummy_plus() -> u32 {
    // SAFETY: dummy_len_plus[1] sits 24 + 1 bytes into the ROM's legacy data (after the 24-byte chip struct), a read.
    unsafe { core::ptr::read_volatile((legacy_data() + 24 + 1) as *const u8) as u32 }
}

/// One single-line command: 8-bit opcode, then `mosi_bits` of `mosi` (LSB first byte first), then `miso_bits` read
/// back. No address phase. Returns None when SPI1 is busy before or the command does not finish; every register the
/// command changed is restored once it finished (the ROM's own reads use SPI1 afterwards).
pub fn command(op: u8, mosi_bits: u32, mosi: u32, miso_bits: u32) -> Option<u32> {
    // SAFETY: SPI1 registers only, while nothing else uses SPI1 (the stage is the only code running and no ROM read is
    // in progress); after a timeout nothing is touched (the transaction may still run) and the caller gets None.
    unsafe {
        if rd(CMD) != 0 {
            return None;
        }
        let regs = [CTRL, USER, USER1, USER2, MOSI_DLEN, MISO_DLEN];
        let saved = regs.map(|r| rd(r));
        let dummy = if miso_bits > 0 { dummy_plus() } else { 0 };
        wr(CTRL, CTRL_WP); // single line, no fast-read mode bits (IDF: ctrl = 0, then WP)
        let mut user = saved[1] & !(USER_ADDR | USER_DUMMY | USER_MOSI | USER_MISO) | USER_COMMAND;
        if mosi_bits > 0 {
            user |= USER_MOSI;
        }
        if miso_bits > 0 {
            user |= USER_MISO;
        }
        if dummy > 0 {
            user |= USER_DUMMY;
            wr(USER1, (saved[2] & !0x3F) | (dummy - 1));
        }
        wr(USER, user);
        wr(USER2, (7 << 28) | op as u32);
        wr(MOSI_DLEN, mosi_bits.saturating_sub(1));
        wr(MISO_DLEN, miso_bits.saturating_sub(1));
        wr(W0, mosi);
        core::arch::asm!("fence iorw, iorw", options(nostack));
        wr(CMD, CMD_USR);
        let mut spins = 0u32;
        while rd(CMD) != 0 {
            spins += 1;
            if spins >= 400_000 {
                return None;
            }
        }
        let w = rd(W0);
        for (r, v) in regs.iter().zip(saved) {
            wr(*r, v);
        }
        Some(if miso_bits >= 32 { w } else { w & ((1 << miso_bits) - 1) })
    }
}

/// RDID: manufacturer << 16 | type << 8 | capacity (the wire order is manufacturer first).
pub fn jedec_id() -> Option<u32> {
    let w = command(boot_core::c6flash::OP_RDID, 0, 0, 24)?;
    Some((w & 0xFF) << 16 | (w & 0xFF00) | (w >> 16) & 0xFF)
}

/// SR1 | SR2 << 8 | SR3 << 16. Reading 35h/15h is harmless on a part without them (it returns junk, never writes).
pub fn status() -> Option<u32> {
    Some(command(OP_RDSR, 0, 0, 8)? | command(OP_RDSR2, 0, 0, 8)? << 8 | command(OP_RDSR3, 0, 0, 8)? << 16)
}

/// SR1 | SR2 << 8: the word `QeMethod` works on (SR2 only when the method needs it), read three times; None unless
/// all three agree. A status word is written back non-volatile, so a misread (a bit-shifted read at the wrong dummy
/// count is stable, which is why `before` is compared too) must never reach WRSR.
fn qe_status(m: QeMethod) -> Option<u32> {
    let once = || -> Option<u32> {
        let sr1 = command(OP_RDSR, 0, 0, 8)?;
        Some(if m.reads_sr2() { sr1 | command(OP_RDSR2, 0, 0, 8)? << 8 } else { sr1 })
    };
    let first = once()?;
    (once()? == first && once()? == first).then_some(first)
}

/// Set QE when it is clear: WREN, WRSR with every other bit as read, wait for WIP to clear (bounded: a status write
/// takes at most tens of ms), read back. `before` is `status()` from the ID step; the status this writes from must
/// equal it in the bits the method writes. True when QE reads set afterwards.
pub fn quad_enable(m: QeMethod, before: u32) -> bool {
    let Some(s) = qe_status(m) else { return false };
    let width = if m.reads_sr2() { 0xFFFF } else { 0xFF };
    if s != before & width {
        return false;
    }
    let Some((bits, data)) = m.write_for(s) else { return true };
    if command(OP_WREN, 0, 0, 0).is_none() || command(OP_WRSR, bits as u32, data, 0).is_none() {
        return false;
    }
    // bounded by polls, not by SYSTIMER (it may not run): each RDSR is several us, 100_000 of them well over 200 ms
    let mut polls = 0u32;
    loop {
        match command(OP_RDSR, 0, 0, 8) {
            Some(sr) if sr & SR_WIP == 0 => break,
            Some(_) if polls < 100_000 => polls += 1,
            _ => return false,
        }
    }
    qe_status(m).is_some_and(|s| m.is_set(s))
}

/// IDF bootloader_hardware_init for 80 MHz flash: the ROM's SPI clock divider 1 on SPI0 and SPI1, and the dummy-cycle
/// fix for 80 MHz (`fix_dummylen(spi, 1)`). MSPI_FAST itself is set by clock::mspi_80.
pub fn clock_80() {
    // SAFETY: ROM functions that write SPI0/SPI1 clock registers and the ROM's dummy table; no flash transaction runs.
    unsafe {
        let clk: extern "C" fn(u8, u8) -> u32 = core::mem::transmute(ROM_SPIFLASH_CONFIG_CLK);
        let fix: extern "C" fn(u8, u8) = core::mem::transmute(ROM_SPI_DUMMY_LEN_FIX);
        clk(1, 0);
        clk(1, 1);
        fix(0, 1);
        fix(1, 1);
    }
}

/// The ROM's read mode on SPI0 and SPI1 (`esp_rom_spiflash_config_readmode`), and for QIO the default quad pins
/// (`select_qio_pins(0, 0)`: the C6 has no eFuse pin remap). Waits for the flash first (IDF enable_qio_mode).
pub fn set_mode(mode: u32) -> u32 {
    // SAFETY: ROM functions over the SPI0/SPI1 mode registers and the ROM's chip struct; no transaction is running.
    unsafe {
        let idle: extern "C" fn(usize) -> u32 = core::mem::transmute(ROM_SPIFLASH_WAIT_IDLE);
        let readmode: extern "C" fn(u32) -> u32 = core::mem::transmute(ROM_SPIFLASH_CONFIG_READMODE);
        let pins: extern "C" fn(u8, u32) = core::mem::transmute(ROM_SPIFLASH_SELECT_QIO_PINS);
        idle(legacy_data());
        let rc = readmode(mode);
        if mode == MODE_QIO {
            pins(0, 0);
        }
        rc
    }
}

/// Tell the ROM read the chip's id and the 8 MB size (IDF update_flash_config): its bounds check uses the size.
pub fn config_param(jedec: u32) -> u32 {
    // SAFETY: stores the chip parameters in the ROM's data; no SPI transaction, no eFuse.
    unsafe {
        let f: extern "C" fn(u32, u32, u32, u32, u32, u32) -> u32 = core::mem::transmute(ROM_SPIFLASH_CONFIG_PARAM);
        f(jedec, FLASH_SIZE, 0x1_0000, 0x1000, 0x100, 0xFFFF)
    }
}

/// The ROM's `esp_rom_spiflash_read` in whatever mode `set_mode` left: word-aligned source and length, through a
/// word buffer. The SHA-256 the loader checks is what proves a QIO read right.
pub struct RomFlash;

type RomRead = extern "C" fn(src: u32, dest: *mut u32, len: i32) -> i32;

impl FlashRead for RomFlash {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        // SAFETY: the ROM read entry point; it writes `len` bytes to `dest`, a local word buffer.
        let f: RomRead = unsafe { core::mem::transmute(ROM_SPIFLASH_READ) };
        let mut words = [0u32; 64];
        let mut done = 0usize;
        while done < buf.len() {
            let at = offset as usize + done;
            let start = at & !3;
            let skip = at - start;
            let len = (skip + buf.len() - done).min(words.len() * 4);
            let wlen = (len + 3) & !3;
            if f(start as u32, words.as_mut_ptr(), wlen as i32) != 0 {
                return Err(FlashError);
            }
            // SAFETY: `words` is 256 initialised bytes; wlen <= 256.
            let bytes = unsafe { core::slice::from_raw_parts(words.as_ptr() as *const u8, wlen) };
            let n = len - skip;
            buf[done..done + n].copy_from_slice(&bytes[skip..len]);
            done += n;
        }
        Ok(())
    }
}
