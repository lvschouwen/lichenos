//! The hardware noise source (#773): the RNG data register and the SAR ADC entropy source that feeds it, brought up the way
//! ESP-IDF v6.1's `bootloader_random_enable` does for the ESP32-P4 (hw_ver1, chip revision below 3), because a native boot
//! inherits nothing from IDF: after reset the RNG register is a pseudo-random state, true noise reaches it only while the
//! SAR ADC runs (IDF `system/random.rst`). Facts only (register addresses, fields and values from the v1.0 headers); the
//! code is ours.
//!
//! The register at `RNG_DATA` is the LP system's (`LP_SYSTEM_REG_RNG_DATA_REG`). A chip revision with a separate TRNG block
//! (major 3 and up) has other registers: `chip_major` is read from the eFuses and `supported` accepts only the revision this
//! bring-up was bench-verified on, so any other chip fails closed instead of reading a state that is not noise.
//! Sampling pace: IDF characterised the source at about 75 kHz reads; the caller keeps at least `MIN_READ_INTERVAL_US`
//! between two reads.
use crate::clock::{i2c_write_mask, BLK_SAR};
use crate::mmio::{modify32, read32, write32};

/// LP_SYSTEM_REG_RNG_DATA_REG: DR_REG_LP_SYS_BASE (0x5011_0000) + 0x1a4.
pub const RNG_DATA: usize = 0x5011_01A4;
/// The least time between two reads of `RNG_DATA` (IDF waits 14 CPU cycles per MHz per byte read: 14 us).
pub const MIN_READ_INTERVAL_US: u32 = 14;
/// The one major chip revision this bring-up is verified on (the badge's P4 is rev 1.x).
pub const SUPPORTED_MAJOR: u8 = 1;

const EFUSE_RD_MAC_SYS_2: usize = 0x5012_D04C;
const ADC: usize = 0x500D_E000;
const ADC_CTRL: usize = ADC;
const ADC_CTRL2: usize = ADC + 0x04;
const ADC_SAR1_PATT_TAB1: usize = ADC + 0x18;
const HP_CLKRST: usize = 0x500E_6000;
const SOC_CLK_CTRL2: usize = HP_CLKRST + 0x1C;
const PERI_CLK_CTRL22: usize = HP_CLKRST + 0x9C;
const PERI_CLK_CTRL23: usize = HP_CLKRST + 0xA0;
const HP_RST_EN2: usize = HP_CLKRST + 0xC8;
const LP_ADC: usize = 0x5012_7000;
const LP_ADC_MEAS1_CTRL2: usize = LP_ADC + 0x0C;
const LP_ADC_MEAS1_MUX: usize = LP_ADC + 0x10;
const LPPERI_CLK_EN: usize = 0x5012_0000;
/// LP_SYSTEM_REG_RNG_CFG_REG: bit 9 RNG_SAR_ENABLE (default 0; neither IDF nor `enable_source` sets it, `set_sar_enable` is
/// for the bench), bits 28..16 RNG_SAR_DATA, "debug rng sar sample cnt": a counter of the ADC samples the RNG took in.
const RNG_CFG: usize = 0x5011_01C0;
const RNG_SAR_ENABLE: u32 = 1 << 9;
/// ADC_SAR1_DATA_STATUS_REG: the latest ADC1 conversion, bits 16..0 (the raw code, before the RNG's mixing).
const ADC_SAR1_DATA_STATUS: usize = ADC + 0x40;
const ADC_ARB_CTRL: usize = ADC + 0x38;
const ADC_DMA_CONF: usize = ADC + 0x60;
/// LP_ADC FORCE_WPD_SAR_REG: force_xpd_sar1 bits 1..0, force_xpd_sar2 bits 3..2 (3 = forced powered; `sar_ctrl_ll_set_power_mode(ON)`).
const LP_ADC_FORCE_WPD_SAR: usize = LP_ADC + 0x3C;
/// PMU_HP_SLEEP_LP_CK_POWER_REG bit 30 XPD_FOSC_CLK (RC_FAST oscillator on; IDF's rtc_clk_init keeps it "because RNG always
/// needs it") and LP_CLKRST CLK_TO_HP bit 31 ICG_HP_FOSC (its digital gate to the HP domain). Both default to 1.
const PMU_HP_SLEEP_LP_CK_POWER: usize = 0x5011_50AC;
const LP_CLKRST_CLK_TO_HP: usize = 0x5011_1028;

/// What IDF writes (bootloader_random_esp32p4.c): attenuation 12 dB (3), channel 10, initial code 2166 (0x876), the ADC
/// clock from XTAL undivided, SAR clock divider 15, a conversion every 100 controller clocks.
const PATTERN: u32 = 3 | (10 << 2);
const SAR_INITIAL_CODE: u32 = 2166;
const SAR_CLK_DIV: u32 = 15;
const TRIGGER_INTERVAL: u32 = 100;

/// The chip's major revision from `EFUSE_RD_MAC_SYS_2` (BLK1 bits 64..95): WAFER_VERSION_MAJOR_LO at bits 68..69,
/// WAFER_VERSION_MAJOR_HI at bit 87.
pub const fn major_from(word2: u32) -> u8 {
    (((word2 >> 23) & 1) << 2 | ((word2 >> 4) & 3)) as u8
}

/// Whether the bring-up below is verified for this major revision.
pub const fn supported(major: u8) -> bool {
    major == SUPPORTED_MAJOR
}

/// The pattern table register `old` with item `item` (0..=3 of one register) set to `val` (6 bits): item `n` sits at bits
/// `23 - 6n .. 18 - 6n`, as `adc_ll_digi_set_pattern_table` computes it.
pub const fn patt_tab_set(old: u32, item: u32, val: u32) -> u32 {
    let off = item * 6;
    (old & !(0x00FC_0000 >> off)) | (((val & 0x3F) << 18) >> off)
}

/// The chip's major revision, read from the eFuse read registers (a read: no eFuse is ever written).
pub fn chip_major() -> u8 {
    // SAFETY: a read of the eFuse controller's read-data register, valid in M-mode at any time after boot.
    major_from(unsafe { read32(EFUSE_RD_MAC_SYS_2) })
}

/// The RNG's own count of ADC samples taken in (RNG_CFG bits 28..16, wraps at 13 bits). `RNG_DATA` is post-processed, so its
/// statistics cannot show a dead ADC; this counter can: a live source's counter moves.
pub fn sar_counter() -> u16 {
    // SAFETY: a read of an LP system register, valid in M-mode.
    ((unsafe { read32(RNG_CFG) } >> 16) & 0x1FFF) as u16
}

/// The latest raw ADC1 code (17 bits), the value the RNG's noise comes from, for the bench's 90B estimation.
pub fn sar_raw() -> u32 {
    // SAFETY: a read of the ADC's data status register, valid in M-mode once the ADC block is clocked.
    unsafe { read32(ADC_SAR1_DATA_STATUS) & 0x1_FFFF }
}

/// Whether the counter moved between two reads (any change; it wraps).
pub const fn advanced(before: u16, after: u16) -> bool {
    before != after
}

/// The shortest window over which the counter is judged, in microseconds: long enough for several ADC samples at the
/// configured trigger rate, short enough that a source that died is caught within a couple of seed batches.
pub const LIVENESS_WINDOW_US: u64 = 1_000;

/// Judges the sample counter over rolling windows of at least `LIVENESS_WINDOW_US`.
#[derive(Clone, Copy, Debug)]
pub struct Liveness {
    count: u16,
    at_us: u64,
}

impl Liveness {
    pub const fn new() -> Self {
        Liveness { count: 0, at_us: 0 }
    }

    /// Start a window now (the counter read `count` at `now_us`).
    pub fn arm(&mut self, count: u16, now_us: u64) {
        *self = Liveness { count, at_us: now_us };
    }

    /// The counter read `count` at `now_us`: inside the current window nothing can be said yet (true: the last verdict
    /// stands); at the window's end the counter must have moved (false when it has not), and a new window starts.
    pub fn judge(&mut self, count: u16, now_us: u64) -> bool {
        if now_us.saturating_sub(self.at_us) < LIVENESS_WINDOW_US {
            return true;
        }
        let ok = advanced(self.count, count);
        self.arm(count, now_us);
        ok
    }
}

impl Default for Liveness {
    fn default() -> Self {
        Self::new()
    }
}

/// Bench only (`rng-dump`): set or clear RNG_SAR_ENABLE, which IDF leaves at its default 0.
///
/// # Safety
/// Core 0; a read-modify-write of one bit of RNG_CFG.
pub unsafe fn set_sar_enable(on: bool) {
    if on {
        modify32(RNG_CFG, 0, RNG_SAR_ENABLE);
    } else {
        modify32(RNG_CFG, RNG_SAR_ENABLE, 0);
    }
}

/// Bench only (`rng-dump`): the registers that decide whether the ADC feeds the RNG, in a fixed order, for the log: RNG_CFG,
/// PMU CK_POWER, CLK_TO_HP, LP_ADC FORCE_WPD_SAR, ADC CTRL, CTRL2, ARB_CTRL, DMA_CONF, SAR1_PATT_TAB1, HP SOC_CLK_CTRL2,
/// PERI_CLK_CTRL22, PERI_CLK_CTRL23, LP_ADC MEAS1_MUX, MEAS1_CTRL2. (The analog SAR registers are not read back: a second user
/// of the regi2c read path would cost the resident kernel an out-of-line copy of it.)
pub fn snapshot() -> [u32; 14] {
    // SAFETY: reads of registers of this chip, valid in M-mode once the blocks are clocked.
    unsafe {
        [
            read32(RNG_CFG),
            read32(PMU_HP_SLEEP_LP_CK_POWER),
            read32(LP_CLKRST_CLK_TO_HP),
            read32(LP_ADC_FORCE_WPD_SAR),
            read32(ADC_CTRL),
            read32(ADC_CTRL2),
            read32(ADC_ARB_CTRL),
            read32(ADC_DMA_CONF),
            read32(ADC_SAR1_PATT_TAB1),
            read32(SOC_CLK_CTRL2),
            read32(PERI_CLK_CTRL22),
            read32(PERI_CLK_CTRL23),
            read32(LP_ADC_MEAS1_MUX),
            read32(LP_ADC_MEAS1_CTRL2),
        ]
    }
}

/// Bench only: experiment `step` (cumulative; `probe_undo` clears them): 1 RNG_SAR_ENABLE, 2 the ADC's DMA output enable, 3
/// the ADC arbiter forced to the APB side and granted. None of them is in IDF's sequence: they are what could connect the ADC
/// to the RNG if the IDF sequence alone does not.
///
/// # Safety
/// Core 0; read-modify-writes of single bits of RNG_CFG, ADC DMA_CONF and ARB_CTRL.
pub unsafe fn probe_step(step: u8) {
    match step {
        1 => modify32(RNG_CFG, 0, RNG_SAR_ENABLE),
        2 => modify32(ADC_DMA_CONF, 0, 1 << 31),
        3 => modify32(ADC_ARB_CTRL, 0, (1 << 5) | (1 << 2)),
        _ => {}
    }
}

/// Bench only: put back what `probe_step` changed.
///
/// # Safety
/// As `probe_step`.
pub unsafe fn probe_undo() {
    modify32(RNG_CFG, RNG_SAR_ENABLE, 0);
    modify32(ADC_DMA_CONF, 1 << 31, 0);
    modify32(ADC_ARB_CTRL, (1 << 5) | (1 << 2), 0);
}

/// Bring the SAR ADC entropy source up (IDF `bootloader_random_enable`, same order). Core 0 only, once per boot, with the analog
/// I2C master clock running (the clock bring-up has it on).
///
/// # Safety
/// Core 0, outside any trap, once per boot, on a chip for which `supported(chip_major())` holds: it writes the HP clock/reset
/// block's ADC fields, the ADC and LP ADC controllers, the PMU's analog-I2C power bits and the SAR ADC's analog registers.
pub unsafe fn enable_source() {
    // reset the ADC block, then clock it: the bus clock and the controller clock
    modify32(HP_RST_EN2, 0, 1 << 10);
    modify32(HP_RST_EN2, 1 << 10, 0);
    modify32(SOC_CLK_CTRL2, 0, 1 << 5);
    modify32(PERI_CLK_CTRL23, 0, 1);
    // the controller's clock from XTAL (source 0), gated on, and its divider 0 / 0 / 0 (`adc_ll_digi_controller_clk_div`)
    modify32(PERI_CLK_CTRL22, 0x3 << 30, 0);
    modify32(ADC_CTRL, 0, 1 << 5);
    modify32(PERI_CLK_CTRL23, (0xFF << 1) | (0xFF << 9) | (0xFF << 17), 0);
    // IDF parity with the app path (`sar_ctrl_ll_set_power_mode(ON)` after `regi2c_saradc_enable`): the LP side's force-power-up of
    // both SARs; and RC_FAST, the RNG's secondary source and (per rtc_clk_init) a clock the RNG needs, explicitly on.
    modify32(LP_ADC_FORCE_WPD_SAR, 0xF, 0xF);
    modify32(PMU_HP_SLEEP_LP_CK_POWER, 0, 1 << 30);
    modify32(LP_CLKRST_CLK_TO_HP, 0, 1 << 31);
    // the analog I2C bus to the SAR ADC (`regi2c_ctrl_ll_i2c_sar_periph_enable`): once per boot, shared with the temperature sensor
    crate::sarbus::enable();
    // the analog I2C master's clock (ANALOG_CLOCK_ENABLE)
    modify32(LPPERI_CLK_EN, 0, 1 << 27);
    // SAR ADC analog side: DTEST 0, ENT 1 (adc_ll_regi2c_init), then the initial code (high nibble, low byte)
    i2c_write_mask(BLK_SAR, 9, 3, 0, 0);
    i2c_write_mask(BLK_SAR, 9, 4, 4, 1);
    i2c_write_mask(BLK_SAR, 1, 3, 0, (SAR_INITIAL_CODE >> 8) as u8);
    i2c_write_mask(BLK_SAR, 0, 7, 0, (SAR_INITIAL_CODE & 0xFF) as u8);
    // pattern table: items 0..3 of ADC1's first register all channel 10 at 12 dB, one item long
    let mut tab = read32(ADC_SAR1_PATT_TAB1);
    for item in 0..4 {
        tab = patt_tab_set(tab, item, PATTERN);
    }
    write32(ADC_SAR1_PATT_TAB1, tab);
    modify32(ADC_CTRL, 0xF << 14, 0); // sar1_patt_len = 1 - 1
                                      // the digital controller drives ADC1 (`adc_ll_set_controller(DIG)`), powered on by software
    modify32(LP_ADC_MEAS1_MUX, 0, 1 << 31);
    modify32(LP_ADC_MEAS1_CTRL2, 0, (1 << 18) | (1 << 31));
    modify32(ADC_CTRL, 0x3 << 26, (1 << 5) | (0x3 << 26));
    modify32(ADC_CTRL, 0xFF << 6, SAR_CLK_DIV << 6);
    // free-running trigger: a conversion every `TRIGGER_INTERVAL` clocks
    modify32(ADC_CTRL2, 0xFFF << 12, TRIGGER_INTERVAL << 12);
    modify32(ADC_CTRL2, 0, (1 << 11) | (1 << 24));
}

/// One raw word of the RNG data register. The caller keeps `MIN_READ_INTERVAL_US` between reads.
///
/// # Safety
/// A read of an LP system register, valid in M-mode.
pub unsafe fn read_word() -> u32 {
    read32(RNG_DATA)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_major_revision_is_lo_bits_4_5_and_hi_bit_23_of_the_third_word() {
        assert_eq!(major_from(0), 0);
        assert_eq!(major_from(0x10), 1);
        assert_eq!(major_from(0x20), 2);
        assert_eq!(major_from(0x30), 3);
        assert_eq!(major_from(1 << 23), 4);
        // minor (bits 0..3), package (20..22) and the other bits do not move it
        assert_eq!(major_from(0x0F | (7 << 20) | 0x10), 1);
        assert_eq!(major_from(0x1F | (0xFF00_0000 & !(1 << 23))), 1);
    }

    #[test]
    fn only_the_verified_revision_is_supported() {
        assert!(supported(1));
        assert!([0u8, 2, 3, 4, 255].iter().all(|&m| !supported(m)));
    }

    #[test]
    fn the_pattern_table_items_land_where_idf_puts_them() {
        let v = PATTERN;
        assert_eq!(v, 0x2B);
        // item 0 at bits 23..18, then 17..12, 11..6, 5..0
        assert_eq!(patt_tab_set(0, 0, v), 0x2B << 18);
        assert_eq!(patt_tab_set(0, 1, v), 0x2B << 12);
        assert_eq!(patt_tab_set(0, 2, v), 0x2B << 6);
        assert_eq!(patt_tab_set(0, 3, v), 0x2B);
        let all = (0..4).fold(0, |t, i| patt_tab_set(t, i, v));
        assert_eq!(all, (0x2B << 18) | (0x2B << 12) | (0x2B << 6) | 0x2B);
        // old contents of the other items stay, the item's own old bits go
        assert_eq!(patt_tab_set(0x00FF_FFFF, 1, 0), 0x00FF_FFFF & !(0x3F << 12));
        assert_eq!(patt_tab_set(0xFF00_0000, 0, v) >> 24, 0xFF, "bits above the table are not touched");
    }

    #[test]
    fn a_counter_that_stays_put_is_a_dead_source() {
        assert!(!advanced(5, 5));
        assert!(advanced(5, 6));
        assert!(advanced(0x1FFF, 0), "a wrap is movement");
    }

    #[test]
    fn the_counter_is_judged_per_window_not_per_batch() {
        let mut l = Liveness::new();
        l.arm(100, 0);
        assert!(l.judge(100, 10), "inside the window: no verdict yet, the last one stands");
        assert!(l.judge(100, LIVENESS_WINDOW_US - 1));
        assert!(!l.judge(100, LIVENESS_WINDOW_US), "a full window with no movement: dead");
        // the window restarts at the verdict
        assert!(l.judge(100, LIVENESS_WINDOW_US + 5));
        assert!(l.judge(107, 2 * LIVENESS_WINDOW_US), "moved: alive");
        assert!(!l.judge(107, 3 * LIVENESS_WINDOW_US));
    }

    #[test]
    fn the_initial_code_splits_into_the_two_analog_registers_as_idf_does() {
        assert_eq!(SAR_INITIAL_CODE >> 8, 0x8);
        assert_eq!(SAR_INITIAL_CODE & 0xFF, 0x76);
    }
}
