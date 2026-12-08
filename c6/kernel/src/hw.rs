//! The skeleton's chip glue: UART0, the RWDT feed, SYSTIMER and the CPU cycle counter. Addresses as the stage's
//! (v3/boot/boot-esp32c6/src/hw.rs, from IDF v6.1 soc/esp32c6/register/soc/*.h); a platform-esp32c6 crate takes them
//! over when the kernel grows drivers.
use boot_core::console::Console;
use boot_core::logstamp::{emit, Cpu, Stamper};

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

const UART0: usize = 0x6000_0000;
const UART_STATUS: usize = UART0 + 0x1C;

/// The console for log records: every record opens with `[<s>.<us>] c6 ` (#779), the C6's own uptime since its chip
/// reset (SYSTIMER; which reset kinds clear it is a bench row). Record start is
/// tracked in one static, so the many `Uart` values of this kernel share it.
pub struct Uart;

/// The two lines the P4 matches by their first word (the ID line and the flash diag line) go out as they are.
pub struct RawUart;

static STAMP: Stamper = Stamper::new();

fn raw_put(b: u8) {
    // SAFETY: UART0 status read, then a TX FIFO write; the ROM configured the UART (XTAL clock, 115200).
    unsafe {
        while (rd(UART_STATUS) >> 16) & 0xFF >= 120 {}
        wr(UART0, b as u32);
    }
}

impl Console for RawUart {
    fn put(&mut self, b: u8) {
        raw_put(b);
    }
}

impl Console for Uart {
    fn put(&mut self, b: u8) {
        if STAMP.begin(b) {
            // 0 when SYSTIMER does not latch: a constant, never a backwards step
            emit(systimer() / 16, Cpu::C6, raw_put);
        }
        raw_put(b);
    }
}

/// The RWDT the stage hands over (10 s, RESET_SYSTEM): the skeleton feeds it from its loop. MWDT0/1 stay off (the
/// stage switched them off; the scheduler arms MWDT0 when it exists).
const LP_WDT: usize = 0x600B_1C00;
const LP_FEED: usize = LP_WDT + 0x14;
const LP_WPROTECT: usize = LP_WDT + 0x18;
const LP_CONFIG0: usize = LP_WDT;
const LP_CONFIG1: usize = LP_WDT + 0x4;
const WDT_KEY: u32 = 0x50D8_3AA1;
/// As the stage: stage 0 RESET_SYSTEM, reset pulses 7, RC_SLOW 136 kHz, hold = ticks >> 1 (EFUSE_WDT_DELAY_SEL 0).
const RWDT_ARMED: u32 = (1 << 31) | (3 << 28) | (7 << 16) | (7 << 13);

/// Re-arm the RWDT for `ms` (the kernel shortens the stage's 10 s once the tick feeds it, so a dead tick resets
/// through the RWDT before MWDT0, which the tick also feeds, can mistake it for a starved idle thread).
pub fn rwdt_arm(ms: u32) {
    let ticks = (ms as u64 * 136_000 / 1000) as u32;
    // SAFETY: the RWDT's own unlock/configure/lock sequence (IDF bootloader_config_wdt order).
    unsafe {
        wr(LP_WPROTECT, WDT_KEY);
        wr(LP_CONFIG0, RWDT_ARMED & !(1 << 31));
        wr(LP_CONFIG1, ticks >> 1);
        wr(LP_CONFIG0, RWDT_ARMED);
        wr(LP_FEED, 1 << 31);
        wr(LP_WPROTECT, 0);
    }
}

pub fn rwdt_feed() {
    // SAFETY: the RWDT feed register behind its write protection.
    unsafe {
        wr(LP_WPROTECT, WDT_KEY);
        wr(LP_FEED, 1 << 31);
        wr(LP_WPROTECT, 0);
    }
}

/// ROM `Cache_Get_ICache_Line_Size` (esp32c6.rom.ld 0x40000628): the flash cache's line size as configured, for the
/// memory-map record (v3/docs/c6-memory.md); a register read in the ROM, no side effect.
pub fn cache_line_size() -> u32 {
    // SAFETY: a ROM function that returns a cache configuration value.
    unsafe {
        let f: extern "C" fn() -> u32 = core::mem::transmute(0x4000_0628usize);
        f()
    }
}

/// The crash-loop record as the stage left it this boot (its watchdog-reset count, for the diag line).
pub fn boot_record_read() -> Option<boot_core::c6::BootRecord> {
    let mut b = [0u8; boot_core::c6::BOOT_RECORD_LEN];
    for (i, w) in b.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        // SAFETY: the record's LP SRAM words, reads.
        *w = unsafe { rd(boot_core::c6::BOOT_RECORD_AT as usize + 4 * i) }.to_le_bytes();
    }
    boot_core::c6::BootRecord::from_bytes(&b)
}

/// The kernel ran healthy (10 s up): clear the stage's crash-loop count (boot_core::c6::BOOT_RECORD_AT, rev-735 L5).
pub fn boot_record_clear() {
    let r = boot_core::c6::BootRecord::default().to_bytes();
    for (i, w) in r.as_chunks::<4>().0.iter().enumerate() {
        // SAFETY: the record's LP SRAM words, which only the stage (before this kernel ran) and this call touch.
        unsafe { wr(boot_core::c6::BOOT_RECORD_AT as usize + 4 * i, u32::from_le_bytes(*w)) }
    }
}

const SYSTIMER_UNIT0_OP: usize = 0x6000_A004;
const SYSTIMER_UNIT0_HI: usize = 0x6000_A040;
const SYSTIMER_UNIT0_LO: usize = 0x6000_A044;

/// SYSTIMER unit 0 ticks (16 MHz) since the chip reset; 0 when the counter does not latch. Latch and read run with
/// interrupts off: a thread preempted between them would read another thread's latch, half old and half new.
pub fn systimer() -> u64 {
    let prev: usize;
    // SAFETY: clears mstatus.MIE, restored below.
    unsafe { core::arch::asm!("csrrci {0}, mstatus, 8", out(reg) prev, options(nomem, nostack)) };
    let v = systimer_raw();
    if prev & 8 != 0 {
        // SAFETY: sets mstatus.MIE back.
        unsafe { core::arch::asm!("csrsi mstatus, 8", options(nomem, nostack)) };
    }
    v
}

fn systimer_raw() -> u64 {
    // SAFETY: SYSTIMER unit 0 latch and value registers.
    unsafe {
        wr(SYSTIMER_UNIT0_OP, 1 << 30);
        let mut n = 0u32;
        while rd(SYSTIMER_UNIT0_OP) & (1 << 29) == 0 {
            n += 1;
            if n > 10_000 {
                return 0;
            }
        }
        (rd(SYSTIMER_UNIT0_HI) as u64 & 0xF_FFFF) << 32 | rd(SYSTIMER_UNIT0_LO) as u64
    }
}

/// The CPU clock in MHz, measured: the core's cycle counter (mpccr, CSR 0x7E2: IDF rv_utils_get_cycle_count on a
/// SOC_CPU_HAS_CSR_PC chip, which the C6 is; IDF reads it as reset left it and never writes the mpcer/mpcmr enables,
/// so neither does this) over 1 ms of SYSTIMER. 0 when either counter does not move: never the requested value.
pub fn measure_cpu_mhz() -> u32 {
    let cycles = || -> u32 {
        let c: u32;
        // SAFETY: reads the machine performance counter CSR.
        unsafe { core::arch::asm!("csrr {0}, 0x7e2", out(reg) c, options(nomem, nostack)) };
        c
    };
    let t0 = systimer();
    if t0 == 0 {
        return 0;
    }
    let c0 = cycles();
    let mut t1 = t0;
    let mut spins = 0u32;
    while t1.wrapping_sub(t0) < 16_000 {
        t1 = systimer();
        spins += 1;
        if t1 == 0 || spins > 2_000_000 {
            return 0; // a SYSTIMER that stopped must not hang the ID line
        }
    }
    let c1 = cycles();
    boot_core::c6::measured_mhz(c1.wrapping_sub(c0) as u64, t1 - t0)
}
