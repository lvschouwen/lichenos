//! The C6 chip glue that is not flash or clocks: UART0, the watchdogs, the display backlight, SYSTIMER, the reset
//! reason and the jump. Register addresses from IDF v6.1 soc/esp32c6/register/soc/*.h (reg_base.h for the bases);
//! the ROM entry points from esp_rom/esp32c6/ld/esp32c6.rom.ld. Nothing here touches the eFuse controller.
use boot_core::console::Console;

#[inline(always)]
pub unsafe fn rd(addr: usize) -> u32 {
    // SAFETY: caller passes a 4-byte aligned M-mode readable register.
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}
#[inline(always)]
pub unsafe fn wr(addr: usize, v: u32) {
    // SAFETY: caller passes a 4-byte aligned M-mode writable register.
    unsafe { core::ptr::write_volatile(addr as *mut u32, v) }
}

// ---- console: UART0 as the ROM left it (115200 8N1, clock XTAL: PCR_UART0_SCLK_SEL resets to 3, so the CPU clock
// switch does not move the baud rate; the stage prints the register to prove it) ----
const UART0: usize = 0x6000_0000; // DR_REG_UART_BASE
const UART_STATUS: usize = UART0 + 0x1C; // UART_TXFIFO_CNT [23:16]
pub const PCR_UART0_SCLK_CONF: usize = 0x6009_6004;

pub struct Uart;

impl Uart {
    /// Wait until the TX FIFO is empty and the last byte had time to leave.
    pub fn drain() {
        // SAFETY: UART0 status register, a read.
        while (unsafe { rd(UART_STATUS) } >> 16) & 0xFF != 0 {}
        for i in 0..20_000u32 {
            core::hint::black_box(i);
        }
    }
}

impl Console for Uart {
    fn put(&mut self, b: u8) {
        // SAFETY: UART0 status read, then a TX FIFO write; the ROM configured the UART.
        unsafe {
            while (rd(UART_STATUS) >> 16) & 0xFF >= 120 {}
            wr(UART0, b as u32);
        }
    }
}

// ---- watchdogs (TRM "Watchdog Timers"; timer_group_reg.h, lp_wdt_reg.h, esp_hal_wdt/esp32c6 lpwdt_ll.h) ----
// The ROM arms MWDT0 and the RWDT in flash-boot mode. Policy (#735): MWDT0 and MWDT1 off (the kernel's scheduler
// owns them later), the super watchdog on auto-feed (as IDF's bootloader), the RWDT armed for RWDT_STAGE_MS while the
// stage works (fed per flash chunk) and handed to the kernel at RWDT_HANDOVER_MS, which the kernel feeds.
const WDT_KEY: u32 = 0x50D8_3AA1; // LP_WDT_WKEY_VALUE and LP_WDT_SWD_WKEY_VALUE, and the TIMG key
const TIMG: [usize; 2] = [0x6000_8000, 0x6000_9000];
const TIMG_WDTCONFIG0: usize = 0x48;
const TIMG_WDTWPROTECT: usize = 0x64;
const TIMG_WDT_EN: u32 = 1 << 31;
const TIMG_FLASHBOOT: u32 = 1 << 14;
/// TIMG_WDT_CONF_UPDATE_EN: the C6 MWDT latches a config change only when this is written.
const TIMG_CONF_UPDATE: u32 = 1 << 22;
const LP_WDT: usize = 0x600B_1C00;
const LP_CONFIG0: usize = LP_WDT;
const LP_CONFIG1: usize = LP_WDT + 0x4;
const LP_FEED: usize = LP_WDT + 0x14;
const LP_WPROTECT: usize = LP_WDT + 0x18;
const LP_SWD_CONFIG: usize = LP_WDT + 0x1C;
const LP_SWD_WPROTECT: usize = LP_WDT + 0x20;
const LP_WDT_EN: u32 = 1 << 31;
const LP_FLASHBOOT: u32 = 1 << 12;
const LP_FEED_BIT: u32 = 1 << 31;
const SWD_AUTO_FEED: u32 = 1 << 18;
/// Stage 0 RESET_SYSTEM (3 << 28, LP_WDT_WDT_STG0): the HP system, not the LP domain.
const STG0_RESET_SYSTEM: u32 = 3 << 28;
/// CPU and system reset pulse lengths 7 (LP_WDT_WDT_CPU_RESET_LENGTH [18:16], SYS_RESET_LENGTH [15:13]).
const RESET_LENGTHS: u32 = (7 << 16) | (7 << 13);
/// RC_SLOW, the LP slow clock at reset (SOC_CLK_RC_SLOW_FREQ_APPROX 136 kHz). A 32 kHz source only lengthens it.
const SLOW_HZ: u64 = 136_000;
pub const RWDT_STAGE_MS: u32 = 4_000;
pub const RWDT_HANDOVER_MS: u32 = 10_000;

/// Config words as the ROM left them: TIMG0, TIMG1, RWDT, super watchdog.
pub fn wdt_state() -> [u32; 4] {
    // SAFETY: four watchdog config registers, reads.
    unsafe { [rd(TIMG[0] + TIMG_WDTCONFIG0), rd(TIMG[1] + TIMG_WDTCONFIG0), rd(LP_CONFIG0), rd(LP_SWD_CONFIG)] }
}

pub fn wdt_init() {
    // SAFETY: the documented unlock/modify/lock sequences; the stage is the only code running.
    unsafe {
        for t in TIMG {
            wr(t + TIMG_WDTWPROTECT, WDT_KEY);
            let c = rd(t + TIMG_WDTCONFIG0) & !(TIMG_WDT_EN | TIMG_FLASHBOOT);
            wr(t + TIMG_WDTCONFIG0, c);
            wr(t + TIMG_WDTCONFIG0, c | TIMG_CONF_UPDATE);
            wr(t + TIMG_WDTWPROTECT, 0);
        }
        wr(LP_SWD_WPROTECT, WDT_KEY);
        wr(LP_SWD_CONFIG, rd(LP_SWD_CONFIG) | SWD_AUTO_FEED);
        wr(LP_SWD_WPROTECT, 0);
    }
    rwdt_arm(RWDT_STAGE_MS);
}

/// Stage 0 only, RESET_SYSTEM, flash-boot mode off (IDF bootloader_config_wdt order: unlock, configure disabled,
/// enable, feed, lock). The hold register takes ticks >> 1 with EFUSE_WDT_DELAY_SEL 0 (not read: no eFuse access; a
/// nonzero value only lengthens the timeout).
pub fn rwdt_arm(ms: u32) {
    let ticks = (ms as u64 * SLOW_HZ / 1000) as u32;
    // SAFETY: the RWDT's own unlock/configure/lock sequence.
    unsafe {
        wr(LP_WPROTECT, WDT_KEY);
        wr(LP_CONFIG0, RESET_LENGTHS);
        wr(LP_CONFIG1, ticks >> 1);
        wr(LP_CONFIG0, LP_WDT_EN | STG0_RESET_SYSTEM | RESET_LENGTHS);
        wr(LP_FEED, LP_FEED_BIT);
        wr(LP_WPROTECT, 0);
    }
}

pub fn rwdt_feed() {
    // SAFETY: the RWDT feed register behind its write protection.
    unsafe {
        wr(LP_WPROTECT, WDT_KEY);
        wr(LP_FEED, LP_FEED_BIT);
        wr(LP_WPROTECT, 0);
    }
}

/// Before a deliberate park: a stage that cannot boot must not become a reset loop that hides its last line. The P4
/// sees no ID line and recovers the C6 through its ROM (directive §2).
pub fn rwdt_off() {
    // SAFETY: the RWDT's own unlock/modify/lock sequence.
    unsafe {
        wr(LP_WPROTECT, WDT_KEY);
        wr(LP_CONFIG0, rd(LP_CONFIG0) & !(LP_WDT_EN | LP_FLASHBOOT));
        wr(LP_WPROTECT, 0);
    }
}

// ---- the display backlight (#735: off at reset, lit by the stage). C6 GPIO15 drives the panel's AP3032 boost
// enable (v2 c6/main/backlight.c BL_DISPLAY; active high). Static high here; the kernel's PWM takes it over later.
// The keyboard backlight (GPIO10) stays off. ----
const BACKLIGHT_GPIO: usize = 15;
const IO_MUX_GPIO15: usize = 0x6009_0000 + 4 * (BACKLIGHT_GPIO + 1); // PERIPHS_IO_MUX_GPIO15_U
const GPIO_OUT_W1TS: usize = 0x6009_1008;
const GPIO_ENABLE_W1TS: usize = 0x6009_1024;
const GPIO_FUNC15_OUT_SEL_CFG: usize = 0x6009_1554 + 4 * BACKLIGHT_GPIO; // GPIO_FUNC0_OUT_SEL_CFG_REG + 4n = 0x590
/// MCU_SEL [14:12] = 1 (PIN_FUNC_GPIO), FUN_DRV [11:10] = 2 (the reset drive), no pulls, input off.
const IO_MUX_GPIO_OUT: u32 = (1 << 12) | (2 << 10);
/// OUT_SEL = 128 (SIG_GPIO_OUT_IDX: the GPIO_OUT register drives the pin), OEN_SEL (bit 9): enable from GPIO_ENABLE.
const OUT_SEL_GPIO: u32 = 128 | (1 << 9);

pub fn backlight_on() {
    // SAFETY: GPIO15's own IO_MUX and matrix registers and the W1TS set registers (one bit each); nothing else uses
    // GPIO15 on the C6.
    unsafe {
        wr(GPIO_OUT_W1TS, 1 << BACKLIGHT_GPIO);
        wr(GPIO_FUNC15_OUT_SEL_CFG, OUT_SEL_GPIO);
        wr(IO_MUX_GPIO15, IO_MUX_GPIO_OUT);
        wr(GPIO_ENABLE_W1TS, 1 << BACKLIGHT_GPIO);
    }
}

// ---- SYSTIMER unit 0 (16 MHz, counts from the chip reset; systimer_reg.h) ----
const SYSTIMER_UNIT0_OP: usize = 0x6000_A004;
const SYSTIMER_UNIT0_HI: usize = 0x6000_A040;
const SYSTIMER_UNIT0_LO: usize = 0x6000_A044;
const UNIT0_UPDATE: u32 = 1 << 30;
const UNIT0_VALID: u32 = 1 << 29;

/// Ticks since reset; 0 if the counter does not latch (the boot-time fields then read 0, never a guess).
pub fn systimer() -> u64 {
    // SAFETY: SYSTIMER unit 0 latch and value registers.
    unsafe {
        wr(SYSTIMER_UNIT0_OP, UNIT0_UPDATE);
        let mut n = 0u32;
        while rd(SYSTIMER_UNIT0_OP) & UNIT0_VALID == 0 {
            n += 1;
            if n > 10_000 {
                return 0;
            }
        }
        (rd(SYSTIMER_UNIT0_HI) as u64 & 0xF_FFFF) << 32 | rd(SYSTIMER_UNIT0_LO) as u64
    }
}

pub fn now_us() -> u32 {
    boot_core::c6::systimer_us(systimer()) as u32
}

// ---- ROM ----
const ROM_RTC_GET_RESET_REASON: usize = 0x4000_0018;
const ROM_ETS_DELAY_US: usize = 0x4000_0040;
const ROM_ETS_UPDATE_CPU_FREQUENCY: usize = 0x4000_0048;

/// ROM `rtc_get_reset_reason(0)`: soc/reset_reasons.h numbering (1 power-on, 3 software, 7/8 MWDT, 9 RWDT, ...).
pub fn reset_reason() -> u32 {
    // SAFETY: a ROM function that reads the LP_CLKRST reset cause; no side effect.
    unsafe {
        let f: extern "C" fn(u32) -> u32 = core::mem::transmute(ROM_RTC_GET_RESET_REASON);
        f(0)
    }
}

/// ROM `ets_update_cpu_frequency`: the ROM's ets_delay_us calibration (IDF esp_rom_set_cpu_ticks_per_us).
pub fn rom_set_cpu_mhz(mhz: u32) {
    // SAFETY: stores one word in the ROM's data.
    unsafe {
        let f: extern "C" fn(u32) = core::mem::transmute(ROM_ETS_UPDATE_CPU_FREQUENCY);
        f(mhz)
    }
}

/// ROM `ets_delay_us`: a busy wait on the CPU's cycle counter, right once `rom_set_cpu_mhz` named the clock.
pub fn wait_us(us: u32) {
    // SAFETY: a ROM function that only counts cycles.
    unsafe {
        let f: extern "C" fn(u32) = core::mem::transmute(ROM_ETS_DELAY_US);
        f(us)
    }
}

// ---- the crash-loop record in LP SRAM (boot_core::c6::BOOT_RECORD_AT) ----
pub fn boot_record_read() -> Option<boot_core::c6::BootRecord> {
    let mut b = [0u8; boot_core::c6::BOOT_RECORD_LEN];
    for (i, w) in b.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        // SAFETY: LP SRAM words at the record's fixed address (word-aligned), reads; nothing else uses them.
        w.copy_from_slice(&unsafe { rd(boot_core::c6::BOOT_RECORD_AT as usize + 4 * i) }.to_le_bytes());
    }
    boot_core::c6::BootRecord::from_bytes(&b)
}

pub fn boot_record_write(r: &boot_core::c6::BootRecord) {
    for (i, w) in r.to_bytes().as_chunks::<4>().0.iter().enumerate() {
        // SAFETY: as boot_record_read, writes.
        unsafe { wr(boot_core::c6::BOOT_RECORD_AT as usize + 4 * i, u32::from_le_bytes(*w)) }
    }
}

unsafe extern "C" {
    fn c6_jump(magic: u32, info: u32, entry: u32) -> !;
}

/// Jump to the kernel with a0 = ENTRY_MAGIC and a1 = the BootInfo bytes (in stage RAM, outside the kernel window).
///
/// # Safety
/// `entry` lies in a segment that was verified and copied into the kernel window; interrupts are off.
pub unsafe fn jump(entry: u32, info: &'static [u8; boot_core::c6::BOOTINFO_LEN]) -> ! {
    // SAFETY: as the caller promises; c6_jump fences and never returns.
    unsafe { c6_jump(boot_core::c6::ENTRY_MAGIC, info.as_ptr() as u32, entry) }
}

// ---- stack high water (verbose build only, #784) ----
unsafe extern "C" {
    static _stack_bottom: u8;
    static _stack_top: u8;
}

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
pub fn stack_report<C: boot_core::console::Console>(con: &mut C) {
    let (bottom, top) = (&raw const _stack_bottom as usize, &raw const _stack_top as usize);
    // SAFETY: word reads of the stack's own bytes (link.ld .stack); the frames above are live but only read.
    let words = (bottom..top).step_by(4).map(|a| unsafe { core::ptr::read_volatile(a as *const u32) });
    boot_core::stackmark::report(con, top - bottom, boot_core::stackmark::untouched(words));
}
