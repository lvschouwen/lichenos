//! HP CPU to 160 MHz and MSPI_FAST to 80 MHz (#735, directive §4). The field maths is boot_core::c6clock
//! (host-tested); the order is IDF's: MSPI divider and the ROM's SPI clock first (bootloader_hardware_init), then the
//! CPU root (rtc_clk_cpu_freq_set_config). Registers: soc/esp32c6/register/soc/pcr_reg.h, pmu_reg.h,
//! include/modem/i2c_ana_mst_reg.h and modem_lpcon_reg.h (TRM chapter "Reset and Clock").
use crate::hw::{rd, wr};
use boot_core::c6clock::{self as cc, RegI2cWrite, REGI2C_BBPLL};

const PCR: usize = 0x6009_6000;
pub const PCR_MSPI_CLK_CONF: usize = PCR + 0x1C;
pub const PCR_SYSCLK_CONF: usize = PCR + 0x110;
pub const PCR_CPU_FREQ_CONF: usize = PCR + 0x118;
pub const PCR_AHB_FREQ_CONF: usize = PCR + 0x11C;

/// PMU_IMM_HP_CK_POWER_REG: write-1 "tie high" pulses that power the BBPLL (IDF clk_ll_bbpll_enable).
const PMU_IMM_HP_CK_POWER: usize = 0x600B_0000 + 0xCC;
const TIE_HIGH_XPD_BB_I2C: u32 = 1 << 28;
const TIE_HIGH_XPD_BBPLL_I2C: u32 = 1 << 29;
const TIE_HIGH_XPD_BBPLL: u32 = 1 << 30;
const TIE_HIGH_GLOBAL_BBPLL_ICG: u32 = 1 << 25;
/// MODEM_LPCON_CLK_CONF_REG bit 2 CLK_I2C_MST_EN: the analog I2C master's clock (regi2c_ctrl_ll).
const MODEM_LPCON_CLK_CONF: usize = 0x600A_F000 + 0x18;
/// The ICG preinit (boot_core::c6clock::icg_modem_code and friends): PMU_HP_ACTIVE_ICG_MODEM_REG, the PMU's immediate
/// update triggers (PMU_IMM_MODEM_ICG_REG bit 31 UPDATE_DIG_ICG_MODEM_EN, PMU_IMM_SLEEP_SYSCLK_REG bit 28
/// UPDATE_DIG_ICG_SWITCH), MODEM_LPCON_CLK_CONF_POWER_ST_REG, MODEM_SYSCON_CLK_CONF_POWER_ST_REG (modem_*_reg.h).
const PMU_HP_ACTIVE_ICG_MODEM: usize = 0x600B_0000 + 0x0C;
const PMU_IMM_MODEM_ICG: usize = 0x600B_0000 + 0xDC;
const PMU_IMM_SLEEP_SYSCLK: usize = 0x600B_0000 + 0xD0;
const UPDATE_DIG_ICG_MODEM_EN: u32 = 1 << 31;
const UPDATE_DIG_ICG_SWITCH: u32 = 1 << 28;
const MODEM_LPCON_CLK_CONF_POWER_ST: usize = 0x600A_F000 + 0x20;
const MODEM_SYSCON_CLK_CONF_POWER_ST: usize = 0x600A_9800 + 0x0C;
/// MODEM_LPCON_I2C_MST_CLK_CONF_REG (bit 0 CLK_I2C_MST_SEL_160M): reported as found, then set (analog_init).
pub const MODEM_LPCON_I2C_MST_CLK_CONF: usize = 0x600A_F000 + 0x10;
const I2C_MST_SEL_160M: u32 = 1;
const CLK_I2C_MST_EN: u32 = 1 << 2;
const I2C_ANA_MST: usize = 0x600A_F800;
const I2C0_CTRL: usize = I2C_ANA_MST;
const ANA_CONF0: usize = I2C_ANA_MST + 0x18;
const ANA_CONF1: usize = I2C_ANA_MST + 0x1C;
const ANA_CONF2: usize = I2C_ANA_MST + 0x20;
const BBPLL_STOP_FORCE_HIGH: u32 = 1 << 2;
const BBPLL_STOP_FORCE_LOW: u32 = 1 << 3;
const BBPLL_CAL_DONE: u32 = 1 << 24;
const REGI2C_BUSY: u32 = 1 << 25;
/// A regi2c slave block (IDF esp32c6 regi2c_impl.c `regi2c_enable_block`): its id, its ANA_CONF2 master-select bit (set
/// routes it to I2C master 0, else master 1) and its ANA_CONF1 read-enable bit (cleared for the selected block, every
/// other bit of I2C_ANA_MST_ANA_CONF1_M = 0xFFFFFF set).
#[derive(Clone, Copy)]
struct Block {
    id: u8,
    mst_sel: u32,
    rd_bit: u32,
}
const BBPLL: Block = Block { id: REGI2C_BBPLL, mst_sel: 1 << 9, rd_bit: 1 << 7 };
const DIG_REG: Block = Block { id: cc::REGI2C_DIG_REG, mst_sel: 1 << 12, rd_bit: 1 << 10 };

/// What the clock switch found and did, for the stage's lines.
pub struct ClockReport {
    pub sysclk_before: u32,
    pub cpu_conf_before: u32,
    pub pll_configured: bool,
    pub mhz: u32,
}

#[derive(Debug, Clone, Copy)]
pub enum ClockError {
    /// The analog I2C master stayed busy (block `block`, register `reg`).
    RegI2c { block: u8, reg: u8 },
    /// Register `reg` of block `block` read back `read`: the write did not land.
    Readback { block: u8, reg: u8, read: u8 },
    /// The BBPLL calibration did not finish in 10 ms; I2C_ANA_MST_ANA_CONF0 as it was then.
    PllCal { conf0: u32 },
}

/// MSPI_FAST to 480 / 6 (takes effect once the root is the PLL; at XTAL the LS divider still applies).
pub fn mspi_80() {
    // SAFETY: PCR_MSPI_CLK_CONF read-modify-write of the HS divider field only.
    unsafe { wr(PCR_MSPI_CLK_CONF, cc::mspi_conf_80(rd(PCR_MSPI_CLK_CONF))) }
}

// ---- the HP regulator (rev-735 M2): IDF esp32c6 rtc_clk_init.c, before any CPU frequency change ----
/// EFUSE_RD_MAC_SPI_SYS_2_REG / _3_REG (DR_REG_EFUSE_BASE 0x600B0800 + 0x4C / 0x50): read registers only. Nothing in
/// the stage writes or programs an eFuse.
const EFUSE_RD_MAC_SPI_SYS_2: usize = 0x600B_084C;
const EFUSE_RD_MAC_SPI_SYS_3: usize = 0x600B_0850;
/// PMU (DR_REG_PMU_BASE 0x600B0000): HP_ACTIVE_HP_REGULATOR0 (+0x28, with DIG_REGULATOR0_DBIAS_SEL), HP_MODEM_HP_
/// REGULATOR0 (+0x5C), HP_SLEEP_LP_REGULATOR0 (+0x9C); each DBIAS field is [31:27] (pmu_reg.h).
const PMU_HP_ACTIVE_HP_REGULATOR0: usize = 0x600B_0028;
const PMU_HP_MODEM_HP_REGULATOR0: usize = 0x600B_005C;
const PMU_HP_SLEEP_LP_REGULATOR0: usize = 0x600B_009C;

/// rtc_clk_init's regulator step: the PMU takes the digital regulator's bias (DBIAS_SEL), HP active and modem get
/// the eFuse HP bias + 2 (default 25), HP sleep's LP regulator the LP bias + 2 (default 26) (pmu_param.c
/// get_act_hp_dbias / get_act_lp_dbias: "efuse dbias need to add 2 to meet the CPU frequency switching"). Returns
/// (hp, lp, eFuse SYS2, SYS3) for the stage's line.
pub fn regulator_for_160() -> (u32, u32, u32, u32) {
    // SAFETY: two eFuse read registers (reads), then three PMU regulator registers in IDF's order; nothing else uses
    // the PMU while the stage runs.
    unsafe {
        let (sys2, sys3) = (rd(EFUSE_RD_MAC_SPI_SYS_2), rd(EFUSE_RD_MAC_SPI_SYS_3));
        let (hp, lp) = cc::regulator_dbias(sys2, sys3);
        wr(PMU_HP_ACTIVE_HP_REGULATOR0, rd(PMU_HP_ACTIVE_HP_REGULATOR0) | cc::DBIAS_SEL);
        wr(PMU_HP_ACTIVE_HP_REGULATOR0, cc::with_dbias(rd(PMU_HP_ACTIVE_HP_REGULATOR0), hp));
        wr(PMU_HP_MODEM_HP_REGULATOR0, cc::with_dbias(rd(PMU_HP_MODEM_HP_REGULATOR0), hp));
        wr(PMU_HP_SLEEP_LP_REGULATOR0, cc::with_dbias(rd(PMU_HP_SLEEP_LP_REGULATOR0), lp));
        (hp, lp, sys2, sys3)
    }
}

/// CPU to 160 MHz from the PLL. When the ROM left the root on the PLL only the divider changes; on XTAL the BBPLL is
/// powered, set to 480 MHz and calibrated first (IDF rtc_clk_bbpll_configure). On an error the CPU stays where it was.
pub fn cpu_160() -> Result<ClockReport, ClockError> {
    // SAFETY: PCR clock registers, the PMU power pulses and the analog I2C master, in IDF's order; the stage runs from
    // SRAM, so the root switch does not race a flash fetch.
    unsafe {
        let sysclk = rd(PCR_SYSCLK_CONF);
        let cpu_conf = rd(PCR_CPU_FREQ_CONF);
        let on_pll = cc::soc_clk_sel(sysclk) == cc::SYSCLK_SEL_PLL;
        if !on_pll {
            bbpll_480()?;
        }
        // divider first, then the root (rtc_clk_cpu_freq_to_pll_mhz)
        let conf = cc::cpu_freq_conf(cpu_conf, cc::CPU_MHZ).unwrap_or(cpu_conf);
        wr(PCR_CPU_FREQ_CONF, conf);
        wr(PCR_SYSCLK_CONF, cc::sysclk_pll(rd(PCR_SYSCLK_CONF)));
        crate::hw::rom_set_cpu_mhz(cc::CPU_MHZ);
        Ok(ClockReport {
            sysclk_before: sysclk,
            cpu_conf_before: cpu_conf,
            pll_configured: !on_pll,
            mhz: cc::cpu_mhz(rd(PCR_SYSCLK_CONF), rd(PCR_CPU_FREQ_CONF)),
        })
    }
}

/// # Safety
/// The CPU root is not the PLL (so reprogramming it cannot stall the CPU).
unsafe fn bbpll_480() -> Result<(), ClockError> {
    // SAFETY: as the caller promises; the registers as listed above.
    unsafe {
        wr(PMU_IMM_HP_CK_POWER, TIE_HIGH_XPD_BB_I2C | TIE_HIGH_XPD_BBPLL | TIE_HIGH_XPD_BBPLL_I2C);
        wr(PMU_IMM_HP_CK_POWER, TIE_HIGH_GLOBAL_BBPLL_ICG);
        // calibration start (clk_ll_bbpll_calibration_start), the analog values, wait, stop
        wr(ANA_CONF0, (rd(ANA_CONF0) & !BBPLL_STOP_FORCE_HIGH) | BBPLL_STOP_FORCE_LOW);
        for w in cc::BBPLL_480M_XTAL40 {
            regi2c_write(BBPLL, w)?;
        }
        // bounded by spins, not SYSTIMER (it may not run): 1_000_000 register reads is well over 10 ms at 40 MHz
        let mut spins = 0u32;
        while rd(ANA_CONF0) & BBPLL_CAL_DONE == 0 {
            spins += 1;
            if spins > 1_000_000 {
                return Err(ClockError::PllCal { conf0: rd(ANA_CONF0) });
            }
        }
        // IDF waits 10 us before the stop; 1000 spins at 40 MHz is at least that
        for i in 0..1000u32 {
            core::hint::black_box(i);
        }
        wr(ANA_CONF0, (rd(ANA_CONF0) & !BBPLL_STOP_FORCE_LOW) | BBPLL_STOP_FORCE_HIGH);
        Ok(())
    }
}

/// The analog side as IDF's rtc_clk_init (and bootloader_hardware_init before it) prepares it, before the regulator
/// step and any clock change: the I2C master's clock ungated in the PMU's active state (the ICG preinit), its clock
/// enabled with the 160 MHz source selected (`CLK_I2C_MST_EN`, `CLK_I2C_MST_SEL_160M`, as IDF and esp-hal set them
/// unconditionally), and the digital regulator's ENIF_RTC_DREG / ENIF_DIG_DREG set (`I2C_DIG_REG` reg 5 and 7, bit 7).
/// Bench 2026-12-07: without these the BBPLL calibration timed out.
pub fn analog_init() -> Result<(), ClockError> {
    // SAFETY: the registers listed above, in IDF's order; nothing else uses them while the stage runs.
    unsafe {
        icg_preinit();
        wr(MODEM_LPCON_CLK_CONF, rd(MODEM_LPCON_CLK_CONF) | CLK_I2C_MST_EN);
        wr(MODEM_LPCON_I2C_MST_CLK_CONF, rd(MODEM_LPCON_I2C_MST_CLK_CONF) | I2C_MST_SEL_160M);
        for w in cc::DIG_REG_ENIF {
            regi2c_write(DIG_REG, w)?;
        }
    }
    Ok(())
}

/// The analog I2C master's clock ungated in the PMU's active state, applied at once. Only the modem ICG fields change.
unsafe fn icg_preinit() {
    // SAFETY: PMU and MODEM_LPCON/MODEM_SYSCON clock-gating registers, as IDF's rtc_clk_init writes them first.
    unsafe {
        wr(PMU_HP_ACTIVE_ICG_MODEM, cc::icg_modem_code(rd(PMU_HP_ACTIVE_ICG_MODEM)));
        wr(MODEM_SYSCON_CLK_CONF_POWER_ST, cc::syscon_power_st(rd(MODEM_SYSCON_CLK_CONF_POWER_ST)));
        wr(MODEM_LPCON_CLK_CONF_POWER_ST, cc::lpcon_power_st(rd(MODEM_LPCON_CLK_CONF_POWER_ST)));
        wr(PMU_IMM_MODEM_ICG, UPDATE_DIG_ICG_MODEM_EN);
        wr(PMU_IMM_SLEEP_SYSCLK, UPDATE_DIG_ICG_SWITCH);
    }
}

/// One masked regi2c write to the BBPLL block (IDF regi2c_impl.c `_regi2c_impl_write_mask`): select the block, read
/// the register, merge the field, write it back, read it back (boot_core::c6clock::regi2c_field_ok).
unsafe fn regi2c_write(b: Block, w: RegI2cWrite) -> Result<(), ClockError> {
    // SAFETY: the analog I2C master registers; analog_init enabled its clock.
    unsafe {
        let ctrl = I2C0_CTRL + if rd(ANA_CONF2) & b.mst_sel != 0 { 0 } else { 4 };
        wr(ANA_CONF1, 0x00FF_FFFF & !b.rd_bit);
        let busy = ClockError::RegI2c { block: b.id, reg: w.reg };
        idle(ctrl).ok_or(busy)?;
        wr(ctrl, cc::regi2c_ctrl(b.id, w.reg, None));
        idle(ctrl).ok_or(busy)?;
        let old = ((rd(ctrl) >> 16) & 0xFF) as u8;
        wr(ctrl, cc::regi2c_ctrl(b.id, w.reg, Some(cc::regi2c_merge(old, w))));
        idle(ctrl).ok_or(busy)?;
        wr(ctrl, cc::regi2c_ctrl(b.id, w.reg, None));
        idle(ctrl).ok_or(busy)?;
        let read = ((rd(ctrl) >> 16) & 0xFF) as u8;
        if cc::regi2c_field_ok(w, read) {
            Ok(())
        } else {
            Err(ClockError::Readback { block: b.id, reg: w.reg, read })
        }
    }
}

unsafe fn idle(ctrl: usize) -> Option<()> {
    for _ in 0..100_000 {
        // SAFETY: an analog I2C master control register, a read.
        if unsafe { rd(ctrl) } & REGI2C_BUSY == 0 {
            return Some(());
        }
    }
    None
}
