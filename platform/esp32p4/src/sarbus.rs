//! The analog register bus to the SAR ADC block (#773, #631): out of reset and powered, ONCE per boot. The temperature sensor
//! (`tsens`) and the noise source (`rng`) both need it; `PERIF_I2C_RSTB` is pulsed here and nowhere else, so whichever
//! comes second never resets the bus under the first (an ADC register write or a sensor reading in flight). Core 0 only,
//! like both users.
use crate::clock::delay_us;
use crate::mmio::modify32;
use core::sync::atomic::{AtomicBool, Ordering::*};

/// PMU_RF_PWC_REG: bit 26 PERIF_I2C_RSTB (analog register bus out of reset), bit 27 XPD_PERIF_I2C (powered).
const PMU_RF_PWC: usize = 0x5011_515C;
const PERIF_I2C_RSTB: u32 = 1 << 26;
const XPD_PERIF_I2C: u32 = 1 << 27;

static UP: AtomicBool = AtomicBool::new(false);

/// (Inlined into each caller: the kernel's resident copy is the sensor's, the noise source's is cold code.) Brings the bus up if this boot has not yet (reset mode, power, work mode: IDF's `regi2c_ctrl_ll_i2c_sar_periph_enable`).
#[inline(always)]
pub fn enable() {
    if UP.swap(true, AcqRel) {
        return;
    }
    // SAFETY: PMU register of this chip, RMW of the two bits named above, once per boot on core 0.
    unsafe {
        modify32(PMU_RF_PWC, PERIF_I2C_RSTB, 0);
        delay_us(1);
        modify32(PMU_RF_PWC, 0, XPD_PERIF_I2C);
        modify32(PMU_RF_PWC, 0, PERIF_I2C_RSTB);
    }
}
