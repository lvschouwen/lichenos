//! ESP32-C6 clock register maths for the stage (#735: HP CPU 160 MHz, flash 80 MHz). Pure functions over register
//! words, so the field placement is host-tested; the stage does the reads and writes.
//!
//! Clock tree (ESP32-C6 TRM, chapter "Reset and Clock", the clock tree figure): the BBPLL runs at 480 MHz; with SOC_CLK_SEL = PLL
//! the HP root is 480 / 3 = 160 MHz (PCR_HS_DIV_NUM, fixed), divided by PCR_CPU_HS_DIV_NUM + 1 for the CPU. MSPI_FAST
//! (the flash controller's core clock) is 480 / (PCR_MSPI_FAST_HS_DIV_NUM + 1). Field positions from IDF v6.1
//! soc/esp32c6/register/soc/pcr_reg.h; the sequence is IDF's (bootloader_esp32c6.c `bootloader_hardware_init`, then
//! rtc_clk.c `rtc_clk_cpu_freq_to_pll_mhz`).

/// PCR_SYSCLK_CONF_REG (PCR base 0x6009_6000 + 0x110): SOC_CLK_SEL [17:16], 0 XTAL, 1 PLL, 2 RC_FAST.
pub const SYSCLK_SEL_SHIFT: u32 = 16;
pub const SYSCLK_SEL_XTAL: u32 = 0;
pub const SYSCLK_SEL_PLL: u32 = 1;
/// PCR_CPU_FREQ_CONF_REG (+0x118): CPU_LS_DIV_NUM [7:0], CPU_HS_DIV_NUM [15:8], CPU_HS_120M_FORCE [16].
const CPU_HS_DIV_SHIFT: u32 = 8;
const CPU_HS_120M_FORCE: u32 = 1 << 16;
/// PCR_MSPI_CLK_CONF_REG (+0x1C): MSPI_FAST_LS_DIV_NUM [7:0], MSPI_FAST_HS_DIV_NUM [15:8].
const MSPI_HS_DIV_SHIFT: u32 = 8;

pub const PLL_MHZ: u32 = 480;
pub const XTAL_MHZ: u32 = 40;
pub const CPU_MHZ: u32 = 160;
pub const FLASH_MHZ: u32 = 80;

/// SOC_CLK_SEL from a SYSCLK_CONF word.
pub const fn soc_clk_sel(sysclk: u32) -> u32 {
    (sysclk >> SYSCLK_SEL_SHIFT) & 3
}

/// SYSCLK_CONF with SOC_CLK_SEL = PLL, the other bits kept.
pub const fn sysclk_pll(sysclk: u32) -> u32 {
    (sysclk & !(3 << SYSCLK_SEL_SHIFT)) | (SYSCLK_SEL_PLL << SYSCLK_SEL_SHIFT)
}

/// CPU_FREQ_CONF for `mhz` from the 160 MHz HP root (IDF `clk_ll_cpu_set_hs_divider(480 / mhz)`): divider 3, 6 or 12
/// (160, 80, 40 MHz) through CPU_HS_DIV_NUM = divider / 3 - 1, and 120 MHz only through the 120M force bit with
/// CPU_HS_DIV_NUM = 0. `None` for any other frequency.
pub const fn cpu_freq_conf(reg: u32, mhz: u32) -> Option<u32> {
    let (num, force) = match mhz {
        160 => (0, false),
        120 => (0, true),
        80 => (1, false),
        40 => (3, false),
        _ => return None,
    };
    let v = (reg & !(0xFF << CPU_HS_DIV_SHIFT) & !CPU_HS_120M_FORCE) | (num << CPU_HS_DIV_SHIFT);
    Some(if force { v | CPU_HS_120M_FORCE } else { v })
}

/// The CPU clock a SYSCLK_CONF / CPU_FREQ_CONF pair selects, in MHz (the stage's report; the kernel measures).
pub const fn cpu_mhz(sysclk: u32, cpu_conf: u32) -> u32 {
    match soc_clk_sel(sysclk) {
        SYSCLK_SEL_XTAL => XTAL_MHZ / ((cpu_conf & 0xFF) + 1),
        SYSCLK_SEL_PLL => {
            let num = (cpu_conf >> CPU_HS_DIV_SHIFT) & 0xFF;
            if num == 0 && cpu_conf & CPU_HS_120M_FORCE != 0 {
                120
            } else {
                PLL_MHZ / 3 / (num + 1)
            }
        }
        2 => 20 / ((cpu_conf & 0xFF) + 1), // RC_FAST, about 17.5 MHz nominal 20
        _ => 0,
    }
}

/// MSPI_CLK_CONF with MSPI_FAST at 480 / 6 = 80 MHz (IDF `clk_ll_mspi_fast_set_hs_divider(6)`: "in 80 MHz flash mode
/// the ROM sets the divider to 2, fix it here"). The ROM's SPI clock divider is then set to 1 (`config_clk(1, n)`).
pub const fn mspi_conf_80(reg: u32) -> u32 {
    (reg & !(0xFF << MSPI_HS_DIV_SHIFT)) | (5 << MSPI_HS_DIV_SHIFT)
}

/// MSPI_FAST in MHz once the root is the PLL.
pub const fn mspi_fast_mhz(reg: u32) -> u32 {
    PLL_MHZ / (((reg >> MSPI_HS_DIV_SHIFT) & 0xFF) + 1)
}

/// The SPI clock divider in an SPI_MEM_CLOCK_REG word (spi_mem_reg.h: CLK_EQU_SYSCLK bit 31 = 1, else CLKCNT_N
/// [23:16] + 1), as the ROM's `config_clk` leaves it.
pub const fn spi_div(clock_reg: u32) -> u32 {
    if clock_reg & (1 << 31) != 0 {
        1
    } else {
        ((clock_reg >> 16) & 0xFF) + 1
    }
}

/// The flash clock the registers give, in MHz: MSPI_FAST (480 / (HS_DIV_NUM + 1) from the PLL, else the root with the
/// LS divider) over the SPI divider in SPI1's CLOCK register. The ID line reports this, not the 80 the stage asked for.
pub const fn flash_mhz(sysclk: u32, mspi: u32, spi_clock: u32) -> u32 {
    let core = match soc_clk_sel(sysclk) {
        SYSCLK_SEL_PLL => mspi_fast_mhz(mspi),
        SYSCLK_SEL_XTAL => XTAL_MHZ / ((mspi & 0xFF) + 1),
        2 => 20 / ((mspi & 0xFF) + 1),
        _ => 0,
    };
    core / spi_div(spi_clock)
}

// ---- the HP regulator before 160 MHz (rev-735 M2; IDF esp32c6 rtc_clk_init.c and pmu_param.c) ----
/// pmu_param.h HP_CALI_DBIAS_DEFAULT / LP_CALI_DBIAS_DEFAULT: the bias when the eFuse carries none.
pub const HP_DBIAS_DEFAULT: u32 = 25;
pub const LP_DBIAS_DEFAULT: u32 = 26;

/// IDF `efuse_hal_blk_version`: EFUSE_RD_MAC_SPI_SYS_3 (0x600B0850) BLK_VERSION_MAJOR [31:30] * 100 + MINOR [29:27].
pub const fn blk_version(sys3: u32) -> u32 {
    ((sys3 >> 30) & 3) * 100 + ((sys3 >> 27) & 7)
}

/// IDF `get_act_hp_dbias` / `get_act_lp_dbias` from EFUSE_RD_MAC_SPI_SYS_2 (0x600B084C: ACTIVE_HP_DBIAS [4:0],
/// ACTIVE_LP_DBIAS [9:5]) and SYS_3: with block version 3 or later and a nonzero value, the eFuse value + 2 ("to
/// meet the CPU frequency switching"), at most 31; otherwise the default. Returns (hp, lp).
pub const fn regulator_dbias(sys2: u32, sys3: u32) -> (u32, u32) {
    const fn pick(v: u32, default: u32) -> u32 {
        if v == 0 {
            default
        } else if v + 2 > 31 {
            31
        } else {
            v + 2
        }
    }
    if blk_version(sys3) < 3 {
        return (HP_DBIAS_DEFAULT, LP_DBIAS_DEFAULT);
    }
    (pick(sys2 & 0x1F, HP_DBIAS_DEFAULT), pick((sys2 >> 5) & 0x1F, LP_DBIAS_DEFAULT))
}

/// PMU_DIG_REGULATOR0_DBIAS_SEL (bit 14 of PMU_HP_ACTIVE_HP_REGULATOR0_REG): the PMU takes over the bias.
pub const DBIAS_SEL: u32 = 1 << 14;

/// A PMU regulator word with its DBIAS field [31:27] set to `dbias` (PMU_HP_ACTIVE_HP_REGULATOR_DBIAS,
/// PMU_HP_MODEM_HP_REGULATOR_DBIAS, PMU_HP_SLEEP_LP_REGULATOR_DBIAS all sit there).
pub const fn with_dbias(reg: u32, dbias: u32) -> u32 {
    (reg & !(0x1F << 27)) | ((dbias & 0x1F) << 27)
}

// ---- the analog I2C master's clock gate in the PMU's active state (bench 2026-12-07: without this the BBPLL
// calibration timed out, "clock: FAIL bbpll calibration timeout") ----
// IDF esp32c6 rtc_clk_init.c `rtc_clk_modem_clock_domain_active_state_icg_map_preinit` ("the system clock source (PLL)
// in the system boot up process needs to use the i2c master peripheral"), and esp-hal 1.2.3 rtc_cntl/rtc/esp32c6.rs
// `modem_clk_domain_active_state_icg_map_preinit`: the PMU's active state gets modem ICG code 2, and the MODEM_APB,
// I2C_MST and LP_APB clock domains are ungated in that code; then the PMU applies it at once.
/// PMU_HP_ICG_MODEM_CODE_ACTIVE (esp-hal ICG_MODEM_CODE_ACTIVE).
pub const ICG_MODEM_CODE_ACTIVE: u32 = 2;

/// PMU_HP_ACTIVE_ICG_MODEM_REG with HP_ACTIVE_DIG_ICG_MODEM_CODE [31:30] = the active code.
pub const fn icg_modem_code(reg: u32) -> u32 {
    (reg & !(3 << 30)) | (ICG_MODEM_CODE_ACTIVE << 30)
}

/// MODEM_LPCON_CLK_CONF_POWER_ST_REG with CLK_I2C_MST_ST_MAP [27:24] and CLK_LP_APB_ST_MAP [31:28] = only the active
/// code's bit (no gating in that state).
pub const fn lpcon_power_st(reg: u32) -> u32 {
    let map = 1 << ICG_MODEM_CODE_ACTIVE;
    (reg & !(0xFF << 24)) | (map << 24) | (map << 28)
}

/// MODEM_SYSCON_CLK_CONF_POWER_ST_REG with CLK_MODEM_APB_ST_MAP [31:28] = only the active code's bit.
pub const fn syscon_power_st(reg: u32) -> u32 {
    (reg & !(0xF << 28)) | ((1 << ICG_MODEM_CODE_ACTIVE) << 28)
}

/// regi2c block id of the digital regulator (soc/esp32c6/include/soc/regi2c_dig_reg.h I2C_DIG_REG).
pub const REGI2C_DIG_REG: u8 = 0x6D;

/// IDF rtc_clk_init: `REGI2C_WRITE_MASK(I2C_DIG_REG, I2C_DIG_REG_ENIF_RTC_DREG, 1)` (reg 5 bit 7) and
/// `..._ENIF_DIG_DREG, 1` (reg 7 bit 7), before the regulator bias (esp-hal 1.2.3 does the same).
pub const DIG_REG_ENIF: [RegI2cWrite; 2] = [w(5, 7, 7, 1), w(7, 7, 7, 1)];

/// Does a regi2c register read back with `w`'s field as written? (The stage checks every BBPLL write: a write the
/// analog master never performed fails here, named, instead of as a calibration timeout.)
pub const fn regi2c_field_ok(w: RegI2cWrite, read: u8) -> bool {
    regi2c_merge(read, w) == read
}

// ---- BBPLL (only when the ROM left the CPU on XTAL; IDF rtc_clk.c rtc_clk_bbpll_configure) ----
/// regi2c block id of the BBPLL (soc/esp32c6/include/soc/regi2c_bbpll.h I2C_BBPLL).
pub const REGI2C_BBPLL: u8 = 0x66;

/// One regi2c write: register, msb, lsb, value (a full-byte write is 7..0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegI2cWrite {
    pub reg: u8,
    pub msb: u8,
    pub lsb: u8,
    pub value: u8,
}

const fn w(reg: u8, msb: u8, lsb: u8, value: u8) -> RegI2cWrite {
    RegI2cWrite { reg, msb, lsb, value }
}

/// 480 MHz from the 40 MHz crystal (IDF esp32c6 clk_tree_ll.h `clk_ll_bbpll_set_config`, the 40 MHz row: div_ref 0,
/// div7_0 8, dr1 0, dr3 0, dchgp 5, dcur 3, dbias 2). OC_REF_DIV holds dchgp << 4 | div_ref; OC_DCUR holds
/// DLREF_SEL 1 << 6 | DHREF_SEL 3 << 4 | dcur.
pub const BBPLL_480M_XTAL40: [RegI2cWrite; 6] = [
    w(2, 7, 0, 5 << 4),                  // I2C_BBPLL_OC_REF_DIV 0 (div_ref), OC_DCHGP [6:4] 5
    w(3, 7, 0, 8),                       // I2C_BBPLL_OC_DIV_7_0
    w(5, 2, 0, 0),                       // I2C_BBPLL_OC_DR1
    w(5, 6, 4, 0),                       // I2C_BBPLL_OC_DR3
    w(6, 7, 0, (1 << 6) | (3 << 4) | 3), // I2C_BBPLL_OC_DCUR (with DLREF_SEL [7:6], DHREF_SEL [5:4])
    w(9, 1, 0, 2),                       // I2C_BBPLL_OC_VCO_DBIAS
];

/// The byte a masked regi2c write leaves: `old` with bits msb..=lsb replaced by `value` (IDF regi2c_impl.c
/// `_regi2c_impl_write_mask`).
pub const fn regi2c_merge(old: u8, w: RegI2cWrite) -> u8 {
    let width = w.msb - w.lsb + 1;
    let field = if width >= 8 { 0xFF } else { ((1u16 << width) - 1) as u8 };
    (old & !(field << w.lsb)) | ((w.value & field) << w.lsb)
}

/// The I2C_ANA_MST I2C0_CTRL word for one regi2c transaction (IDF regi2c_impl.c: slave id [7:0], register [15:8],
/// write flag [24], data [23:16]; BUSY is bit 25).
pub const fn regi2c_ctrl(block: u8, reg: u8, write: Option<u8>) -> u32 {
    let base = (block as u32) | ((reg as u32) << 8);
    match write {
        Some(d) => base | (1 << 24) | ((d as u32) << 16),
        None => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_dividers() {
        let r = 0xA5A5_0003; // ls div and the high bits as found are kept
        let c160 = cpu_freq_conf(r, 160).unwrap();
        assert_eq!(c160, 0xA5A4_0003, "HS_DIV_NUM 0, 120M force cleared");
        assert_eq!(cpu_freq_conf(0, 120), Some(1 << 16));
        assert_eq!(cpu_freq_conf(0, 80), Some(1 << 8));
        assert_eq!(cpu_freq_conf(0, 40), Some(3 << 8));
        assert_eq!(cpu_freq_conf(0, 100), None);
        let pll = sysclk_pll(0);
        for mhz in [160, 120, 80, 40] {
            assert_eq!(cpu_mhz(pll, cpu_freq_conf(0xFFFF_FFFF, mhz).unwrap()), mhz);
        }
        assert_eq!(cpu_mhz(0, 0), 40, "XTAL, the ROM's clock");
        assert_eq!(cpu_mhz(0, 1), 20);
    }

    #[test]
    fn sysclk_select_keeps_other_bits() {
        assert_eq!(sysclk_pll(0xFFFC_FFFF), 0xFFFD_FFFF);
        assert_eq!(sysclk_pll(0x0002_0000), 0x0001_0000, "RC_FAST -> PLL");
        assert_eq!(soc_clk_sel(sysclk_pll(0x1234_0000)), SYSCLK_SEL_PLL);
    }

    #[test]
    fn mspi_at_80() {
        assert_eq!(mspi_conf_80(0x0000_0101), 0x0000_0501);
        assert_eq!(mspi_fast_mhz(mspi_conf_80(0xFFFF_FFFF)), FLASH_MHZ);
    }

    #[test]
    fn the_flash_clock_follows_the_root_and_the_spi_divider() {
        let mspi = mspi_conf_80(0);
        let div1 = 1 << 31;
        assert_eq!(flash_mhz(sysclk_pll(0), mspi, div1), 80);
        assert_eq!(flash_mhz(sysclk_pll(0), mspi, 1 << 16), 40, "the ROM's divider 2 left in place");
        assert_eq!(flash_mhz(0, mspi, div1), 40, "the CPU stayed on XTAL: not 80");
        assert_eq!(flash_mhz(0, mspi | 1, div1), 20);
        assert_eq!(spi_div(3 << 16), 4);
    }

    #[test]
    fn regulator_bias_as_idf() {
        let v3 = 3 << 27; // block version 0.3
        assert_eq!(blk_version(v3), 3);
        assert_eq!(blk_version((1 << 30) | (2 << 27)), 102);
        assert_eq!(regulator_dbias(0, 0), (25, 26), "old eFuse block: defaults");
        assert_eq!(regulator_dbias(0x1F, 2 << 27), (25, 26), "version 2: the values are not used");
        assert_eq!(regulator_dbias(20 | (22 << 5), v3), (22, 24), "+2");
        assert_eq!(regulator_dbias(30 | (31 << 5), v3), (31, 31), "capped at 31");
        assert_eq!(regulator_dbias(0, v3), (25, 26), "not burnt: defaults");
        assert_eq!(with_dbias(0xFFFF_FFFF, 25), 0xCFFF_FFFF);
        assert_eq!(with_dbias(0, 31) >> 27, 31);
    }

    #[test]
    fn the_icg_preinit_words_ungate_the_i2c_master_in_the_active_state() {
        assert_eq!(icg_modem_code(0) >> 30, 2);
        assert_eq!(icg_modem_code(0xFFFF_FFFF), 0xBFFF_FFFF, "only bits 31:30 change");
        let l = lpcon_power_st(0x00AB_CDEF);
        assert_eq!((l >> 24) & 0xF, 0b0100, "I2C_MST map: code 2 only");
        assert_eq!(l >> 28, 0b0100, "LP_APB map: code 2 only");
        assert_eq!(l & 0x00FF_FFFF, 0x00AB_CDEF);
        assert_eq!(syscon_power_st(0xFFFF_FFFF), 0x4FFF_FFFF);
    }

    #[test]
    fn the_dig_reg_enable_bits_are_bit_7_of_regs_5_and_7() {
        assert_eq!(regi2c_merge(0x00, DIG_REG_ENIF[0]), 0x80);
        assert_eq!(regi2c_merge(0x1F, DIG_REG_ENIF[1]), 0x9F, "EXT_DIG_DREG_SLEEP [4:0] kept");
        assert_eq!((DIG_REG_ENIF[0].reg, DIG_REG_ENIF[1].reg), (5, 7));
        assert_eq!(regi2c_ctrl(REGI2C_DIG_REG, 5, None), 0x056D);
    }

    #[test]
    fn regi2c_readback_checks_only_the_field() {
        let w = w(5, 6, 4, 0); // OC_DR3
        assert!(regi2c_field_ok(w, 0x8F));
        assert!(!regi2c_field_ok(w, 0x9F), "field bit 4 set: the write did not land");
        let full = BBPLL_480M_XTAL40[1]; // OC_DIV_7_0 = 8
        assert!(regi2c_field_ok(full, 8));
        assert!(!regi2c_field_ok(full, 0));
    }

    #[test]
    fn bbpll_bytes_and_masks() {
        assert_eq!(BBPLL_480M_XTAL40[0].value, 0x50);
        assert_eq!(BBPLL_480M_XTAL40[4].value, 0x73);
        assert_eq!(regi2c_merge(0xFF, w(5, 2, 0, 0)), 0xF8);
        assert_eq!(regi2c_merge(0xFF, w(5, 6, 4, 0)), 0x8F);
        assert_eq!(regi2c_merge(0x00, w(9, 1, 0, 2)), 0x02);
        assert_eq!(regi2c_merge(0x13, w(2, 7, 0, 0x50)), 0x50, "a full byte replaces everything");
        assert_eq!(regi2c_merge(0x00, w(9, 1, 0, 0xFF)), 0x03, "the value is clipped to its field");
        assert_eq!(regi2c_ctrl(REGI2C_BBPLL, 3, Some(8)), 0x0108_0366);
        assert_eq!(regi2c_ctrl(REGI2C_BBPLL, 3, None), 0x0000_0366);
    }
}
