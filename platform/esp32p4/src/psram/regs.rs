//! Register operations of the PSRAM bring-up, as (address, mask, value) triples.
//!
//! The tables were not typed from the headers: they were recorded by running ESP-IDF v6.1's own `psram_ctrlr_ll_*` and
//! `mspi_timing_ll_*` functions (`esp_hal_mspi/esp32p4/include/hal/psram_ctrlr_ll.h`, `mspi_ll.h`, hw_ver1 register
//! headers) on a host with the register pages mapped at their P4 addresses, once over zeroed and once over all-ones
//! memory, and diffing the pages. `mask` is every bit the call changes, `value` what those bits end up as.

use crate::mmio::{modify32, read32, write32};

/// (register address, mask of bits the operation owns, their new value)
pub type Op = (usize, u32, u32);

/// Read-modify-write every triple.
///
/// # Safety
/// Each address must be a register of this chip that may be written at this point of the bring-up (the callers pass
/// the tables below, from the PSRAM controller, its IOMUX pins and the HP clock/reset block).
pub unsafe fn apply(ops: &[Op]) {
    unsafe {
        for &(addr, mask, val) in ops {
            modify32(addr, mask, val);
        }
    }
}

pub const SPIMEM2: usize = 0x5008_E000; // DR_REG_PSRAM_MSPI0_BASE: the PSRAM controller seen by the cache (AXI)
pub const SPIMEM3: usize = 0x5008_F000; // DR_REG_PSRAM_MSPI1_BASE: the same device through the "peripheral" (FIFO) path
pub const HP_CLKRST: usize = 0x500E_6000; // DR_REG_HP_SYS_CLKRST_BASE
pub const MSPI_IOMUX: usize = 0x500E_1200; // DR_REG_IOMUX_MSPI_PIN_BASE

// psram_ctrlr_ll_enable_module_clock(true): soc_clk_ctrl0 bit 31, peri_clk_ctrl00 bits 14 and 15
pub const MODULE_CLOCK_ON: [Op; 2] =
    [(HP_CLKRST + 0x14, 0x8000_0000, 0x8000_0000), (HP_CLKRST + 0x30, 0x0000_C000, 0x0000_C000)];
// psram_ctrlr_ll_select_clk_source(MPLL)
pub const CLK_SRC_MPLL: [Op; 1] = [(HP_CLKRST + 0x30, 0x0000_3000, 0x0000_1000)];
// _psram_ctrlr_ll_reset_module_clock: hp_rst_en0 bit 23 (AXI) and bit 25 (APB), set AXI, set APB, clear APB, clear AXI
pub const HP_RST_EN0: usize = HP_CLKRST + 0xC0;
pub const RST_AXI: u32 = 1 << 23;
pub const RST_APB: u32 = 1 << 25;
// psram_ctrlr_ll_enable_core_clock(true) and set_core_clock_div(1): peri_clk_ctrl00 bit 15, div field [23:16] = div - 1
pub const PERI_CLK_CTRL00: usize = HP_CLKRST + 0x30;
pub const CORE_CLOCK_EN: u32 = 0x0000_8000;
pub const CORE_CLOCK_DIV_MASK: u32 = 0x00FF_0000;

// mspi_timing_ll_enable_dqs(true): XPD bit 0 of the two DQS pin registers
pub const DQS_ON: [Op; 2] = [(MSPI_IOMUX + 0x3C, 1, 1), (MSPI_IOMUX + 0x68, 1, 1)];

// The pin registers are 0x4 apart from MSPI_IOMUX + 0x1C: D, Q, WP, HD, D4-D7 (pins 0-7), DQS0 (8), CLK, CS, D8-D15,
// DQS1 (19), see `mspi_ll_pin_t`. Drive strength [13:12] (DQS [16:15]); delay line [7:4] (DQS: [10:7] and [20:17]).
pub const PIN_REG0: usize = MSPI_IOMUX + 0x1C;
pub const PIN_COUNT: usize = 20;
pub const PIN_DQS0: usize = 8;
pub const PIN_DQS1: usize = 19;
pub const DQS0_PHASE_REG: usize = MSPI_IOMUX + 0x3C; // [2:1]
pub const DQS1_PHASE_REG: usize = MSPI_IOMUX + 0x68; // [2:1]
pub const DQS_PHASE_MASK: u32 = 0x6;
pub const PIN_DLC_MASK: u32 = 0xF0;
pub const DQS_DLC_MASK: u32 = 0x001E_0780;

/// `mspi_timing_ll_pin_drv_set(drv)`: all 20 pins.
///
/// # Safety
/// MSPI pin registers, PSRAM bring-up only.
pub unsafe fn pin_drv_set(drv: u32) {
    unsafe {
        for p in 0..PIN_COUNT {
            let (mask, shift) = if p == PIN_DQS0 || p == PIN_DQS1 { (0x0001_8000, 15) } else { (0x0000_3000, 12) };
            modify32(PIN_REG0 + 4 * p, mask, (drv << shift) & mask);
        }
    }
}

/// `mspi_timing_ll_set_dqs_phase` for both DQS pins.
///
/// # Safety
/// MSPI pin registers, PSRAM bring-up only.
pub unsafe fn set_dqs_phase(phase: u32) {
    unsafe {
        let v = (phase << 1) & DQS_PHASE_MASK;
        modify32(DQS0_PHASE_REG, DQS_PHASE_MASK, v);
        modify32(DQS1_PHASE_REG, DQS_PHASE_MASK, v);
    }
}

/// `mspi_timing_ll_set_delayline` for all 20 pins: the two DQS pins get `dqs`, every other pin `data`.
///
/// # Safety
/// MSPI pin registers, PSRAM bring-up only.
pub unsafe fn set_delaylines(data: u32, dqs: u32) {
    unsafe {
        for p in 0..PIN_COUNT {
            let a = PIN_REG0 + 4 * p;
            if p == PIN_DQS0 || p == PIN_DQS1 {
                // dqs_delay_90 [10:7] and dqs_delay_270 [20:17] take the same value
                modify32(a, DQS_DLC_MASK, ((dqs & 0xF) << 7) | ((dqs & 0xF) << 17));
            } else {
                modify32(a, PIN_DLC_MASK, (data & 0xF) << 4);
            }
        }
    }
}

/// `psram_ctrlr_ll_set_bus_clock` register word for a divider (the cache side at SPIMEM2 + 0x50, the FIFO side at
/// SPIMEM3 + 0x14): divider 1 is "equal to system clock" (bit 31), else N = L = div - 1, H = div / 2 - 1.
pub const fn bus_clock_word(div: u32) -> u32 {
    if div == 1 {
        0x8000_0000
    } else {
        ((div - 1) << 16) | ((div / 2 - 1) << 8) | (div - 1)
    }
}
pub const BUS_CLOCK_SPIMEM2: usize = SPIMEM2 + 0x50;
pub const BUS_CLOCK_SPIMEM3: usize = SPIMEM3 + 0x14;

/// # Safety
/// PSRAM controller clock registers, PSRAM bring-up only.
pub unsafe fn set_bus_clock(div: u32) {
    unsafe {
        write32(BUS_CLOCK_SPIMEM2, bus_clock_word(div));
        write32(BUS_CLOCK_SPIMEM3, bus_clock_word(div));
    }
}

// CS timing, split transfers and page size (s_set_psram_cs_timing, split_trans, page_size 2048), in the order
// impl_enable does them; `ECC_ON` or `ECC_OFF` (s_configure_psram_ecc) follows.
pub const CS_TIMING: [Op; 5] = [
    (SPIMEM2 + 0x1A0, 0x0000_007D, 0x0000_000D), // cs_setup 4
    (SPIMEM2 + 0x1A0, 0x0000_0F82, 0x0000_0182), // cs_hold 4
    (SPIMEM2 + 0x1A0, 0x7E00_0000, 0x0400_0000), // cs_hold_delay 3
    (SPIMEM2 + 0x1A0, 0x8000_0000, 0x8000_0000), // split transfers on
    (SPIMEM2 + 0x174, 0x000C_0000, 0x000C_0000), // page size 2048
];

// The ECC registers of the cache (AXI) side (#917). They survive a software reset, so both tables own the same bits and
// every init writes all of them: an image without ECC after one with it gets the reset values back.
pub const ECC_CTRL: usize = SPIMEM2 + 0x168; // SPI_MEM_S_ECC_CTRL_REG: error count [10:5], error bit [31:25]
pub const ECC_ERR_ADDR: usize = SPIMEM2 + 0x16C; // SPI_MEM_S_ECC_ERR_ADDR_REG [26:0]
pub const INT_CLR: usize = SPIMEM2 + 0xC4; // SPI_MEM_S_INT_CLR_REG
pub const ECC_ERR_INT_CLR: u32 = 1 << 5; // clears the error count and address as well
/// The PMS regions' reset geometry, written by both tables. Region n is `[start, start + size)`, the size in units the
/// register header does not name: four regions 16 MiB apart of 4096 units each read as 4 KiB units (region 0 = 16 MiB,
/// short of this 32 MB chip), while IDF's comment on the same default says "0 ~ 256MB" (64 KiB units). Not settled
/// (#917), so ECC goes on in regions 0 and 1 at this geometry, which covers the chip under either reading: 4 KiB units
/// tile 0..32 MiB with the two, 64 KiB units make region 0 alone cover it. Regions 2 and 3 start at 32 MiB - 1 and up.
const PMS_RESET: [(usize, u32, usize, u32); 2] =
    [(SPIMEM2 + 0x140, 0, SPIMEM2 + 0x150, 0x1000), (SPIMEM2 + 0x144, 0x00FF_FFFF, SPIMEM2 + 0x154, 0x1000)];
const PMS_ADDR_MASK: u32 = 0x07FF_FFFF;
const PMS_SIZE_MASK: u32 = 0x7FFF;
/// A region's attributes: read (bit 0), write (bit 1), ECC (bit 2).
const PMS_RW: u32 = 0x3;
const PMS_ECC: u32 = 0x4;

/// `s_configure_psram_ecc` with CONFIG_SPIRAM_ECC_ENABLE: 16 data bytes stored as 18 (7/8 of the chip usable), address
/// conversion on 2048 B pages without crossing a page corner, ECC CS hold 4 (`s_set_psram_cs_timing`), ECC in PMS regions
/// 0 and 1 (IDF: region 0 only, see `PMS_RESET`; its quad driver writes the geometry and attributes too). Beyond IDF:
/// read errors are counted (`SMEM_ECC_ERR_INT_EN`, no interrupt is enabled), so `ecc_take` can tell how often a flip was
/// corrected.
pub const ECC_ON: [Op; 10] = [
    (PMS_RESET[0].0, PMS_ADDR_MASK, PMS_RESET[0].1),
    (PMS_RESET[0].2, PMS_SIZE_MASK, PMS_RESET[0].3),
    (PMS_RESET[1].0, PMS_ADDR_MASK, PMS_RESET[1].1),
    (PMS_RESET[1].2, PMS_SIZE_MASK, PMS_RESET[1].3),
    (SPIMEM2 + 0x1A0, 0x0000_7000, 0x0000_3000), // ECC CS hold 4
    (SPIMEM2 + 0x1A0, 0x0000_8000, 0x0000_8000), // skip the page corner
    (SPIMEM2 + 0x1A0, 0x0001_0000, 0x0001_0000), // 16-to-18 ECC on
    (SPIMEM2 + 0x174, 0x0012_0000, 0x0012_0000), // address conversion and error counting on
    (SPIMEM2 + 0x130, 0x7, PMS_RW | PMS_ECC),    // region 0: read, write, ECC
    (SPIMEM2 + 0x134, 0x7, PMS_RW | PMS_ECC),    // region 1: read, write, ECC
];
/// The same bits at their reset values, ECC off (`s_configure_psram_ecc` without CONFIG_SPIRAM_ECC_ENABLE, and region 1).
/// An image from before #917 clears only region 0's ECC bit: after a software reset from an ECC image it would run with
/// region 1's still set. The P4 stage therefore writes this table before every jump (boot-core `psramecc`, the same
/// values); only a RAM-only load of such an image, which bypasses the stage, still wants a power cycle first.
pub const ECC_OFF: [Op; 10] = [
    (PMS_RESET[0].0, PMS_ADDR_MASK, PMS_RESET[0].1),
    (PMS_RESET[0].2, PMS_SIZE_MASK, PMS_RESET[0].3),
    (PMS_RESET[1].0, PMS_ADDR_MASK, PMS_RESET[1].1),
    (PMS_RESET[1].2, PMS_SIZE_MASK, PMS_RESET[1].3),
    (SPIMEM2 + 0x1A0, 0x0000_7000, 0x0000_3000),
    (SPIMEM2 + 0x1A0, 0x0000_8000, 0x0000_8000),
    (SPIMEM2 + 0x1A0, 0x0001_0000, 0),
    (SPIMEM2 + 0x174, 0x0012_0000, 0),
    (SPIMEM2 + 0x130, 0x7, PMS_RW),
    (SPIMEM2 + 0x134, 0x7, PMS_RW),
];

/// What the ECC registers say after a table was applied: every enable bit set, every one clear, or a mix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EccState {
    On,
    Off,
    Mismatch,
}

/// The ECC state from the read-back words of SPIMEM2 + 0x1A0 (16-to-18, bit 16), + 0x174 (address conversion, bit 20)
/// and the PMS region 0 and 1 attributes at + 0x130 and + 0x134 (ECC, bit 2): `init` reports ECC only from these, so a
/// write that did not take fails the init instead of being printed as on.
pub const fn ecc_state(ac: u32, smem_ecc_ctrl: u32, pms0: u32, pms1: u32) -> EccState {
    let on = [ac & (1 << 16) != 0, smem_ecc_ctrl & (1 << 20) != 0, pms0 & PMS_ECC != 0, pms1 & PMS_ECC != 0];
    match on {
        [true, true, true, true] => EccState::On,
        [false, false, false, false] => EccState::Off,
        _ => EccState::Mismatch,
    }
}

/// `ecc_state` of the live registers.
///
/// # Safety
/// PSRAM controller registers (reads only).
pub unsafe fn ecc_read_back() -> EccState {
    unsafe {
        ecc_state(read32(SPIMEM2 + 0x1A0), read32(SPIMEM2 + 0x174), read32(SPIMEM2 + 0x130), read32(SPIMEM2 + 0x134))
    }
}

/// ECC errors the controller counted since the last clear: (count, bit of the last one within its 16 bytes, 0..127).
/// The count field is 6 bits and stops at 63, so callers clear it often (`ecc_take`).
pub const fn ecc_decode(ctrl: u32) -> (u32, u32) {
    ((ctrl >> 5) & 0x3F, ctrl >> 25)
}

/// The usable bytes of a chip of `physical` bytes: 16 of every 18 stored bytes are data, and a 2048 B page holds whole
/// 18 B groups only (IDF `esp_psram_impl_get_available_size`: 7/8 of the chip).
pub const fn ecc_usable(physical: usize) -> usize {
    physical / 8 * 7
}

/// One counter read: `Some((count, bit, address))` when ECC errors were counted, after which the count and address are
/// cleared; `None` (one register read) when there were none. Corrected and uncorrectable errors count alike; reads of
/// bytes never written since ECC came on count too (their check bytes are whatever the chip held).
///
/// # Safety
/// The PSRAM controller after `init` with ECC on; one caller at a time (a read and a clear race another reader).
pub unsafe fn ecc_take() -> Option<(u32, u32, u32)> {
    unsafe {
        let (n, bit) = ecc_decode(read32(ECC_CTRL));
        if n == 0 {
            return None;
        }
        let addr = read32(ECC_ERR_ADDR) & 0x07FF_FFFF;
        write32(INT_CLR, ECC_ERR_INT_CLR);
        Some((n, bit, addr))
    }
}

// psram_ctrlr_ll_enable_dll(true) for the cache side and the FIFO side
pub const DLL_ON: [Op; 2] = [(SPIMEM2 + 0x190, 0x20, 0x20), (SPIMEM2 + 0x180, 0x20, 0x20)];

// s_config_mspi_for_psram(): AP HEX 16-bit DDR, write command 0x8080, read command 0x0000, 32-bit address, write dummy
// 2 * (5 - 1), read dummy 2 * (10 - 1), variable dummy, hex data lines, AXI on, write/read splice. Order as in IDF.
pub const CONFIG_FOR_PSRAM: [Op; 19] = [
    (SPIMEM2 + 0x40, 0x0010_0000, 0x0010_0000), // wr cmd: use it
    (SPIMEM2 + 0x4C, 0xF000_FFFF, 0xF000_8080), //   16 bits, value 0x8080
    (SPIMEM2 + 0x40, 0x0000_0020, 0x0000_0020), // rd cmd: use it
    (SPIMEM2 + 0x48, 0xF000_FFFF, 0xF000_0000), //   16 bits, value 0x0000
    (SPIMEM2 + 0x40, 0x000F_C000, 0x0007_C000), // address length 32 bits
    (SPIMEM2 + 0x40, 0x0000_0001, 0x0000_0001), // 4-byte address
    (SPIMEM2 + 0x40, 0x0FC0_0008, 0x01C0_0008), // write dummy 8 bits
    (SPIMEM2 + 0x40, 0x0000_0FD0, 0x0000_0450), // read dummy 18 bits
    (SPIMEM2 + 0xD8, 0x0000_0002, 0x0000_0002), // variable dummy
    (SPIMEM2 + 0x44, 0x0080_0000, 0x0080_0000), // write dummy level control
    (SPIMEM2 + 0xD8, 0x0000_0008, 0),           // DDR write data swap off
    (SPIMEM2 + 0xD8, 0x0000_0004, 0),           // DDR read data swap off
    (SPIMEM2 + 0xD8, 0x0000_0001, 0x0000_0001), // DDR on
    (SPIMEM2 + 0x40, 0x0020_0000, 0x0020_0000), // octal line mode ...
    (SPIMEM2 + 0x44, 0x003C_0000, 0x003C_0000), //   ... for command, address and data
    (SPIMEM2 + 0x44, 0x0C00_0000, 0x0C00_0000), // hex data lines
    (SPIMEM2 + 0x3C, 0x8000_0001, 0x0000_0001), // AXI access on
    (SPIMEM2 + 0x0C, 0x0400_0000, 0x0400_0000), // write splice
    (SPIMEM2 + 0x0C, 0x0200_0000, 0x0200_0000), // read splice
];
/// `psram_ctrlr_ll_enable_variable_dummy(true)` for both sides, the last step of impl_enable after tuning.
pub const VAR_DUMMY_ON: [Op; 2] =
    [(SPIMEM2 + 0xD8, 0x0000_0002, 0x0000_0002), (SPIMEM3 + 0xD4, 0x0000_0002, 0x0000_0002)];
/// `psram_ctrlr_ll_enable_variable_dummy(MSPI_ID_3, false)`, used while tuning.
pub const VAR_DUMMY_FIFO_OFF: Op = (SPIMEM3 + 0xD4, 0x0000_0002, 0);

/// Read a register (a thin alias so the callers of this module need no second import).
///
/// # Safety
/// As `read32`.
pub unsafe fn rd(addr: usize) -> u32 {
    unsafe { read32(addr) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_clock_words_match_the_idf_recording() {
        assert_eq!(bus_clock_word(4), 0x0003_0103); // 120 MHz from MPLL 480
        assert_eq!(bus_clock_word(24), 0x0017_0B17); // 20 MHz from MPLL 480 (the tuning low-speed step)
        assert_eq!(bus_clock_word(1), 0x8000_0000);
    }

    #[test]
    fn pin_registers_are_where_the_recording_put_them() {
        // recorded: pin 0 (D) at +0x1C ... DQS0 (8) at +0x3C, CLK (9) at +0x40 ... DQS1 (19) at +0x68
        assert_eq!(PIN_REG0 + 4 * PIN_DQS0, DQS0_PHASE_REG);
        assert_eq!(PIN_REG0 + 4 * PIN_DQS1, DQS1_PHASE_REG);
        assert_eq!(PIN_REG0 + 4 * PIN_COUNT - 4, MSPI_IOMUX + 0x68);
    }

    #[test]
    fn ecc_on_and_off_own_the_same_bits() {
        // The registers survive a software reset: whichever table an init applies, it must overwrite every bit the other set.
        for (on, off) in ECC_ON.iter().zip(ECC_OFF.iter()) {
            assert_eq!((on.0, on.1), (off.0, off.1));
            assert_eq!(on.2 & !on.1, 0);
            assert_eq!(off.2 & !off.1, 0);
        }
        // and none of them is a CS-timing bit
        for t in CS_TIMING {
            assert!(ECC_ON.iter().all(|e| e.0 != t.0 || e.1 & t.1 == 0), "{t:x?}");
        }
    }

    fn field(ops: &[Op], addr: usize, mask: u32) -> u32 {
        ops.iter().filter(|o| o.0 == addr && o.1 & mask == mask).map(|o| o.2 & mask).next_back().unwrap()
    }

    #[test]
    fn ecc_on_is_idf_s_configuration_over_the_whole_chip() {
        let ac = SPIMEM2 + 0x1A0;
        assert_eq!(field(&ECC_ON, ac, 1 << 16), 1 << 16, "16-to-18");
        assert_eq!(field(&ECC_ON, ac, 1 << 15), 1 << 15, "skip page corner");
        assert_eq!(field(&ECC_ON, ac, 0x7000) >> 12, 4 - 1, "ECC CS hold 4");
        assert_eq!(field(&ECC_ON, SPIMEM2 + 0x174, 1 << 20), 1 << 20, "address conversion");
        assert_eq!(field(&ECC_ON, SPIMEM2 + 0x174, 1 << 17), 1 << 17, "error count");
        assert_eq!(field(&ECC_ON, SPIMEM2 + 0x130, 7), 7, "region 0 read, write, ECC");
        assert_eq!(field(&ECC_ON, SPIMEM2 + 0x134, 7), 7, "region 1 read, write, ECC");
        // the chip is covered under either reading of the size unit (`PMS_RESET`)
        let (s0, z0) = (field(&ECC_ON, SPIMEM2 + 0x140, PMS_ADDR_MASK), field(&ECC_ON, SPIMEM2 + 0x150, PMS_SIZE_MASK));
        let (s1, z1) = (field(&ECC_ON, SPIMEM2 + 0x144, PMS_ADDR_MASK), field(&ECC_ON, SPIMEM2 + 0x154, PMS_SIZE_MASK));
        let chip = 32usize << 20;
        for unit in [4096usize, 64 << 10] {
            let r0 = (s0 as usize, s0 as usize + z0 as usize * unit);
            let r1 = (s1 as usize, s1 as usize + z1 as usize * unit);
            let covered = |a: usize| (r0.0 <= a && a < r0.1) || (r1.0 <= a && a < r1.1);
            // the last byte of the chip lies in the corner a 2048 B page leaves over (no 18 B group reaches it)
            assert!((0..chip - 1).step_by(4096).chain([chip - 2]).all(covered), "unit {unit}");
        }
        // page size 2048 stays (the ECC address conversion is on 2048 B pages)
        assert_eq!(field(&CS_TIMING, SPIMEM2 + 0x174, 0x000C_0000), 0x000C_0000);
    }

    #[test]
    fn ecc_off_is_the_reset_state() {
        assert_eq!(field(&ECC_OFF, SPIMEM2 + 0x1A0, 1 << 16), 0);
        assert_eq!(field(&ECC_OFF, SPIMEM2 + 0x174, 0x0012_0000), 0);
        assert_eq!(field(&ECC_OFF, SPIMEM2 + 0x130, 7), 3);
        assert_eq!(field(&ECC_OFF, SPIMEM2 + 0x134, 7), 3);
        assert_eq!(field(&ECC_OFF, SPIMEM2 + 0x150, 0x7FFF), 4096);
        assert_eq!(field(&ECC_OFF, SPIMEM2 + 0x144, 0x07FF_FFFF), 0x00FF_FFFF);
    }

    #[test]
    fn ecc_state_is_on_or_off_only_when_every_enable_agrees() {
        let all = (1 << 16, 1 << 20, 7, 7);
        assert_eq!(ecc_state(all.0, all.1, all.2, all.3), EccState::On);
        assert_eq!(ecc_state(0, 0, 3, 3), EccState::Off);
        assert_eq!(ecc_state(!(1 << 16), !(1 << 20), !4, !4), EccState::Off, "other bits do not count");
        // any one enable missing or left over is a mismatch
        assert_eq!(ecc_state(0, all.1, all.2, all.3), EccState::Mismatch);
        assert_eq!(ecc_state(all.0, 0, all.2, all.3), EccState::Mismatch);
        assert_eq!(ecc_state(all.0, all.1, 3, all.3), EccState::Mismatch);
        assert_eq!(ecc_state(all.0, all.1, all.2, 3), EccState::Mismatch);
        assert_eq!(ecc_state(0, 0, 3, 7), EccState::Mismatch, "region 1 left on by an earlier image");
    }

    /// The tables, applied over any register contents, read back as the state they name.
    #[test]
    fn the_tables_read_back_as_what_they_set() {
        for start in [0u32, u32::MAX, 0x5A5A_5A5A] {
            let apply = |ops: &[Op]| {
                let mut r: [(usize, u32); 8] = [(0, 0); 8];
                let mut n = 0;
                for &(a, m, v) in ops {
                    let i = r[..n].iter().position(|e| e.0 == a).unwrap_or_else(|| {
                        r[n] = (a, start);
                        n += 1;
                        n - 1
                    });
                    r[i].1 = (r[i].1 & !m) | v;
                }
                let g = |a: usize| r[..n].iter().find(|e| e.0 == a).map_or(start, |e| e.1);
                ecc_state(g(SPIMEM2 + 0x1A0), g(SPIMEM2 + 0x174), g(SPIMEM2 + 0x130), g(SPIMEM2 + 0x134))
            };
            assert_eq!(apply(&ECC_ON), EccState::On);
            assert_eq!(apply(&ECC_OFF), EccState::Off);
        }
    }

    /// The P4 stage writes boot-core's copy of `ECC_OFF` before every jump (#917): the two must be the same table.
    #[test]
    fn the_stage_clears_exactly_ecc_off() {
        let stage = boot_core::psramecc::ECC_OFF;
        assert_eq!(stage.len(), ECC_OFF.len());
        for (s, o) in stage.iter().zip(ECC_OFF.iter()) {
            assert_eq!((s.0 as usize, s.1, s.2), *o);
        }
        assert_eq!(boot_core::psramecc::SPIMEM2 as usize, SPIMEM2);
    }

    #[test]
    fn ecc_counter_fields_and_usable_size() {
        assert_eq!(ecc_decode(0), (0, 0));
        assert_eq!(ecc_decode((63 << 5) | (127 << 25) | (1 << 24) | 0x1F), (63, 127));
        assert_eq!(ecc_decode((2 << 5) | (9 << 25)), (2, 9));
        assert_eq!(ecc_usable(32 << 20), 28 << 20);
        assert_eq!(ecc_usable(8 << 20), 7 << 20);
    }
}
