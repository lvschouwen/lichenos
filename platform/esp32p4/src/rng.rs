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
/// LP_SYSTEM_REG_RNG_CFG_REG: bit 0 RNG_TIMER_EN (default 1), bit 9 RNG_SAR_ENABLE (default 0; neither IDF nor
/// `enable_source` sets it, `set_sar_enable` is for the bench), bits 28..16 RNG_SAR_DATA (see `sar3_debug`).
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

/// RNG_CFG bits 28..16 (RNG_SAR_DATA). Not a count of ADC1 samples: the TRM (v1.0, register 22.130) calls it "the analog
/// SAR3_CAP value, used for debugging RNG_SARADC sample count", a separate RNG-side SAR gated by RNG_SAR_ENABLE, which IDF
/// never sets on this revision. It stays 0 with the IDF bring-up and with bit 9 set (bench 12-10): a debug read for the
/// dump only, never a liveness signal.
pub fn sar3_debug() -> u16 {
    // SAFETY: a read of an LP system register, valid in M-mode.
    ((unsafe { read32(RNG_CFG) } >> 16) & 0x1FFF) as u16
}

/// The latest raw ADC1 result (17 bits: channel bits 16..13, code bits 12..0), the noise the RNG takes in.
pub fn sar_raw() -> u32 {
    // SAFETY: a read of the ADC's data status register, valid in M-mode once the ADC block is clocked.
    unsafe { read32(ADC_SAR1_DATA_STATUS) & 0x1_FFFF }
}

/// The channel a raw ADC1 result was converted on (bits 16..13).
pub const fn raw_channel(raw: u32) -> u32 {
    (raw >> 13) & 0xF
}

/// The channel IDF's pattern samples: reserved channel 10, an internal voltage ("SAR ADC using internal reference voltage
/// noise", IDF `random.rst`).
pub const SAR_CHANNEL: u32 = 10;

/// The data status reads 0 (channel bits only) on about 42 % of reads, in runs of 1..6, and a zero follows a zero far less
/// often than its share: a read-timing artefact, not a noise value (bench 12-10, 65,536 reads at the 14 us pace). The
/// kernel skips those reads and serves only non-zero codes; this many zeros in a row is an ADC that stopped converting.
pub const ZERO_RUN_CUTOFF: u16 = 41;
/// Non-zero codes the start-up check reads before the source is `Up`.
pub const STARTUP_CODES: u16 = 1024;

/// The ADC stopped converting on `SAR_CHANNEL` (sticky for the boot).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dead;

/// The kernel's liveness check on the raw ADC1 results: every result from `SAR_CHANNEL`, zero reads (the artefact) bounded,
/// and at start-up more than one distinct code. Not a statistical health test: those (SP 800-90B repetition count and
/// adaptive proportion, at the counted rate) run in the rng process on the codes it counts (`lichen-rng`), with one claim
/// and one set of cutoffs.
#[derive(Clone, Copy, Debug)]
pub struct Adc {
    zeros: u16,
    dead: bool,
}

impl Adc {
    pub const fn new() -> Self {
        Adc { zeros: 0, dead: false }
    }

    /// One raw result: `Ok(Some(code))` (bits 12..0, non-zero), `Ok(None)` for the zero artefact, `Err` once the ADC is dead.
    pub fn take(&mut self, raw: u32) -> Result<Option<u32>, Dead> {
        if self.dead || raw_channel(raw) != SAR_CHANNEL {
            self.dead = true;
            return Err(Dead);
        }
        let code = raw & 0x1FFF;
        if code != 0 {
            self.zeros = 0;
            return Ok(Some(code));
        }
        self.zeros += 1;
        if self.zeros >= ZERO_RUN_CUTOFF {
            self.dead = true;
            return Err(Dead);
        }
        Ok(None)
    }

    /// The next non-zero code from `read` (raw results), skipping the artefact; at most `ZERO_RUN_CUTOFF` reads per code.
    pub fn code(&mut self, mut read: impl FnMut() -> u32) -> Result<u32, Dead> {
        loop {
            if let Some(c) = self.take(read())? {
                return Ok(c);
            }
        }
    }

    pub const fn ok(&self) -> bool {
        !self.dead
    }

    /// Start-up check: `STARTUP_CODES` codes from `read` (raw results) on the channel, more than one distinct; the checker to
    /// keep using when they pass.
    pub fn startup(mut read: impl FnMut() -> u32) -> Option<Adc> {
        let mut a = Adc::new();
        let first = a.code(&mut read).ok()?;
        let mut varied = false;
        for _ in 1..STARTUP_CODES {
            varied |= a.code(&mut read).ok()? != first;
        }
        varied.then_some(a)
    }
}

impl Default for Adc {
    fn default() -> Self {
        Self::new()
    }
}

/// Bench only (`rng-dump`): set or clear RNG_SAR_ENABLE, which IDF leaves at its default 0.
///
/// # Safety
/// Core 0; a read-modify-write of one bit of RNG_CFG.
pub unsafe fn set_sar_enable(on: bool) {
    unsafe {
        if on {
            modify32(RNG_CFG, 0, RNG_SAR_ENABLE);
        } else {
            modify32(RNG_CFG, RNG_SAR_ENABLE, 0);
        }
    }
}

/// Bench only (`rng-dump`, #845): four words of the LP SRAM, right below `lpret`'s. A software system reset keeps them, an EN
/// reset or a power-off does not (#764).
const BENCH_STORE: usize = 0x5010_8000 + 32 * 1024 - 32;

pub fn bench_store() -> [u32; 4] {
    // SAFETY: four aligned words inside the LP SRAM, readable in M-mode.
    core::array::from_fn(|i| unsafe { read32(BENCH_STORE + 4 * i) })
}

pub fn set_bench_store(words: [u32; 4]) {
    for (i, w) in words.into_iter().enumerate() {
        // SAFETY: as `bench_store`; nothing else uses these words.
        unsafe { write32(BENCH_STORE + 4 * i, w) };
    }
}

/// Bench only (`rng-dump`): the registers that decide whether the ADC feeds the RNG, in a fixed order, for the log: RNG_CFG,
/// PMU CK_POWER, CLK_TO_HP, LP_ADC FORCE_WPD_SAR, ADC CTRL, CTRL2, ARB_CTRL, DMA_CONF, SAR1_PATT_TAB1, HP SOC_CLK_CTRL2,
/// PERI_CLK_CTRL22, PERI_CLK_CTRL23, LP_ADC MEAS1_MUX, MEAS1_CTRL2, LPPERI_CLK_EN. (The analog SAR registers are not read
/// back: a second user of the regi2c read path would cost the resident kernel an out-of-line copy of it.)
pub fn snapshot() -> [u32; 15] {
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
            read32(LPPERI_CLK_EN),
        ]
    }
}

/// The initial code another than IDF's, for the perturbation probe: far enough from 2166 that a landed write moves the level.
const PROBE_INITIAL_CODE: u32 = 1000;
/// Channel 10 at 0 dB instead of 12 dB.
const PROBE_PATTERN_0DB: u32 = 10 << 2;

unsafe fn set_initial_code(code: u32) {
    unsafe {
        i2c_write_mask(BLK_SAR, 1, 3, 0, (code >> 8) as u8);
        i2c_write_mask(BLK_SAR, 0, 7, 0, (code & 0xFF) as u8);
    }
}

unsafe fn set_pattern(val: u32) {
    unsafe {
        let mut tab = read32(ADC_SAR1_PATT_TAB1);
        for item in 0..4 {
            tab = patt_tab_set(tab, item, val);
        }
        write32(ADC_SAR1_PATT_TAB1, tab);
    }
}

/// Bench only: does the analog configuration land? Step 1 initial code 1000, 2 attenuation 0 dB (code back), 3 ENT 0
/// (attenuation back). If the codes do not move with a step, that analog-I2C write never reached the SAR.
///
/// # Safety
/// Core 0, after `enable_source`; `perturb_undo` puts IDF's values back.
pub unsafe fn perturb(step: u8) {
    unsafe {
        match step {
            1 => set_initial_code(PROBE_INITIAL_CODE),
            2 => {
                set_initial_code(SAR_INITIAL_CODE);
                set_pattern(PROBE_PATTERN_0DB);
            }
            3 => {
                set_pattern(PATTERN);
                i2c_write_mask(BLK_SAR, 9, 4, 4, 0);
            }
            _ => {}
        }
    }
}

/// Bench only: IDF's analog values again (initial code 2166, 12 dB, ENT 1).
///
/// # Safety
/// As `perturb`.
pub unsafe fn perturb_undo() {
    unsafe {
        set_initial_code(SAR_INITIAL_CODE);
        set_pattern(PATTERN);
        i2c_write_mask(BLK_SAR, 9, 4, 4, 1);
    }
}

/// `isolate` mask bits: the RNG's timer (RNG_CFG bit 0), RC_FAST's gate to the RNG (LPPERI_CK_EN_RNG, bit 16), the ADC1
/// conversion trigger (ADC CTRL2 timer_en, bit 24).
pub const ISO_TIMER: u8 = 1;
pub const ISO_RC_FAST: u8 = 2;
pub const ISO_ADC: u8 = 4;
/// All three on: the state `enable_source` leaves.
pub const ISO_ALL: u8 = 7;

/// The register writes for one `isolate` mask: (address, bit, on), in order.
pub const fn isolate_bits(mask: u8) -> [(usize, u32, bool); 3] {
    [
        (RNG_CFG, 1, mask & ISO_TIMER != 0),
        (LPPERI_CLK_EN, 1 << 16, mask & ISO_RC_FAST != 0),
        (ADC_CTRL2, 1 << 24, mask & ISO_ADC != 0),
    ]
}

/// Bench only: which noise input reaches RNG_DATA? Each source on or off by `mask`; TRM 36.4: with none, the register is
/// pseudo-random only. `isolate(ISO_ALL)` restores the bring-up's state.
///
/// # Safety
/// Core 0, after `enable_source`; single bits of RNG_CFG, LPPERI_CLK_EN and ADC CTRL2.
pub unsafe fn isolate(mask: u8) {
    unsafe {
        for (addr, bit, on) in isolate_bits(mask) {
            if on {
                modify32(addr, 0, bit);
            } else {
                modify32(addr, bit, 0);
            }
        }
    }
}

/// Bring the SAR ADC entropy source up (IDF `bootloader_random_enable`, same order). Core 0 only, once per boot, with the analog
/// I2C master clock running (the clock bring-up has it on).
///
/// # Safety
/// Core 0, outside any trap, once per boot, on a chip for which `supported(chip_major())` holds: it writes the HP clock/reset
/// block's ADC fields, the ADC and LP ADC controllers, the PMU's analog-I2C power bits and the SAR ADC's analog registers.
pub unsafe fn enable_source() {
    unsafe {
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
        set_initial_code(SAR_INITIAL_CODE);
        // pattern table: items 0..3 of ADC1's first register all channel 10 at 12 dB, one item long
        set_pattern(PATTERN);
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
}

/// One raw word of the RNG data register. The caller keeps `MIN_READ_INTERVAL_US` between reads.
///
/// # Safety
/// A read of an LP system register, valid in M-mode.
pub unsafe fn read_word() -> u32 {
    unsafe { read32(RNG_DATA) }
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

    /// Codes shaped like the bench's (12-10): channel 10, code 0 about 42 %, else 0xFA..0xFD; a small LCG picks them.
    fn bench_like(n: usize) -> impl Iterator<Item = u32> {
        let mut x: u32 = 12345;
        (0..n).map(move |_| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let r = (x >> 16) % 100;
            0x14000 | if r < 42 { 0 } else { 0xFA + (r % 4) }
        })
    }

    fn feed(codes: &mut impl Iterator<Item = u32>) -> impl FnMut() -> u32 + '_ {
        || codes.next().unwrap()
    }

    #[test]
    fn a_live_adc_passes_although_the_rng_sar_debug_field_stays_zero() {
        // the bench source: RNG_CFG 28..16 read 0 throughout, the codes varied; the old counter check called it dead
        let mut codes = bench_like(10 * STARTUP_CODES as usize + 100_000);
        let mut a = Adc::startup(feed(&mut codes)).expect("start-up passes");
        for _ in 0..50_000 {
            let c = a.code(feed(&mut codes)).unwrap();
            assert!((0xFA..=0xFD).contains(&c), "codes only, channel bits and zeros gone: {c:#x}");
        }
        assert!(a.ok());
    }

    #[test]
    fn a_dead_or_constant_adc_fails_the_start_up_check() {
        assert!(Adc::startup(|| 0).is_none(), "an unpowered or unclocked ADC: no channel");
        assert!(Adc::startup(|| 0x14000).is_none(), "converting, but only zeros");
        assert!(Adc::startup(|| 0x140FB).is_none(), "one constant code");
        // the zeros are a read artefact: 0, X, 0, X... is a constant code
        let mut i = 0u32;
        assert!(Adc::startup(|| {
            i += 1;
            if i.is_multiple_of(2) {
                0x14000
            } else {
                0x140FB
            }
        })
        .is_none());
    }

    #[test]
    fn zero_reads_are_skipped_up_to_the_cutoff_and_then_the_adc_is_dead_for_good() {
        let mut a = Adc::new();
        let mut reads = (1..ZERO_RUN_CUTOFF).map(|_| 0x14000).chain([0x140FA]);
        assert_eq!(a.code(|| reads.next().unwrap()), Ok(0xFA), "a run below the cutoff is skipped");
        let mut n = 0;
        assert_eq!(
            a.code(|| {
                n += 1;
                0x14000
            }),
            Err(Dead)
        );
        assert_eq!(n, ZERO_RUN_CUTOFF, "bounded: the cutoff-th zero ends it");
        assert_eq!(a.take(0x140FB), Err(Dead), "sticky");
        assert!(!a.ok());
    }

    #[test]
    fn a_result_from_another_channel_kills_the_source_at_once() {
        let mut a = Adc::new();
        assert_eq!(a.take(0x140FB), Ok(Some(0xFB)));
        assert_eq!(a.take(0x0_00FB), Err(Dead), "channel 0");
        assert_eq!(Adc::new().take(0x1_E000 | 0xFB), Err(Dead), "channel 15");
        assert_eq!(raw_channel(0x140FB), SAR_CHANNEL);
    }

    #[test]
    fn isolation_masks_name_each_source_once() {
        let all = isolate_bits(ISO_ALL);
        assert!(all.iter().all(|b| b.2));
        assert!(isolate_bits(0).iter().all(|b| !b.2));
        assert_eq!(isolate_bits(ISO_TIMER).map(|b| b.2), [true, false, false]);
        assert_eq!(isolate_bits(ISO_RC_FAST).map(|b| b.2), [false, true, false]);
        assert_eq!(isolate_bits(ISO_ADC).map(|b| b.2), [false, false, true]);
        assert_eq!(all[0], (RNG_CFG, 1, true));
        assert_eq!(all[1], (LPPERI_CLK_EN, 1 << 16, true));
        assert_eq!(all[2], (ADC_CTRL2, 1 << 24, true));
    }

    #[test]
    fn the_initial_code_splits_into_the_two_analog_registers_as_idf_does() {
        assert_eq!(SAR_INITIAL_CODE >> 8, 0x8);
        assert_eq!(SAR_INITIAL_CODE & 0xFF, 0x76);
    }
}
