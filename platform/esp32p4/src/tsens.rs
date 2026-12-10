//! LP_TSENS, the P4's temperature sensor (#631): power-up, range select through the SAR-ADC analog register, one raw
//! byte out. The conversion and the range rule are `lichen_kcore::tsens` (host-tested); this file is the registers.
//!
//! Sequence (the order the ESP-IDF v6.1 driver uses, written from the register headers and the TRM): the analog
//! register bus for the SAR block comes out of reset (`PMU_RF_PWC` bits 26/27), the sensor's bus clock is on and its
//! module reset pulsed (`LPPERI`), power-up and sampling are set, the range register takes the default range, and the
//! output is valid after `SETTLE_US` (300). The analog I2C master's own clock is the one `clock::init` brings up.
//! eFuse: one read register (the calibration word); nothing here writes the eFuse block.
use crate::clock::{delay_us, i2c_write_mask, BLK_SAR};
use crate::mmio::{modify32, read32};

const LPPERI_CLK_EN: usize = 0x5012_0000;
const LPPERI_RESET_EN: usize = 0x5012_0008;
const CK_EN_LP_TSENS: u32 = 1 << 17;
const RST_EN_LP_TSENS: u32 = 1 << 18;
/// PMU_RF_PWC_REG: bit 26 PERIF_I2C_RSTB (analog register bus out of reset), bit 27 XPD_PERIF_I2C (powered).
const PMU_RF_PWC: usize = 0x5011_515C;
const PERIF_I2C_RSTB: u32 = 1 << 26;
const XPD_PERIF_I2C: u32 = 1 << 27;
const TSENS: usize = 0x5012_F000;
const CTRL: usize = TSENS;
const WAKEUP_CTRL: usize = TSENS + 0x24;
/// CTRL: OUT [7:0], SAMPLE_EN bit 9, POWER_UP bit 22. WAKEUP_CTRL: WAKEUP_EN bit 30 (enables the sampler, no interrupt).
const OUT_MASK: u32 = 0xFF;
const SAMPLE_EN: u32 = 1 << 9;
const POWER_UP: u32 = 1 << 22;
const WAKEUP_EN: u32 = 1 << 30;
/// RD_SYS_PART2_DATA3 (eFuse block 10): TEMPERATURE_SENSOR in bits 8..0.
const EFUSE_CALIB: usize = 0x5012_D168;
/// I2C_SARADC_TSENS_DAC: analog register 6, bits 3..0.
const TSENS_DAC_REG: u8 = 6;

/// Powers the sensor and selects `range_reg`. The first `raw()` is valid `SETTLE_US` after this returns.
pub fn init(range_reg: u8) {
    // SAFETY: LP/PMU registers of this chip written in the driver's order; nothing else in the kernel uses the
    // analog register bus after `clock::init`, and this runs on core 0 only.
    unsafe {
        modify32(PMU_RF_PWC, PERIF_I2C_RSTB, 0);
        delay_us(1);
        modify32(PMU_RF_PWC, 0, XPD_PERIF_I2C);
        modify32(PMU_RF_PWC, 0, PERIF_I2C_RSTB);
        modify32(LPPERI_CLK_EN, 0, CK_EN_LP_TSENS);
        modify32(LPPERI_RESET_EN, 0, RST_EN_LP_TSENS);
        modify32(LPPERI_RESET_EN, RST_EN_LP_TSENS, 0);
        modify32(CTRL, 0, POWER_UP);
        set_range(range_reg);
        modify32(WAKEUP_CTRL, 0, WAKEUP_EN);
        modify32(CTRL, 0, SAMPLE_EN);
    }
}

/// Selects the analog range (`lichen_kcore::tsens::Range::reg`); the output settles after `SETTLE_US`.
pub fn set_range(reg: u8) {
    // SAFETY: the analog register write of the driver's `set_range`, on the bus `init` released.
    unsafe { i2c_write_mask(BLK_SAR, TSENS_DAC_REG, 3, 0, reg) }
}

/// The sensor's output byte.
pub fn raw() -> u8 {
    // SAFETY: a read of LP_TSENS CTRL, no side effects.
    (unsafe { read32(CTRL) } & OUT_MASK) as u8
}

/// The eFuse calibration word (nine bits: magnitude 7..0, sign bit 8). A read; the eFuse block is never written.
pub fn calibration_word() -> u32 {
    // SAFETY: a read of an eFuse read register, no side effects.
    unsafe { read32(EFUSE_CALIB) & 0x1FF }
}

/// Waits for the sensor to settle after `init` or `set_range`.
pub fn settle() {
    delay_us(lichen_kcore::tsens::SETTLE_US);
}
