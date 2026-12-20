//! The chip glue: UART0 console, the watchdogs the ROM arms, ROM flash read, the memory map and the jump. Register
//! numbers are from the v1.0 headers (hw_ver1). Nothing here touches the eFuse controller, the clock tree, the MMU or
//! PSRAM; the only cache work is the write-back and ICache invalidate a loader needs before code it wrote runs, the
//! only HP_SYS_CLKRST write is core 1's reset hold (#695), and the only PSRAM controller writes put its ECC registers
//! back to their reset values before a jump (#917, `psram_ecc_off`).
use boot_core::console::Console;
use boot_core::flash::{FlashError, FlashRead};
use boot_core::logstamp::{emit_stage, Stamper};
use boot_core::mem::{MemoryMap, Range};

#[inline(always)]
unsafe fn rd(addr: usize) -> u32 {
    // SAFETY: caller passes a 4-byte aligned M-mode readable register.
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}
#[inline(always)]
unsafe fn wr(addr: usize, v: u32) {
    // SAFETY: caller passes a 4-byte aligned M-mode writable register.
    unsafe { core::ptr::write_volatile(addr as *mut u32, v) }
}

/// The PSRAM controller's ECC registers to their reset values (`boot_core::psramecc`, #917): they survive a warm
/// reset, and a kernel from before #917 would otherwise run with PMS region 1 still in ECC mode.
pub fn psram_ecc_off() {
    // SAFETY: SPIMEM2 registers, clocked from reset; the stage never uses PSRAM, and no kernel runs yet.
    boot_core::psramecc::apply(|a| unsafe { rd(a as usize) }, |a, v| unsafe { wr(a as usize, v) });
}

// ---- HP core 1 at entry (#695) ----
/// HP_SYS_CLKRST_HP_RST_EN0_REG (hp_sys_clkrst_reg.h hw_ver1, DR_REG_HP_SYS_CLKRST_BASE 0x500E6000 + 0xC0); bit 8 is
/// boot_core::esp32p4::RST_EN_CORE1. The kernel's platform core1.rs uses the same registers (#692).
const RST_EN0: usize = 0x500E_60C0;
/// LP_SYSTEM_REG_BOOT_ADDR_HP_CORE1_REG (lp_system_reg.h hw_ver1, DR_REG_LP_SYS_BASE 0x50110000 + 0x164): the word
/// core 1's ROM `main` polls and then jumps to (`ets_set_appcpu_boot_addr`). LP domain: system resets keep it.
const BOOT_ADDR_HP_CORE1: usize = 0x5011_0164;
/// LP_CLKRST_HPCPU_RESET_CTRL0_REG (lp_clkrst_reg.h hw_ver1, DR_REG_LP_CLKRST_BASE 0x50111000 + 0x14), bit 29
/// LP_CLKRST_HPCORE1_SW_RESET: IDF `esp_cpu_reset(1)`, the pulse that is safe while core 1 runs.
const HPCPU_RESET_CTRL0: usize = 0x5011_1014;
const HPCORE1_SW_RESET: u32 = 1 << 29;

/// Called from boot.S before the bss clear, on a stack and nothing else (no statics): an RWDT reset skips the kernel's
/// `prepare_system_reset`, so core 1 may be out of reset and running the previous kernel's `_start1` from the boot
/// word while the stage clears its bss and copies the new kernel over the old one. The kernel's `core1::reclaim` order
/// (#692): boot word cleared, so a restarting core 1 waits in the ROM; then, only if core 1 is out of reset, its reset
/// pulse and the RST_EN0 hold. Returns what it found for `stage_main`'s line: RST_EN0 in the low word, the boot word in
/// the high word. Core 1's own CPU-subsystem windows are never touched.
#[unsafe(no_mangle)]
extern "C" fn stage_core1_hold() -> u64 {
    // SAFETY: LP_SYSTEM, LP_CLKRST and HP_SYS_CLKRST registers of the whole chip, core 0 at the stage's first
    // instructions (hart 1 parked in boot.S): nothing in this boot has started core 1.
    unsafe {
        let rst_en0 = rd(RST_EN0);
        let boot_addr = rd(BOOT_ADDR_HP_CORE1);
        wr(BOOT_ADDR_HP_CORE1, 0);
        if boot_core::esp32p4::core1_hold(rst_en0).is_some() {
            wr(HPCPU_RESET_CTRL0, rd(HPCPU_RESET_CTRL0) | HPCORE1_SW_RESET);
            // Re-read, as the kernel does: only bit 8 changes, whatever else moved since the first read.
            wr(RST_EN0, rd(RST_EN0) | boot_core::esp32p4::RST_EN_CORE1);
        }
        u64::from(boot_addr) << 32 | u64::from(rst_en0)
    }
}

// ---- console: UART0, as the ROM left it (115200 8N1) ----
const UART0: usize = 0x500C_A000;
const UART_STATUS: usize = UART0 + 0x1C; // TXFIFO_CNT in [23:16]

pub struct Uart;

impl Uart {
    /// Wait until the FIFO is empty (the last bytes are on their way out).
    pub fn drain() {
        // SAFETY: UART0 status register, a read.
        while (unsafe { rd(UART_STATUS) } >> 16) & 0xFF != 0 {}
        for i in 0..20_000u32 {
            core::hint::black_box(i);
        }
    }
}

/// Line-start state for the record prefix (#779): the stage prints from hart 0 only.
static STAMP: Stamper = Stamper::new();

// SYSTIMER unit 0 (16 MHz from XTAL, counts from the chip reset: the same timeline the kernel's log continues).
const SYSTIMER: usize = 0x500E_2000;
const SYSTIMER_UNIT0_OP: usize = SYSTIMER + 0x04;
const SYSTIMER_UNIT0_HI: usize = SYSTIMER + 0x40;
const SYSTIMER_UNIT0_LO: usize = SYSTIMER + 0x44;

/// Microseconds since the chip reset (u32: no 64-bit division in the stage, see `write_prefix_u32`); 0 when the counter does not latch (bounded wait), so a dead SYSTIMER stamps a
/// constant and never a backwards step. Opens the SYSTIMER clock gate, as the kernel's read does.
fn systimer_us() -> u32 {
    // SAFETY: SYSTIMER clk_en, the update strobe and the latched value registers; the stage is single-threaded here.
    unsafe {
        wr(SYSTIMER, rd(SYSTIMER) | 1 << 31);
        wr(SYSTIMER_UNIT0_OP, 1 << 30);
        for _ in 0..100_000u32 {
            if rd(SYSTIMER_UNIT0_OP) & (1 << 29) != 0 {
                let ticks = (u64::from(rd(SYSTIMER_UNIT0_HI)) & 0xF_FFFF) << 32 | u64::from(rd(SYSTIMER_UNIT0_LO));
                return (ticks / 16) as u32; // u32 microseconds wrap after 71 minutes; the stage lives seconds, never minutes
            }
        }
    }
    0
}

fn raw_put(b: u8) {
    // SAFETY: UART0 status read, then a TX FIFO write; the ROM configured the UART.
    unsafe {
        while (rd(UART_STATUS) >> 16) & 0xFF >= 120 {}
        wr(UART0, b as u32);
    }
}

/// The record prefix, out of line: `put` is inlined at every print site, and the stage has no bytes to spare.
#[inline(never)]
fn stamp() {
    let us = systimer_us();
    emit_stage(&mut Uart, us / 1_000_000, us % 1_000_000);
}

impl Console for Uart {
    fn put(&mut self, b: u8) {
        if STAMP.begin(b) {
            stamp();
        }
        raw_put(b);
    }
}

// ---- watchdogs ----
const WDT_KEY: u32 = 0x50D8_3AA1;
const SWD_KEY: u32 = 0x50D8_3AA1; // LP_WDT_SWD_WKEY_VALUE, esp_hal_wdt/esp32p4 lpwdt_ll.h (not the C3 key)
const TIMG: [usize; 2] = [0x500C_2000, 0x500C_3000];
const TIMG_WDTCONFIG0: usize = 0x48;
const TIMG_WDTWPROTECT: usize = 0x64;
const LP_WDT: usize = 0x5011_6000;
const LP_CONFIG0: usize = LP_WDT;
const LP_WPROTECT: usize = LP_WDT + 0x18;
const LP_SWD_CONFIG: usize = LP_WDT + 0x1C;
const LP_SWD_WPROTECT: usize = LP_WDT + 0x20;
const WDT_EN: u32 = 1 << 31;
const TIMG_FLASHBOOT: u32 = 1 << 14;
const LP_FLASHBOOT: u32 = 1 << 12;
const SWD_AUTO_FEED: u32 = 1 << 18;
const SWD_FEED: u32 = 1 << 31;

/// Config registers as the ROM left them: TIMG0, TIMG1, LP RWDT, LP super watchdog.
pub fn wdt_state() -> [u32; 4] {
    // SAFETY: four watchdog config registers, reads.
    unsafe { [rd(TIMG[0] + TIMG_WDTCONFIG0), rd(TIMG[1] + TIMG_WDTCONFIG0), rd(LP_CONFIG0), rd(LP_SWD_CONFIG)] }
}

const LP_CONFIG1: usize = LP_WDT + 0x4;
const LP_FEED: usize = LP_WDT + 0x14;
const LP_FEED_BIT: u32 = 1 << 31;
/// RWDT stage 0 action RESET_SYSTEM (lpwdt_ll.h LP_WDT_STG_SEL_RESET_SYSTEM): resets the HP system but not the LP
/// domain, so the LP_STORE backstop counter survives (IDF's bootloader uses RESET_RTC, which would clear it).
const STG0_RESET_SYSTEM: u32 = 3 << 28;
/// CPU and system reset pulse 3.2 us (bits 18..16 and 15..13), as IDF's wdt_hal_init.
const RESET_LENGTHS: u32 = (7 << 16) | (7 << 13);
/// RC_SLOW, the reset-default LP slow clock (SOC_CLK_RC_SLOW_FREQ_APPROX 136 kHz). If the ROM has switched to the
/// 32 kHz crystal the timeouts get about 4 times longer, the safe direction.
const SLOW_HZ: u32 = 136_000;
/// The stage's RWDT while it reads and hashes (fed per chunk) and the takeover value for the kernel (#615 contract).
pub const RWDT_STAGE_MS: u32 = 4_000;
pub const RWDT_HANDOVER_MS: u32 = 10_000;

/// Switch off MWDT0 and MWDT1, put the super watchdog on auto-feed, and arm the RWDT for `RWDT_STAGE_MS` (system
/// reset, flash-boot mode off). Only these registers are written.
pub fn wdt_init() {
    // SAFETY: documented unlock/modify/lock sequences of the watchdog registers; the stage is the only code running.
    unsafe {
        for t in TIMG {
            wr(t + TIMG_WDTWPROTECT, WDT_KEY);
            let c = rd(t + TIMG_WDTCONFIG0);
            wr(t + TIMG_WDTCONFIG0, c & !(WDT_EN | TIMG_FLASHBOOT));
            wr(t + TIMG_WDTWPROTECT, 0);
        }
        wr(LP_SWD_WPROTECT, SWD_KEY);
        let c = rd(LP_SWD_CONFIG);
        wr(LP_SWD_CONFIG, c | SWD_AUTO_FEED | SWD_FEED);
        wr(LP_SWD_WPROTECT, 0);
    }
    rwdt_arm(RWDT_STAGE_MS);
}

/// Arm the RWDT for `ms` from now: stage 0 only, RESET_SYSTEM, flash-boot mode off (IDF bootloader_config_wdt order:
/// unlock, configure while disabled, enable, feed, lock). The hold register takes ticks >> (1 + EFUSE_WDT_DELAY_SEL);
/// the eFuse is not read (the stage never touches the eFuse controller), so 0 is assumed: a nonzero value only makes
/// the timeout longer.
pub fn rwdt_arm(ms: u32) {
    let ticks = (ms as u64 * SLOW_HZ as u64 / 1000) as u32;
    // SAFETY: the RWDT's own unlock/configure/lock sequence; nothing else uses it while the stage runs.
    unsafe {
        wr(LP_WPROTECT, WDT_KEY);
        wr(LP_CONFIG0, RESET_LENGTHS);
        wr(LP_CONFIG1, ticks >> 1);
        wr(LP_CONFIG0, WDT_EN | STG0_RESET_SYSTEM | RESET_LENGTHS);
        wr(LP_FEED, LP_FEED_BIT);
        wr(LP_WPROTECT, 0);
    }
}

/// Restart the RWDT's count (the watchdog tick while the stage reads and hashes flash).
pub fn rwdt_feed() {
    // SAFETY: the RWDT feed register behind its write protection.
    unsafe {
        wr(LP_WPROTECT, WDT_KEY);
        wr(LP_FEED, LP_FEED_BIT);
        wr(LP_WPROTECT, 0);
    }
}

/// Proof that the RWDT was switched off: `download_reset` takes one, so no path reaches ROM download mode with the
/// RWDT armed (#669: its config survives the system reset, and download mode never feeds it). Only `rwdt_off` makes
/// one (the field is private).
pub struct RwdtOff(());

/// Switch the RWDT off (before a deliberate park or the download-mode reset). Its config survives a system reset.
pub fn rwdt_off() -> RwdtOff {
    // SAFETY: the RWDT's own unlock/modify/lock sequence.
    unsafe {
        wr(LP_WPROTECT, WDT_KEY);
        let c = rd(LP_CONFIG0);
        wr(LP_CONFIG0, c & !(WDT_EN | LP_FLASHBOOT));
        wr(LP_WPROTECT, 0);
    }
    RwdtOff(())
}

/// The RWDT's CONFIG0 as it is now (the dltest line).
pub fn rwdt_config() -> u32 {
    // SAFETY: the RWDT config register, a read.
    unsafe { rd(LP_CONFIG0) }
}

// ---- LP_STORE backstop and the download-mode reset ----
/// LP_SYSTEM_REG_LP_STORE13 (lp_system_reg.h hw_ver1, DR_REG_LP_SYS_BASE 0x50110000 + 0x60). IDF and the ROM use
/// STORE0..11 (rom/rtc.h) and STORE15 (mspi timing); 12..14 are free. Survives SW, panic and WDT system resets; a
/// power-on clears it.
const LP_STORE13: usize = 0x5011_0060;

pub fn backstop_read() -> u32 {
    // SAFETY: an LP_SYSTEM general-purpose store register, a read.
    unsafe { rd(LP_STORE13) }
}

pub fn backstop_write(v: u32) {
    // SAFETY: an LP_SYSTEM general-purpose store register nobody else uses (see LP_STORE13).
    unsafe { wr(LP_STORE13, v) }
}

/// The kernel's crash record (kcore crash.rs, #659 phase 2): LP_STORE12 and LP_STORE14 (base + 0x5C, + 0x64), the
/// same survival as LP_STORE13. The stage reads the count (#681) and clears the pair when a new run starts.
const LP_STORE12: usize = 0x5011_005C;
const LP_STORE14: usize = 0x5011_0064;

pub fn crash_read() -> [u32; 2] {
    // SAFETY: two LP_SYSTEM general-purpose store registers, reads.
    unsafe { [rd(LP_STORE12), rd(LP_STORE14)] }
}

pub fn crash_clear() {
    // SAFETY: the kernel's two store registers; the kernel is not running yet, and [0, 0] is its "no record".
    unsafe {
        wr(LP_STORE12, 0);
        wr(LP_STORE14, 0);
    }
}

/// STORE14 first, as the kernel writes; `crashloop::store_next` changes one word, so a reset between is no tear.
pub fn crash_write(w: [u32; 2]) {
    // SAFETY: as `crash_clear`; the words are a record kcore decodes.
    unsafe {
        wr(LP_STORE14, w[1]);
        wr(LP_STORE12, w[0]);
    }
}

/// LP_SYSTEM_REG_SYS_CTRL_REG (0x50110008): FORCE_DOWNLOAD_BOOT is bit 2 (lp_system_reg.h hw_ver1 and hw_ver3). No IDF
/// code drives it on the P4 (the S2/S3 equivalent is RTC_CNTL_FORCE_DOWNLOAD_BOOT in usb_console.c), so the bench
/// result is the evidence: see pack.sh --dltest.
const LP_SYS_CTRL: usize = 0x5011_0008;
const FORCE_DOWNLOAD_BOOT: u32 = 1 << 2;
/// ROM `software_reset()` (esp32p4.rom.ld and rom.eco0_4.ld: 0x4fc00094), IDF's esp_rom_software_reset_system.
const ROM_SOFTWARE_RESET: usize = 0x4FC0_0094;

/// Force download boot, software system reset: the ROM comes back in UART/USB download mode. It takes `rwdt_off`'s
/// proof (#669; check.sh pins this signature).
pub fn download_reset(_off: RwdtOff) -> ! {
    // SAFETY: an LP_SYSTEM control bit read-modify-write, then the ROM's system reset (no return).
    unsafe {
        wr(LP_SYS_CTRL, rd(LP_SYS_CTRL) | FORCE_DOWNLOAD_BOOT);
        let f: extern "C" fn() -> ! = core::mem::transmute(ROM_SOFTWARE_RESET);
        f()
    }
}

// ---- flash: the JEDEC id (#662), one RDID (0x9F) user transaction on SPI1 ----
// The ROM has no read-id call, so this is the platform driver's transaction (platform/esp32p4 flash.rs `xfer`, IDF's
// spi_flash_hal_common_command), reduced: command and 24 MISO bits, single line, at the clock the ROM left (RDID
// runs at full speed on the usual parts). USER is read-modify-write (review-681 M1): only the phase bits change, the
// ROM's ck_out_edge and the rest stay. Every register changed is restored after a finished transaction: the ROM's
// reads use SPI1 after it. The caller reads three times and trusts only agreeing ids (boot-core `jedec_agreed`).
const SPI1: usize = 0x5008_D000; // DR_REG_FLASH_SPI1_BASE (spi1_mem_c_reg.h hw_ver1)
const SPI1_CMD: usize = SPI1;
const SPI1_CTRL: usize = SPI1 + 0x08;
const SPI1_USER: usize = SPI1 + 0x18;
const SPI1_USER1: usize = SPI1 + 0x1C;
const SPI1_USER2: usize = SPI1 + 0x20;
const SPI1_MISO_DLEN: usize = SPI1 + 0x28;
const SPI1_MISC: usize = SPI1 + 0x34;
const SPI1_CACHE_FCTRL: usize = SPI1 + 0x3C;
const SPI1_W0: usize = SPI1 + 0x58;
const CMD_USR: u32 = 1 << 18;
const USER_MOSI: u32 = 1 << 27;
const USER_MISO: u32 = 1 << 28;
const USER_DUMMY: u32 = 1 << 29;
const USER_ADDR: u32 = 1 << 30;
const USER_COMMAND: u32 = 1 << 31;
/// CTRL's dual, quad, octal and CRC phase bits, and CACHE_FCTRL's 4-byte address and multi-line bits (flash.rs).
const CTRL_MULTI: u32 = 0x0190_6F70;
const FCTRL_MULTI: u32 = (1 << 1) | (0x3F << 3);
const OP_RDID: u32 = 0x9F;

/// One RDID: manufacturer << 16 | type << 8 | capacity, None when SPI1 is busy, CS0 is off or the transaction did not
/// finish. After a timeout nothing is touched any more (the transaction may still be in flight; writing its registers
/// or CMD could corrupt it): the registers stay as set here, and the next call finds USR busy and returns None.
pub fn jedec_id() -> Option<u32> {
    // SAFETY: SPI1 registers only, while nothing else uses SPI1 (the stage is the only code running and the ROM read
    // is not in progress); every register changed is put back once the transaction finished.
    unsafe {
        if rd(SPI1_CMD) != 0 || rd(SPI1_MISC) & 1 != 0 {
            return None;
        }
        let regs = [SPI1_CTRL, SPI1_USER, SPI1_USER1, SPI1_USER2, SPI1_MISO_DLEN, SPI1_CACHE_FCTRL];
        let saved = regs.map(|r| rd(r));
        wr(SPI1_CTRL, saved[0] & !CTRL_MULTI);
        wr(SPI1_CACHE_FCTRL, saved[5] & !FCTRL_MULTI);
        wr(SPI1_USER, saved[1] & !(USER_ADDR | USER_DUMMY | USER_MOSI) | USER_COMMAND | USER_MISO);
        wr(SPI1_USER1, 0);
        wr(SPI1_USER2, (7 << 28) | OP_RDID);
        wr(SPI1_MISO_DLEN, 23);
        core::arch::asm!("fence iorw, iorw", options(nostack));
        wr(SPI1_CMD, CMD_USR);
        let mut spins = 0u32;
        while rd(SPI1_CMD) != 0 {
            spins += 1;
            if spins >= 200_000 {
                return None;
            }
        }
        let w = rd(SPI1_W0);
        for (r, v) in regs.iter().zip(saved) {
            wr(*r, v);
        }
        Some((w & 0xFF) << 16 | (w & 0xFF00) | (w >> 16) & 0xFF)
    }
}

// ---- flash: the ROM's esp_rom_spiflash_read (esp32p4.rom.eco0_4.ld, same address in esp32p4.rom.ld) ----
// Only the read entry and the parameter setter. Not unlock/clear_bp (they write the status register) and not
// spi_flash_attach (it queries eFuse pins); the ROM has already attached the flash, on a flash boot (it read this
// stage) as in download mode (load-ram). The ROM's bounds check uses its chip size, which download mode leaves at 2 MB
// (bench 2026-11-27: reads at or past 0x200000 return 1), so `config_param` sets it the way IDF's bootloader does
// (bootloader_flash_config_*.c), on either route. It only stores the chip parameters in the ROM's RAM state: no SPI
// transaction, no eFuse.
const ROM_SPIFLASH_READ: usize = 0x4FC0_0158;
const ROM_SPIFLASH_CONFIG_PARAM: usize = 0x4FC0_0168;
type RomRead = extern "C" fn(src: u32, dest: *mut u32, len: i32) -> i32;
type RomConfigParam = extern "C" fn(id: u32, chip: u32, block: u32, sector: u32, page: u32, mask: u32) -> i32;
/// The badge's flash (partition table: storage ends at 0x1000000).
const FLASH_SIZE: u32 = 16 * 1024 * 1024;

/// Tell the ROM read the real flash size. Returns the ROM's result code (0 = ok).
pub fn flash_set_size() -> i32 {
    // Device id 0 is bench-verified for READS only (2026-11-27: reads past 2 MB work after this call). It replaces
    // the id download mode stored, which only the ROM's write and erase paths use, and this stage never calls them.
    // IDF passes the stored id back (`rom_spiflash_legacy_data->chip.device_id`), but that pointer's address differs
    // between the eco0_4 and the base ROM ld files (0x4ff3ffe8 / 0x4ffbffe8), so it is no stable symbol for a v1.0
    // chip and is not read here. Do not reuse this call in a stage that writes flash.
    // SAFETY: a fixed ROM entry point of this chip with the C signature above.
    let f: RomConfigParam = unsafe { core::mem::transmute(ROM_SPIFLASH_CONFIG_PARAM) };
    f(0, FLASH_SIZE, 0x10000, 0x1000, 0x100, 0xFFFF)
}

/// Bench aid: the `trace` feature prints every ROM read call that fails: address, length, return code.
const TRACE: bool = cfg!(feature = "trace");

fn trace(tag: u8, a: u32, b: u32) {
    let mut c = Uart;
    c.put(tag);
    c.put(b' ');
    c.hex32(a);
    c.put(b' ');
    c.hex32(b);
    c.put(b'\n');
}

pub struct RomFlash;

impl FlashRead for RomFlash {
    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        // The ROM wants a word-aligned source and length and a word-aligned destination: bounce through a buffer.
        let mut bounce = [0u32; 64];
        let mut off = offset;
        let mut done = 0;
        while done < buf.len() {
            let a = off & !3;
            let skip = (off - a) as usize;
            let want = (buf.len() - done).min(bounce.len() * 4 - skip);
            let words = (skip + want).div_ceil(4);
            // SAFETY: a fixed ROM entry point of this chip with the C signature above; `bounce` holds `words` words.
            let f: RomRead = unsafe { core::mem::transmute(ROM_SPIFLASH_READ) };
            let rc = f(a, bounce.as_mut_ptr(), (words * 4) as i32);
            if TRACE && rc != 0 {
                trace(b'!', a, words as u32 * 4);
                trace(b'=', rc as u32, 0);
            }
            if rc != 0 {
                return Err(FlashError);
            }
            for i in 0..want {
                buf[done + i] = (bounce[(skip + i) / 4] >> (((skip + i) % 4) * 8)) as u8;
            }
            done += want;
            off += want as u32;
        }
        Ok(())
    }
}

// ---- memory map and the jump (#615 after #658, #740) ----
/// The kernel's load window (kernel/link-esp32p4.ld LOAD, platform/esp32p4 mem.rs LOAD_BASE..LOAD_LIMIT): all of
/// L2MEM above the handoff page up to the ROM's memory (#740). It covers the window the ROM loads this stage into, so
/// the stage stages a kernel and the trampoline copies it.
pub const WINDOW: Range = Range::new(0x4FF0_1000, 0x4FF3_ABD0);
/// Staging: the start of the kernel's NOLOAD memory (its bss, stacks and app slots), unused until the kernel runs and
/// zeroed or overwritten by it. IDF's SRAM_HIGH for rev < 3; checked against the L2 cache carve at run time
/// (0x4FF79BD0 < 0x4FF80000, the 256 KB cache's carve).
pub const STAGING: Range = Range::new(0x4FF4_0000, 0x4FF4_0000 + (WINDOW.end - WINDOW.start));
/// The handoff page: trampoline, its stack, the BootInfo. The base of L2MEM, just below the window, in IDF's
/// SRAM_LOW (app memory, so the ROM keeps nothing there after it hands over; the #740 probe-low image checks that load-ram
/// leaves it alone too), and named by no kernel file: the kernel's bss zeroing, stacks and slots are all at 0x4FF40000
/// and above, so the BootInfo survives until the kernel reads it.
pub const HANDOFF: Range = Range::new(0x4FF0_0000, 0x4FF0_1000);
/// The handoff page before #740, inside today's window: a kernel linked at 0x4FF10000 (every segment at or above
/// this page's end) still gets its trampoline and BootInfo here (boot-core handoff.rs `Layout::legacy`), so a rollback
/// to a kernel from before the move keeps its trial and watchdog handover.
pub const LEGACY_HANDOFF: Range = Range::new(0x4FF0_F000, 0x4FF1_0000);
/// ROM data and stack for rev < 3 (IDF bootloader.memory.ld.in: usable DRAM ends at 0x4FF3ABD0; SRAM_HIGH starts at
/// 0x4FF40000). The ROM flash read and cache calls use it, so nothing may be written there.
pub const ROM_RESERVED: Range = Range::new(0x4FF3_ABD0, 0x4FF4_0000);
/// Flash-mapped address space (IROM/DROM).
const MAPPED: [Range; 1] = [Range::new(0x4000_0000, 0x4C00_0000)];
const RAM: [Range; 1] = [WINDOW];
const FORBIDDEN: [Range; 2] = [HANDOFF, ROM_RESERVED];

pub const MEMORY_MAP: MemoryMap<'static> = MemoryMap { ram: &RAM, forbidden: &FORBIDDEN, mapped: &MAPPED };

const L2_CACHESIZE_CONF: usize = 0x3FF1_0000 + 0x278;
const _: () = assert!(HANDOFF.start + boot_core::handoff::BOOTINFO_OFF == boot_core::bootinfo::ADDR_ESP32P4);
const _: () =
    assert!(LEGACY_HANDOFF.start + boot_core::handoff::BOOTINFO_OFF == boot_core::bootinfo::ADDR_ESP32P4_LEGACY);
// Staging ends below the 256 KB L2 cache's carve (the reset size; the stage checks the real one at run time).
const _: () = assert!(STAGING.end <= 0x4FF8_0000 && HANDOFF.end == WINDOW.start);
// `jump` syncs HANDOFF's length for whichever page the plan names (review-740 L2).
const _: () = assert!(LEGACY_HANDOFF.end - LEGACY_HANDOFF.start == HANDOFF.end - HANDOFF.start);

/// The stage build id for BootInfo: `LICHEN_STAGE_BUILD` (hex, check.sh passes the commit's short sha), else 0.
pub const STAGE_BUILD: u32 = match option_env!("LICHEN_STAGE_BUILD") {
    Some(s) => match u32::from_str_radix(s, 16) {
        Ok(v) => v,
        Err(_) => 0,
    },
    None => 0,
};

/// ROM `rtc_get_reset_reason(cpu)` (esp32p4.rom.ld and rom.eco0_4.ld: 0x4fc00018): the raw reset cause per core.
const ROM_RTC_GET_RESET_REASON: usize = 0x4FC0_0018;

pub fn reset_reasons() -> [u32; 2] {
    // SAFETY: a fixed ROM entry point of this chip; it reads the LP reset-cause registers.
    let f: extern "C" fn(u32) -> u32 = unsafe { core::mem::transmute(ROM_RTC_GET_RESET_REASON) };
    [f(0), f(1)]
}

/// The CLINT's shared mtime (platform/esp32p4 clint.rs: 0x2000BFF8), read hi-lo-hi for a consistent 64-bit value.
pub fn mtime() -> u64 {
    const LO: usize = 0x2000_BFF8;
    loop {
        // SAFETY: CLINT mtime registers, reads without side effects; M-mode may access them.
        let (h, l, h2) = unsafe { (rd(LO + 4), rd(LO), rd(LO + 4)) };
        if h == h2 {
            return u64::from(h) << 32 | u64::from(l);
        }
    }
}
/// ROM `Cache_Invalidate_Addr(map, addr, size)` (esp32p4.rom.ld and rom.eco0_4.ld); the kernel's cache.rs uses it too.
const ROM_CACHE_INVALIDATE_ADDR: usize = 0x4FC0_03E4;
const MAP_L1_ICACHE: u32 = 0b11;

unsafe extern "C" {
    static _stage_start: u8;
    static _stack_top: u8;
    static _stack_bottom: u8;
    static lboot_tramp_start: u8;
    static lboot_tramp_end: u8;
    fn lboot_dcache_writeback(addr: u32, size: u32) -> u32;
}

/// Raw CACHE_L2_CACHE_CACHESIZE_CONF_REG.
pub fn l2_cachesize_reg() -> u32 {
    // SAFETY: a cache controller configuration register, a read without side effects.
    unsafe { rd(L2_CACHESIZE_CONF) }
}

/// The running stage: from its first byte to the top of its stack (link.ld).
pub fn stage_range() -> Range {
    // Linker symbols: `&raw const` takes their addresses without reading them.
    Range::new(&raw const _stage_start as u32, &raw const _stack_top as u32)
}

pub fn tramp_len() -> u32 {
    // Linker symbols: `&raw const` takes their addresses without reading them.
    (&raw const lboot_tramp_end as u32) - (&raw const lboot_tramp_start as u32)
}

/// The staging buffer as a slice.
///
/// # Safety
/// Call once, after `Layout::validate` passed for `STAGING`: the range is then plain RAM that nothing else uses
/// (not the stage, not the ROM, not the cache).
pub unsafe fn staging() -> &'static mut [u8] {
    // SAFETY: per the caller, STAGING is unused RAM; it is 4-aligned and this is the only reference to it.
    unsafe { core::slice::from_raw_parts_mut(STAGING.start as *mut u8, (STAGING.end - STAGING.start) as usize) }
}

/// Copy the trampoline and the BootInfo into the plan's handoff page (`HANDOFF`, or `LEGACY_HANDOFF` for a pre-#740
/// kernel), make the page fetchable and run the trampoline, which does not return. Returns only when a cache operation
/// on the page failed (the page must not run then).
///
/// # Safety
/// The layout passed `validate` and `plan` came from `boot::select` with it: the plan's page is unused RAM outside
/// what the trampoline copies, staging holds the verified kernel, and interrupts are off.
pub unsafe fn jump(hart: u32, plan: &boot_core::handoff::Plan, info: &[u8; boot_core::bootinfo::SIZE]) -> &'static str {
    // SAFETY: per the caller; the trampoline section and the handoff page are disjoint (validate), the BootInfo sits at
    // BOOTINFO_OFF past the trampoline and its stack room, and the ROM routine has the C signature below.
    unsafe {
        let src = &raw const lboot_tramp_start;
        let page = plan.handoff;
        core::ptr::copy_nonoverlapping(src, page as *mut u8, tramp_len() as usize);
        core::ptr::write_volatile(plan.boot_info as *mut [u8; boot_core::bootinfo::SIZE], *info);
        core::arch::asm!("fence iorw, iorw", options(nostack));
        // Both pages are one page long; the BootInfo is inside it (BOOTINFO_OFF + SIZE, Layout::validate).
        let len = HANDOFF.end - HANDOFF.start;
        if lboot_dcache_writeback(page, len) != 0 {
            return "handoff page write-back timed out";
        }
        let inv: extern "C" fn(u32, u32, u32) -> i32 = core::mem::transmute(ROM_CACHE_INVALIDATE_ADDR);
        if inv(MAP_L1_ICACHE, page, len) != 0 {
            return "handoff page ICache invalidate failed";
        }
        core::arch::asm!("fence", "fence.i", options(nostack));
        type Tramp = extern "C" fn(u32, u32, u32, u32, u32, u32, u32, u32) -> !;
        let t: Tramp = core::mem::transmute(page as usize);
        t(hart, plan.boot_info, plan.dst, plan.src, plan.len, plan.entry, plan.sync_addr, plan.sync_size)
    }
}

// ---- PMP / PMA as the ROM left them (#609 row 1: what a flash boot hands over), printed before the jump ----
macro_rules! csrs {
    ($($n:literal),*) => {
        [$({
            let v: u32;
            // SAFETY: a read of an M-mode CSR (PMP, or the P4's PMA), no side effects.
            unsafe { core::arch::asm!(concat!("csrr {0}, ", $n), out(reg) v, options(nomem, nostack)) };
            v
        }),*]
    };
}

fn print_row<C: Console>(con: &mut C, tag: &str, vals: &[u32]) {
    for (i, chunk) in vals.chunks(4).enumerate() {
        con.puts(tag);
        con.dec((i * 4) as u32);
        con.put(b':');
        for v in chunk {
            con.put(b' ');
            con.hex32(*v);
        }
        con.put(b'\n');
    }
}

/// pmpcfg0-3, pmpaddr0-15 and the 16 PMA entries (cfg CSRs 0xBC0.., addr 0xBD0..; platform/esp32p4 pma.rs).
pub fn print_pmp_pma<C: Console>(con: &mut C) {
    print_row(con, "pmpcfg ", &csrs!("0x3a0", "0x3a1", "0x3a2", "0x3a3"));
    let v = csrs!(
        "0x3b0", "0x3b1", "0x3b2", "0x3b3", "0x3b4", "0x3b5", "0x3b6", "0x3b7", "0x3b8", "0x3b9", "0x3ba", "0x3bb",
        "0x3bc", "0x3bd", "0x3be", "0x3bf"
    );
    print_row(con, "pmpaddr ", &v);
    let v = csrs!(
        "0xbc0", "0xbc1", "0xbc2", "0xbc3", "0xbc4", "0xbc5", "0xbc6", "0xbc7", "0xbc8", "0xbc9", "0xbca", "0xbcb",
        "0xbcc", "0xbcd", "0xbce", "0xbcf"
    );
    print_row(con, "pmacfg ", &v);
    let v = csrs!(
        "0xbd0", "0xbd1", "0xbd2", "0xbd3", "0xbd4", "0xbd5", "0xbd6", "0xbd7", "0xbd8", "0xbd9", "0xbda", "0xbdb",
        "0xbdc", "0xbdd", "0xbde", "0xbdf"
    );
    print_row(con, "pmaaddr ", &v);
}

// ---- stack high water (verbose build only, #784) ----
/// Paint the unused stack with `stackmark::PATTERN`, from its bottom up to `GAP` below the current sp.
pub fn stack_paint() {
    let sp: usize;
    // SAFETY: reads sp, no memory effect.
    unsafe { core::arch::asm!("mv {}, sp", out(reg) sp, options(nomem, nostack)) };
    let end = sp.saturating_sub(boot_core::stackmark::GAP) & !3;
    let mut a = &raw const _stack_bottom as usize;
    while a < end {
        // SAFETY: the stack's own bytes below every live frame (link.ld .stack), word aligned.
        unsafe { core::ptr::write_volatile(a as *mut u32, boot_core::stackmark::PATTERN) };
        a += 4;
    }
}

/// Print the stack high water: how much of the paint is still whole.
pub fn stack_report<C: Console>(con: &mut C) {
    let (bottom, top) = (&raw const _stack_bottom as usize, &raw const _stack_top as usize);
    // SAFETY: word reads of the stack's own bytes (link.ld .stack); the frames above are live but only read.
    let words = (bottom..top).step_by(4).map(|a| unsafe { core::ptr::read_volatile(a as *const u32) });
    boot_core::stackmark::report(con, top - bottom, boot_core::stackmark::untouched(words));
}
