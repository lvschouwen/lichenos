//! UART0, as left configured by the ROM (115200 8N1, the download-mode console).
use crate::mmio::{read32, write32};
use crate::psram::systimer;

const UART0: usize = 0x500C_A000; // DR_REG_UART0_BASE
const STATUS: usize = UART0 + 0x1C; // TXFIFO_CNT in [23:16]
/// The TX FIFO holds 128 bytes; stop short of that.
const FIFO_FULL: u32 = 120;

const CLKDIV: usize = UART0 + 0x14; // UART_CLKDIV_SYNC_REG: CLKDIV [11:0], CLKDIV_FRAG [23:20]
const REG_UPDATE: usize = UART0 + 0x98; // bit 0, self-clearing: latches the *_SYNC registers
/// The console's baud rate and the clock the ROM leaves UART0 on (the 40 MHz crystal).
const CONSOLE_BAUD: u32 = 115_200;
const CONSOLE_SCLK_HZ: u32 = 40_000_000;

/// The UART_CLKDIV word of the 115200 console from the crystal (0x30015b on a flashed boot, #823).
pub const fn console_clkdiv() -> u32 {
    match u1::divider(CONSOLE_SCLK_HZ, CONSOLE_BAUD) {
        Some(d) => d.int | d.frag << 20,
        None => 0,
    }
}

/// Put UART0 back on the 115200 console divider, whatever the reset reason (#823): a system or watchdog reset does not
/// reset UART0's divider, so a boot after a load-ram session (the stub's 460800) was unreadable at the normal baud.
/// The first thing the kernel does; bytes already in the FIFO go out at the new rate.
pub fn console_reinit() {
    // SAFETY: UART0 divider and update registers, written by core 0 before anything else prints.
    unsafe {
        write32(CLKDIV, console_clkdiv());
        write32(REG_UPDATE, 1);
        for _ in 0..100_000u32 {
            if read32(REG_UPDATE) & 1 == 0 {
                break;
            }
        }
    }
}

pub fn txfifo_count() -> u32 {
    // SAFETY: UART0 status register, a read without side effects.
    (unsafe { read32(STATUS) } >> 16) & 0xFF
}
/// Bytes waiting in the RX FIFO (RXFIFO_CNT, status [9:0]).
pub fn rxfifo_count() -> u32 {
    // SAFETY: UART0 status register, a read without side effects.
    (unsafe { read32(STATUS) }) & 0x3FF
}
/// Take one received byte, if any. Reading the FIFO register pops it, so there is one reader: core 0's console.
pub fn get_byte() -> Option<u8> {
    if rxfifo_count() == 0 {
        return None;
    }
    // SAFETY: UART0 FIFO register; the read pops the RX FIFO and the count was just checked.
    Some(unsafe { read32(UART0) } as u8)
}
/// Room for another byte in the TX FIFO.
pub fn tx_ready() -> bool {
    txfifo_count() < FIFO_FULL
}
/// Send one byte; the caller checked `tx_ready`.
pub fn put_byte(b: u8) {
    // SAFETY: UART0 TX FIFO register; the ROM configured the UART.
    unsafe { write32(UART0, b as u32) };
}
/// After the FIFO empties, the shift register still sends the last byte: 87 us at 115200 8N1. Waited by SYSTIMER so
/// it holds at any CPU clock (a count-based spin is 9 times shorter at 360 MHz; review-655 L1).
const TAIL_US: u64 = 200;

/// Wait until the FIFO is empty and give the shift register time to send the last byte.
pub fn drain() {
    while txfifo_count() != 0 {}
    match systimer::now_ticks() {
        Some(t0) => {
            while systimer::now_ticks().is_some_and(|t| systimer::elapsed(t0, t) < TAIL_US * systimer::TICKS_PER_US) {}
        }
        None => spin(200_000), // SYSTIMER dead: long enough at up to 400 MHz
    }
}
/// A busy wait that the optimiser keeps.
pub fn spin(n: u32) {
    for i in 0..n {
        core::hint::black_box(i);
    }
}

/// UART1, the link to the C6 (its ROM at the sync, its log, later the flasher). Registers from `uart_reg.h`, the
/// clock tree from `hp_sys_clkrst_reg.h` (both hw_ver1) and the order of IDF 6.1's `uart_ll_*` (esp_hal_uart).
/// Pinned to the badge: TX GPIO16 -> C6 RXD, RX GPIO15 <- C6 TXD.
pub mod u1 {
    use crate::gpio::{self, sig, Oen, Pull};
    use crate::mmio::{modify32, read32, write32};

    pub const TX_PIN: u32 = 16;
    pub const RX_PIN: u32 = 15;
    const UART1: usize = 0x500C_B000; // DR_REG_UART1_BASE (HPPERIPH1 0x500C0000 + 0xB000)
    const CLKDIV: usize = UART1 + 0x14; // UART_CLKDIV_SYNC_REG: CLKDIV [11:0], CLKDIV_FRAG [23:20]
    const STATUS: usize = UART1 + 0x1C; // RXFIFO_CNT [7:0], TXFIFO_CNT [23:16]
    const CONF0: usize = UART1 + 0x20; // UART_CONF0_SYNC_REG
    const CLK_CONF: usize = UART1 + 0x88; // TX_SCLK_EN bit 24, RX_SCLK_EN bit 25
    const REG_UPDATE: usize = UART1 + 0x98; // bit 0, self-clearing: latches the *_SYNC registers
                                            // CONF0: PARITY bit 0, PARITY_EN bit 1, BIT_NUM [3:2] (3 = 8 bits), STOP_BIT_NUM [5:4] (1 = 1 stop bit),
                                            // RXFIFO_RST bit 22, TXFIFO_RST bit 23.
    const CONF0_FRAME_MASK: u32 = 0x3F;
    const CONF0_8N1: u32 = 3 << 2 | 1 << 4;
    const RXFIFO_RST: u32 = 1 << 22;
    const TXFIFO_RST: u32 = 1 << 23;
    const SCLK_EN: u32 = 3 << 24;
    // HP_SYS_CLKRST (0x500E6000): SOC_CLK_CTRL1 +0x18 UART1_SYS_CLK_EN bit 19, SOC_CLK_CTRL2 +0x1C UART1_APB_CLK_EN bit 8,
    // HP_RST_EN1 +0xC4 RST_EN_UART1_APB bit 14, PERI_CLK_CTRL111 +0x6C UART1_CLK_SRC_SEL [25:24] / UART1_CLK_EN bit 26,
    // PERI_CLK_CTRL112 +0x70 UART1_SCLK_DIV_NUM [7:0].
    const SOC_CLK_CTRL1: usize = 0x500E_6018;
    const SOC_CLK_CTRL2: usize = 0x500E_601C;
    const HP_RST_EN1: usize = 0x500E_60C4;
    const PERI_CLK_CTRL111: usize = 0x500E_606C;
    const PERI_CLK_CTRL112: usize = 0x500E_6070;
    const SYS_CLK_EN: u32 = 1 << 19;
    const APB_CLK_EN: u32 = 1 << 8;
    const RST_APB: u32 = 1 << 14;
    const SRC_SEL_MASK: u32 = 3 << 24;
    const CORE_CLK_EN: u32 = 1 << 26;
    const DIV_NUM_MASK: u32 = 0xFF;
    /// The 12-bit integer divider and the 4-bit fraction (in sixteenths).
    const CLKDIV_INT_MAX: u32 = 0xFFF;
    /// UART1_SCLK_DIV_NUM is 8 bits, the divider is that plus one.
    const SCLK_DIV_MAX: u32 = 256;
    /// The bounded waits below: REG_UPDATE clears within a few APB cycles.
    const UPDATE_POLLS: u32 = 100_000;

    /// The core clock source (UART1_CLK_SRC_SEL; IDF `uart_ll_set_sclk`: 0 XTAL, 1 RTC, 2 PLL_F80M). RTC is left out: it
    /// is a slow, uncalibrated RC clock.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Source {
        /// The 40 MHz crystal, which runs from reset.
        Xtal,
        /// PLL_F80M (SPLL / 6), which the boot's clock setup has running.
        Pll80M,
    }
    impl Source {
        pub const fn hz(self) -> u32 {
            match self {
                Source::Xtal => 40_000_000,
                Source::Pll80M => 80_000_000,
            }
        }
        const fn sel(self) -> u32 {
            match self {
                Source::Xtal => 0,
                Source::Pll80M => 2,
            }
        }
    }

    /// The divider words for one baud rate.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Divider {
        /// UART1_SCLK_DIV_NUM + 1: the clock tree's own divider in front of the UART.
        pub sclk_div: u32,
        /// UART_CLKDIV, integer part.
        pub int: u32,
        /// UART_CLKDIV_FRAG, sixteenths.
        pub frag: u32,
    }
    /// IDF `uart_ll_set_baudrate`: the smallest tree divider that keeps the integer part in 12 bits, then the integer
    /// and fraction from 16 * sclk / (baud * tree divider). `None` for baud 0, a baud the source cannot reach, or a
    /// divider below 1.0.
    pub const fn divider(sclk_hz: u32, baud: u32) -> Option<Divider> {
        if baud == 0 {
            return None;
        }
        let max = CLKDIV_INT_MAX as u64 * baud as u64;
        let sclk_div = (sclk_hz as u64).div_ceil(max) as u32;
        if sclk_div == 0 || sclk_div > SCLK_DIV_MAX {
            return None;
        }
        let clk_div = ((sclk_hz as u64) << 4) / (baud as u64 * sclk_div as u64);
        if clk_div < 16 {
            return None;
        }
        Some(Divider { sclk_div, int: (clk_div >> 4) as u32, frag: (clk_div & 0xF) as u32 })
    }
    /// The baud rate a divider gives (rounded down).
    pub const fn actual_baud(sclk_hz: u32, d: Divider) -> u32 {
        let den = ((d.int << 4 | d.frag) * d.sclk_div) as u64;
        if den == 0 {
            return 0;
        }
        (((sclk_hz as u64) << 4) / den) as u32
    }

    /// Why `init` did not finish.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Error {
        /// The source cannot make this baud rate.
        Baud,
        /// The register update strobe did not clear.
        Update,
    }

    /// Latch the `*_SYNC` registers and wait (bounded) for the strobe to clear.
    ///
    /// # Safety
    /// UART1's clocks must be on (`init` does that first), or the strobe never clears and this returns false.
    unsafe fn update() -> bool {
        unsafe {
            write32(REG_UPDATE, 1);
            for _ in 0..UPDATE_POLLS {
                if read32(REG_UPDATE) & 1 == 0 {
                    return true;
                }
            }
            false
        }
    }
    /// Clock gates, reset, core clock, baud rate, 8N1, empty FIFOs and the two pins routed through the matrix. Safe to
    /// call again to change the baud rate; the FIFOs are emptied each time.
    pub fn init(src: Source, baud: u32) -> Result<(), Error> {
        let d = divider(src.hz(), baud).ok_or(Error::Baud)?;
        // The pins first, so the FIFO reset below sees an idle-high RX line and the C6 never sees TX float.
        let _ = gpio::route_output(TX_PIN, sig::U1TXD_OUT, Oen::Peripheral, false);
        let _ = gpio::configure_pad(RX_PIN, gpio::Pad { input: true, pull: Pull::Up, drive: gpio::Drive::Cap2 });
        let _ = gpio::route_input(RX_PIN, sig::U1RXD_IN, false);
        // SAFETY: HP_SYS_CLKRST and UART1 registers of this chip, in IDF's order. The clock-control registers are shared
        // with other peripherals; each write is a read-modify-write of this UART's bits only, which is only safe while
        // the boot core is the single writer of HP_SYS_CLKRST (no other core or interrupt touches it).
        unsafe {
            modify32(SOC_CLK_CTRL1, 0, SYS_CLK_EN);
            modify32(SOC_CLK_CTRL2, 0, APB_CLK_EN);
            modify32(HP_RST_EN1, 0, RST_APB);
            modify32(HP_RST_EN1, RST_APB, 0);
            modify32(PERI_CLK_CTRL111, SRC_SEL_MASK, src.sel() << 24 | CORE_CLK_EN);
            modify32(CLK_CONF, 0, SCLK_EN);
            modify32(PERI_CLK_CTRL112, DIV_NUM_MASK, d.sclk_div - 1);
            write32(CLKDIV, d.int | d.frag << 20);
            modify32(CONF0, CONF0_FRAME_MASK, CONF0_8N1);
            let ok = update();
            modify32(CONF0, 0, RXFIFO_RST | TXFIFO_RST);
            let ok = update() && ok;
            modify32(CONF0, RXFIFO_RST | TXFIFO_RST, 0);
            if !(update() && ok) {
                return Err(Error::Update);
            }
        }
        Ok(())
    }

    /// Bytes waiting in the RX FIFO.
    pub fn rxfifo_count() -> u32 {
        // SAFETY: UART1 status register, a read without side effects.
        unsafe { read32(STATUS) & 0xFF }
    }
    /// Bytes in the TX FIFO not yet sent.
    pub fn txfifo_count() -> u32 {
        // SAFETY: UART1 status register, a read without side effects.
        unsafe { (read32(STATUS) >> 16) & 0xFF }
    }
    /// The TX FIFO holds 128 bytes; stop short of that as UART0 does.
    pub fn tx_ready() -> bool {
        txfifo_count() < super::FIFO_FULL
    }
    /// Take one received byte, if any (the read pops the FIFO: one reader).
    pub fn get_byte() -> Option<u8> {
        if rxfifo_count() == 0 {
            return None;
        }
        // SAFETY: UART1 FIFO register; the count was just checked.
        Some(unsafe { read32(UART1) } as u8)
    }
    /// Send one byte; the caller checked `tx_ready`.
    pub fn put_byte(b: u8) {
        // SAFETY: UART1 TX FIFO register; `init` configured the UART.
        unsafe { write32(UART1, b as u32) };
    }
    /// Wait until the FIFO is empty (bounded by the caller's own timeout through `txfifo_count`).
    pub fn tx_idle() -> bool {
        txfifo_count() == 0
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn error_ppm(src: Source, baud: u32) -> u64 {
            let d = divider(src.hz(), baud).expect("reachable");
            let actual = actual_baud(src.hz(), d) as i64;
            ((actual - baud as i64).unsigned_abs() * 1_000_000) / baud as u64
        }
        #[test]
        fn the_ladder_is_within_two_percent() {
            for src in [Source::Xtal, Source::Pll80M] {
                for baud in [115_200, 921_600, 2_000_000, 3_686_400] {
                    assert!(error_ppm(src, baud) < 20_000, "{src:?} {baud}: {} ppm", error_ppm(src, baud));
                }
            }
        }
        #[test]
        fn the_console_divider_is_the_flashed_boots() {
            assert_eq!(super::super::console_clkdiv(), 0x30_015b);
        }
        #[test]
        fn known_words() {
            // 40 MHz / 115200 = 347.22: int 347, 3/16.
            assert_eq!(divider(40_000_000, 115_200), Some(Divider { sclk_div: 1, int: 347, frag: 3 }));
            // 2 Mbaud from 40 MHz is exactly 20.
            assert_eq!(divider(40_000_000, 2_000_000), Some(Divider { sclk_div: 1, int: 20, frag: 0 }));
            assert_eq!(divider(40_000_000, 3_686_400), Some(Divider { sclk_div: 1, int: 10, frag: 13 }));
        }
        #[test]
        fn slow_bauds_use_the_tree_divider() {
            // 40 MHz / (4095 * 100) = 97.7: the integer part would not fit 12 bits at div 1.
            let d = divider(40_000_000, 100).unwrap();
            assert!(d.sclk_div > 1 && d.int <= 4095);
        }
        #[test]
        fn unreachable_bauds_are_refused() {
            assert_eq!(divider(40_000_000, 0), None);
            assert_eq!(actual_baud(40_000_000, Divider { sclk_div: 1, int: 0, frag: 0 }), 0);
            assert_eq!(divider(40_000_000, 40_000_001), None); // divider below 1.0
            assert_eq!(divider(40_000_000, 20_000_000), Some(Divider { sclk_div: 1, int: 2, frag: 0 }));
            assert_eq!(divider(40_000_000, 1), None); // tree divider above 256
        }
        #[test]
        fn registers_match_the_v1_headers() {
            assert_eq!(UART1 + 0x14, 0x500C_B014);
            assert_eq!(UART1 + 0x88, 0x500C_B088); // UART_CLK_CONF_REG(1)
            assert_eq!(UART1 + 0x98, 0x500C_B098); // UART_REG_UPDATE_REG(1)
            assert_eq!((TX_PIN, RX_PIN), (16, 15));
        }
    }
}
