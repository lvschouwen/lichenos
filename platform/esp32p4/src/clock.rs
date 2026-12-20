//! CPU clock to 360 MHz on the ESP32-P4 rev 1.0 exactly as ESP-IDF v6.1 does it (#645). No kernel state: `mmio`, the
//! register accesses below, a few ROM calls and a logger callback.
//!
//! Sources (ESP-IDF v6.1, `~/esp/esp-idf-v6.1-head/components`, REV_LESS_V3 build as v2):
//! - `bootloader_support/src/esp32p4/bootloader_esp32p4.c: bootloader_hardware_init()` (analog I2C clock, 1.1 V bias)
//! - `esp_hw_support/port/esp32p4/rtc_clk_init.c: rtc_clk_init()` (digital regulators, dbias from eFuse, DCDC)
//! - `esp_hw_support/port/esp32p4/pmu_param.c: get_act_hp_dbias() / get_act_lp_dbias()` (eFuse calibration)
//! - `esp_hw_support/port/esp32p4/rtc_clk.c: rtc_clk_cpu_freq_set_config()` and `rtc_clk_cpu_freq_to_cpll_mhz()` (CPLL 360 MHz,
//!   CPU div 1, MEM div 2, SYS div 1, APB div 2) with `esp_hal_clock/esp32p4/include/hal/clk_tree_ll.h`
//!
//! The register words were recorded by running IDF's own `clk_ll_*` and `pmu_ll_*` on a host (see psram/regs.rs).
//! Left out on purpose: the RC_FAST / RC_SLOW / RC32K calibration writes of rtc_clk_init (they tune the slow clocks, not the
//! CPU) and the flash MSPI clock (bootloader_init_mspi_clock): v3 does not touch flash.
//! eFuse: three read registers, `rd_mac_sys_2` (block version), `rd_mac_sys_4` (active HP/LP dbias) and `rd_mac_sys_5` (PVT dbias gap); no write, no trigger.
use crate::mmio::{modify32, read32, write32};
use crate::psram::clockmath::{dbias, dbias_calibrated};
use crate::psram::pmutab::{self, Op};
use crate::psram::systimer;
use crate::uart;
use core::fmt::Arguments;

pub type Log<'a> = &'a mut dyn FnMut(Arguments);

const EFUSE_RD_MAC_SYS_2: usize = 0x5012_D000 + 0x4C;
const EFUSE_RD_MAC_SYS_4: usize = 0x5012_D000 + 0x54;
const EFUSE_RD_MAC_SYS_5: usize = 0x5012_D000 + 0x58;

const PMU: usize = 0x5011_5000;
const PMU_HP_ACTIVE_REG0: usize = PMU + 0x28; // regulator0: xpd bit 18, dbias_sel bit 14, hp_dbias_vol [13:9], dbias [31:27]
const PMU_LP_ACTIVE_REG0: usize = PMU + 0x9C; // dbias [31:27]
const PMU_HP_ACTIVE_BIAS: usize = PMU + 0x18; // dcm_vset [22:18]
const PMU_DCDC_SWITCH: usize = PMU + 0x10C; // force_pu [1], force_pd [0]
const PMU_DCM_CTRL: usize = PMU + 0x204; // on_req bit 0, done_force bit 7
const PMU_IMM_HP_CK_POWER: usize = PMU + 0xCC;
const LP_CLKRST_HP_CLK_CTRL: usize = 0x5011_1040; // hp_root_clk_src_sel [1:0]
const HP_CLKRST: usize = 0x500E_6000;
const ROOT0: usize = HP_CLKRST + 0x04; // cpu div [4:0 + numerator/denominator], update bit 4
const ROOT1: usize = HP_CLKRST + 0x08; // mem div [7:0], sys div [31:24]
const ROOT2: usize = HP_CLKRST + 0x0C; // apb div [23:16]
const ANA_PLL_CTRL0: usize = HP_CLKRST + 0xBC; // cpu_pll_cal_end bit 2, cpu_pll_cal_stop bit 3
const LPPERI_CLK_EN: usize = 0x5012_0000;
const ANA_MST: usize = 0x5012_4000;
const I2C0_CTRL: usize = ANA_MST;
const ANA_CONF1: usize = ANA_MST + 0x1C;
const ANA_CONF2: usize = ANA_MST + 0x20;
const CLK160M: usize = ANA_MST + 0x34;
const UART0: usize = 0x500C_A000;

const ROM_DELAY_US: usize = 0x4FC0_003C;
const ROM_UPDATE_CPU_FREQ: usize = 0x4FC0_0044; // ets_update_cpu_frequency(mhz)
const HP_DBIAS_DEFAULT: u32 = 24; // pmu_param.h HP_CALI_ACTIVE_DBIAS_DEFAULT
const LP_DBIAS_DEFAULT: u32 = 29; // LP_CALI_ACTIVE_DBIAS_DEFAULT
const DCM_VSET_DEFAULT: u32 = 27; // HP_CALI_ACTIVE_DCM_VSET_DEFAULT

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Error {
    /// The CPLL calibration did not finish.
    CpllCalibration,
    /// The eFuse PVT gap field is outside the range IDF accepts.
    PvtGap,
}

pub(crate) fn delay_us(us: u32) {
    // SAFETY: ROM ets_delay_us.
    let f: extern "C" fn(u32) = unsafe { core::mem::transmute(ROM_DELAY_US) };
    f(us)
}

// ---- the analog I2C master (regi2c), three blocks ----------------------------------------------------------------
const BLK_BIAS: (u8, u32) = (0x6A, 1 << 12);
const BLK_DIG: (u8, u32) = (0x6D, 1 << 10);
const BLK_CPLL: (u8, u32) = (0x67, 1 << 11);
/// The SAR-ADC / temperature-sensor block (`I2C_SAR_ADC` 0x69, select bit 7 of ANA_CONF2).
pub(crate) const BLK_SAR: (u8, u32) = (0x69, 1 << 7);

unsafe fn i2c_wait() {
    unsafe { while read32(I2C0_CTRL) & (1 << 25) != 0 {} }
}
unsafe fn i2c_select(blk: (u8, u32)) {
    unsafe {
        modify32(ANA_CONF2, 0x00FF_FFFF, 0);
        modify32(ANA_CONF1, 0x00FF_FFFF, 0);
        modify32(ANA_CONF2, 0, blk.1);
    }
}
unsafe fn i2c_read(blk: (u8, u32), reg: u8) -> u8 {
    unsafe {
        i2c_select(blk);
        i2c_wait();
        write32(I2C0_CTRL, blk.0 as u32 | ((reg as u32) << 8));
        i2c_wait();
        ((read32(I2C0_CTRL) >> 16) & 0xFF) as u8
    }
}
unsafe fn i2c_write(blk: (u8, u32), reg: u8, data: u8) {
    unsafe {
        i2c_select(blk);
        i2c_wait();
        write32(I2C0_CTRL, blk.0 as u32 | ((reg as u32) << 8) | (1 << 24) | ((data as u32) << 16));
        i2c_wait();
    }
}
/// `REGI2C_WRITE_MASK(block, reg, msb, lsb, data)`
pub(crate) unsafe fn i2c_write_mask(blk: (u8, u32), reg: u8, msb: u32, lsb: u32, data: u8) {
    unsafe {
        let cur = i2c_read(blk, reg) as u32;
        let width = msb - lsb + 1;
        let mask = ((1u32 << width) - 1) << lsb;
        let v = (cur & !mask) | (((data as u32) << lsb) & mask);
        i2c_write(blk, reg, v as u8);
    }
}

unsafe fn put(log: Log, what: &str, addr: usize, mask: u32, val: u32) {
    unsafe {
        let before = read32(addr);
        log(format_args!(
            "clk: {what}: {addr:#010x} mask {mask:#010x} val {val:#010x} (IDF writes the same; was {before:#010x})"
        ));
        uart::drain();
        modify32(addr, mask, val);
    }
}

/// CPU MHz measured with mcycle against the SYSTIMER (16 MHz, XTAL-derived) over about 1 ms; `None` if the timer does not answer
/// or does not advance within a bounded number of polls.
pub fn measure_mhz() -> Option<u32> {
    // SAFETY: mcycle CSR read (the SYSTIMER access is in `systimer`).
    unsafe {
        let (c0, t0) = (read_mcycle(), systimer::now_ticks()?);
        let (mut c, mut t) = (c0, t0);
        for _ in 0..20_000_000u32 {
            c = read_mcycle();
            t = systimer::now_ticks()?;
            if systimer::elapsed(t0, t) >= 16_000 {
                break;
            }
        }
        let (dc, dt) = (c.wrapping_sub(c0), systimer::elapsed(t0, t));
        if dt < 16_000 {
            None
        } else {
            Some(crate::psram::clockmath::mhz_from_systimer(dc, dt as u32))
        }
    }
}
#[cfg(target_arch = "riscv32")]
#[inline(always)]
unsafe fn read_mcycle() -> u32 {
    unsafe {
        let v: u32;
        core::arch::asm!("csrr {}, mcycle", out(reg) v);
        v
    }
}
/// Host builds (the platform crate's unit tests) have no mcycle.
#[cfg(not(target_arch = "riscv32"))]
unsafe fn read_mcycle() -> u32 {
    0
}

unsafe fn run_op(log: Log, op: &Op) {
    unsafe {
        match *op {
            Op::Bits(a, m, v) => put(log, "pvt", a, m, v),
            Op::Set(a, m) => put(log, "pvt set", a, m, m),
            Op::Clear(a, m) => put(log, "pvt clear", a, m, 0),
            Op::DelayUs(us) => {
                log(format_args!("clk: delay {us} us"));
                delay_us(us);
            }
        }
    }
}

/// Print the state a hang or brownout would leave: dividers, source, regulators, DCDC.
pub fn state(log: Log) {
    // SAFETY: reads only.
    unsafe {
        log(format_args!(
            "clk: state src={:#x} root0={:#010x} root1={:#010x} root2={:#010x} hp_reg0={:#010x} lp_reg0={:#010x} dcm_ctrl={:#010x} dcdc_sw={:#x} dcm_vset_reg={:#010x} uart0_clkdiv={:#x}",
            read32(LP_CLKRST_HP_CLK_CTRL) & 3,
            read32(ROOT0),
            read32(ROOT1),
            read32(ROOT2),
            read32(PMU_HP_ACTIVE_REG0),
            read32(PMU_LP_ACTIVE_REG0),
            read32(PMU_DCM_CTRL),
            read32(PMU_DCDC_SWITCH),
            read32(PMU_HP_ACTIVE_BIAS),
            read32(UART0 + 0x14)
        ));
    }
}

/// Bring the CPU to 360 MHz. Returns the measured cycles-per-timer-tick ratio before and after (both `None` if the timer
/// does not count).
///
/// # Safety
/// Changes the core supply (HP/LP regulator bias, DCDC) and the CPU clock tree; RAM-only bring-up on the boot hart with
/// nothing else running. Stop and report on a hang or brownout; do not retry blindly.
pub unsafe fn cpu_to_360(log: Log) -> Result<(Option<u32>, Option<u32>), Error> {
    unsafe { cpu_to(log, CpuClock::Mhz360) }
}

/// CPU clock targets. 400 MHz exists only with the `bench-experiments` feature (rev 1.0 maximum is 360).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuClock {
    Mhz360,
    #[cfg(feature = "bench-experiments")]
    Mhz400,
}
impl CpuClock {
    pub const fn mhz(self) -> u32 {
        match self {
            CpuClock::Mhz360 => 360,
            #[cfg(feature = "bench-experiments")]
            CpuClock::Mhz400 => 400,
        }
    }
    /// `clk_ll_cpll_set_config` divider register, rev >= 1.
    const fn cpll_div(self) -> u8 {
        match self {
            CpuClock::Mhz360 => 9,
            #[cfg(feature = "bench-experiments")]
            CpuClock::Mhz400 => 10,
        }
    }
}

/// Experiment (#645, owner decision): the bring-up at a chosen target, 400 MHz being the values IDF uses on rev 3.x (CPLL div
/// register 10, CPU div 1, MEM div 2, APB div 2, same dbias and DCDC). IDF has no 400 MHz setting for rev < 3, and the kernel
/// default stays 360. Only with the `bench-experiments` feature.
///
/// # Safety
/// As `cpu_to_360`.
#[cfg(feature = "bench-experiments")]
pub unsafe fn cpu_to_mhz(log: Log, target: CpuClock) -> Result<(Option<u32>, Option<u32>), Error> {
    unsafe { cpu_to(log, target) }
}

unsafe fn cpu_to(log: Log, target: CpuClock) -> Result<(Option<u32>, Option<u32>), Error> {
    unsafe {
        let mhz = target.mhz();
        let cpll_div = target.cpll_div();
        state(log);
        let before = measure_mhz();
        log(format_args!("clk: before: measured {before:?} MHz"));

        // bootloader_hardware_init(): analog I2C master clock, 160 MHz source, 1.1 V bias
        modify32(LPPERI_CLK_EN, 0, 1 << 27);
        modify32(CLK160M, 0, 1);
        log(format_args!("clk: regi2c BIAS DREG_1P1 [7:4] = 10, DREG_1P1_PVT [3:0] = 10 (bootloader_hardware_init)"));
        i2c_write_mask(BLK_BIAS, 0, 7, 4, 10);
        i2c_write_mask(BLK_BIAS, 1, 3, 0, 10);

        // rtc_clk_init(): digital regulators handed to the PMU, bias forces released
        log(format_args!("clk: regi2c DIG_REG force RTC/DIG dreg = 1, xpd RTC/DIG reg = 0; BIAS or_force_xpd_* = 0"));
        i2c_write_mask(BLK_DIG, 10, 0, 0, 1);
        i2c_write_mask(BLK_DIG, 10, 1, 1, 1);
        i2c_write_mask(BLK_DIG, 13, 2, 2, 0);
        i2c_write_mask(BLK_DIG, 13, 3, 3, 0);
        i2c_write_mask(BLK_BIAS, 4, 0, 0, 0);
        i2c_write_mask(BLK_BIAS, 4, 1, 1, 0);
        i2c_write_mask(BLK_BIAS, 4, 2, 2, 0);
        i2c_write_mask(BLK_BIAS, 4, 3, 3, 0);

        // dbias from the eFuse calibration (read registers only)
        let rd2 = read32(EFUSE_RD_MAC_SYS_2);
        let blk = ((rd2 >> 11) & 3) * 100 + ((rd2 >> 8) & 7);
        let rd4 = read32(EFUSE_RD_MAC_SYS_4);
        let (hp_ef, lp_ef) = if dbias_calibrated(blk) { ((rd4 >> 16) & 0xF, (rd4 >> 20) & 0xF) } else { (0, 0) };
        let hp = dbias(hp_ef, 16, HP_DBIAS_DEFAULT);
        let lp = dbias(lp_ef, 20, LP_DBIAS_DEFAULT);
        log(format_args!(
            "clk: efuse blk_version={blk} active_hp_dbias={hp_ef} active_lp_dbias={lp_ef} -> hp dbias {hp}, lp dbias {lp} (defaults {HP_DBIAS_DEFAULT}/{LP_DBIAS_DEFAULT})"
        ));

        put(log, "hp active regulator xpd on", PMU_HP_ACTIVE_REG0, 1 << 18, 1 << 18);
        put(log, "hp active dbias", PMU_HP_ACTIVE_REG0, 0xF800_0000, hp << 27);
        put(log, "lp active dbias", PMU_LP_ACTIVE_REG0, 0xF800_0000, lp << 27);
        let pvt = (read32(PMU_HP_ACTIVE_REG0) >> 9) & 0x1F;
        let vset = if pvt > DCM_VSET_DEFAULT { pvt } else { DCM_VSET_DEFAULT };
        log(format_args!("clk: hp_dbias_vol read back {pvt} -> dcm_vset {vset}"));
        // DCDC on: pmu_ll_set_dcdc_en(true) = done_force 0, on_req 1; switch not forced down
        put(log, "dcdc enable (done_force 0, on_req 1)", PMU_DCM_CTRL, 0x81, 0x01);
        put(log, "dcdc switch not forced (force_pu 0, force_pd 0)", PMU_DCDC_SWITCH, 3, 0);
        put(log, "hp dcm_vset", PMU_HP_ACTIVE_BIAS, 0x007C_0000, vset << 18);
        put(log, "hand dbias control to the PMU (dbias_sel)", PMU_HP_ACTIVE_REG0, 1 << 14, 1 << 14);
        delay_us(1000);
        put(log, "hp active regulator xpd off", PMU_HP_ACTIVE_REG0, 1 << 18, 0);
        state(log);

        // pmu_init(): HP-active and LP-active analog, regulator, clock and power fields, then the PVT automatic dbias (v2: CONFIG_ESP_ENABLE_PVT)
        for &(addr, mask, val) in pmutab::PMU_HP_ACTIVE.iter() {
            put(log, "pmu_init HP active", addr, mask, val);
        }
        for &(addr, mask, val) in pmutab::PMU_LP_ACTIVE.iter() {
            put(log, "pmu_init LP active", addr, mask, val);
        }
        if dbias_calibrated(blk) {
            let gap_field = (read32(EFUSE_RD_MAC_SYS_5) >> 5) & 0x1F; // rd_mac_sys_5.lp_dcdc_dbias_vol_gap [9:5]
            let Some(gap) = pmutab::pvt_gap_value(gap_field) else {
                log(format_args!(
                    "clk: eFuse lp_dcdc_dbias_vol_gap {gap_field} out of IDF's range; PVT not enabled, CPU stays on XTAL"
                ));
                return Err(Error::PvtGap);
            };
            log(format_args!("clk: eFuse lp_dcdc_dbias_vol_gap field {gap_field} -> PVT offset byte {gap:#x}"));
            for op in pmutab::PVT_INIT.iter().chain(pmutab::pvt_offset_ops(gap).iter()).chain(pmutab::PVT_ENABLE.iter())
            {
                run_op(log, op);
            }
            state(log);
        } else {
            log(format_args!("clk: eFuse block version {blk} < 2: no PVT, as IDF"));
        }

        // CPU: CPLL on, CPU to XTAL with all dividers 1, calibrate CPLL to 360, dividers, then the source
        put(log, "cpll power (xpd cpll + i2c)", PMU_IMM_HP_CK_POWER, 0x0880_0000, 0x0880_0000);
        put(log, "cpll clock gate open", PMU_IMM_HP_CK_POWER, 0x0002_0000, 0x0002_0000);
        put(log, "cpu source XTAL", LP_CLKRST_HP_CLK_CTRL, 3, 0);
        put(log, "cpu div 1", ROOT0, 0x1FFF_FFE0, 0);
        put(log, "mem div 1", ROOT1, 0xFF, 0);
        put(log, "sys div 1", ROOT1, 0xFF00_0000, 0);
        put(log, "apb div 1", ROOT2, 0x00FF_0000, 0);
        bus_update();
        put(log, "cpll calibration start", ANA_PLL_CTRL0, 1 << 3, 0);
        log(format_args!(
            "clk: regi2c CPLL ref_div reg2 = 0x50, div reg3 = {cpll_div:#x} ({mhz} MHz), dcur reg6 = 0x73 (IDF clk_ll_cpll_set_config, rev >= 1)"
        ));
        uart::drain();
        i2c_write(BLK_CPLL, 2, 0x50);
        i2c_write(BLK_CPLL, 3, cpll_div);
        i2c_write(BLK_CPLL, 6, 0x73);
        let mut n = 0u32;
        while read32(ANA_PLL_CTRL0) & (1 << 2) == 0 {
            n += 1;
            if n > 5_000_000 {
                modify32(ANA_PLL_CTRL0, 1 << 3, 1 << 3); // calibration stop, as on success
                log(format_args!("clk: CPLL calibration did not finish; stopped, CPU left on XTAL"));
                return Err(Error::CpllCalibration);
            }
        }
        delay_us(10);
        put(log, "cpll calibration stop", ANA_PLL_CTRL0, 1 << 3, 1 << 3);
        // upscaling order of rtc_clk_cpu_freq_to_cpll_mhz(360): apb, sys, mem, cpu, each followed by a bus update
        put(log, "apb div 2", ROOT2, 0x00FF_0000, 1 << 16);
        bus_update();
        put(log, "sys div 1", ROOT1, 0xFF00_0000, 0);
        bus_update();
        put(log, "mem div 2", ROOT1, 0xFF, 1);
        bus_update();
        put(log, "cpu div 1", ROOT0, 0x1FFF_FFE0, 0);
        bus_update();
        put(log, "cpu source CPLL", LP_CLKRST_HP_CLK_CTRL, 3, 1);
        // SAFETY (transmute): ROM ets_update_cpu_frequency(mhz) so the ROM delay loops keep their scale
        let upd: extern "C" fn(u32) = core::mem::transmute(ROM_UPDATE_CPU_FREQ);
        upd(mhz);
        uart::spin(100_000);
        state(log);
        let after = measure_mhz();
        log(format_args!("clk: after: measured {after:?} MHz"));
        // #653: the ROM delay loops are only as right as the MHz they were told; check it against the SYSTIMER measurement.
        let agrees = after.is_some_and(|m| within_pct(m, mhz, ROM_SCALE_TOL_PCT));
        log(format_args!(
            "clk: ROM delay scale {mhz} MHz (ets_update_cpu_frequency), measured {after:?} MHz against SYSTIMER: {}",
            if agrees { "agree" } else { "WARN: differ by more than 5%, ROM delays are off by as much" }
        ));
        Ok((before, after))
    }
}

/// How far the measured clock may be from the MHz the ROM was given before `cpu_to` warns.
const ROM_SCALE_TOL_PCT: u32 = 5;

/// `a` within `pct` percent of a nonzero `b`.
const fn within_pct(a: u32, b: u32, pct: u32) -> bool {
    let diff = a.abs_diff(b) as u64;
    b != 0 && diff * 100 <= b as u64 * pct as u64
}

/// The CPU clock tree words as they are: [hp_root_clk_src_sel word (LP_CLKRST + 0x40), ROOT0 (cpu div), ROOT1
/// (mem/sys div), ROOT2 (apb div)]. The source word is LP domain and survives a software system reset (#692: such a
/// boot starts on CPLL at 360 MHz, a power-on one on XTAL at 40).
pub fn tree() -> [u32; 4] {
    // SAFETY: clock configuration registers, reads without side effects.
    unsafe { [read32(LP_CLKRST_HP_CLK_CTRL), read32(ROOT0), read32(ROOT1), read32(ROOT2)] }
}

/// IDF `rtc_clk_cpu_set_to_default_config` (rtc_clk_cpu_freq_to_xtal(40, 1, to_default)), which `esp_restart_noos`
/// runs before every restart (#692): CPU source XTAL first (the mux has no update bit), then the power-on dividers
/// cpu 1, mem 2, sys 1, apb 2, then a bus update. The CPLL stays on, as IDF leaves it. The next boot's stage and
/// kernel then start from the clock state a power-on gives them.
///
/// # Safety
/// Right before a system reset, running from RAM: the CPU (and core 1, if it still runs) drops to 40 MHz.
pub unsafe fn cpu_to_default_for_reset() {
    unsafe {
        let [src, r0, r1, r2] = default_tree(tree());
        write32(LP_CLKRST_HP_CLK_CTRL, src);
        write32(ROOT0, r0);
        write32(ROOT1, r1);
        write32(ROOT2, r2);
        bus_update();
    }
}

/// The `tree` words with IDF's to-default values in place (pure, host-tested): source XTAL (0), cpu div 1 (fields 0),
/// mem div 2 (register 1), sys div 1 (0), apb div 2 (register 1); every other bit kept.
pub const fn default_tree(t: [u32; 4]) -> [u32; 4] {
    [t[0] & !3, t[1] & !0x1FFF_FFE0, (t[2] & !0xFF00_00FF) | 1, (t[3] & !0x00FF_0000) | (1 << 16)]
}

unsafe fn bus_update() {
    unsafe {
        modify32(ROOT0, 0, 1 << 4);
        while read32(ROOT0) & (1 << 4) != 0 {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tree_is_the_power_on_tree() {
        // #692 bench: the power-on boot's "was" values (src word 0x1ffffffc, root0 0, mem div register 1, apb
        // 0x00010000) and the kernel's 360 MHz tree (src 0x1ffffffd = CPLL, the same dividers): both map to power-on.
        let power_on = [0x1FFF_FFFC, 0, 1, 0x0001_0000];
        assert_eq!(default_tree([0x1FFF_FFFD, 0, 1, 0x0001_0000]), power_on);
        assert_eq!(default_tree(power_on), power_on);
        // The stage's 1:1 dividers (cpu, mem, sys, apb all 1) go back too; bits outside the fields stay.
        assert_eq!(
            default_tree([0x1FFF_FFFD, 0x1FFF_FFE0, 0xFF00_0000, 0xFF00_0000]),
            [0x1FFF_FFFC, 0, 1, 0xFF01_0000]
        );
    }

    #[test]
    fn rom_delay_scale_is_never_a_literal() {
        // #653: a fixed 360 for every target made the ROM delays 10% short at 400 MHz. The call must take the target's
        // `mhz`; a number there fails this test. The needle is built so this test's own text does not match.
        let src = include_str!("clock.rs");
        let needle = concat!("up", "d(");
        let mut calls = 0;
        for (i, _) in src.match_indices(needle) {
            let rest = &src[i + needle.len()..];
            assert!(!rest.starts_with(|c: char| c.is_ascii_digit()), "literal MHz passed to the ROM: {}", &rest[..8]);
            calls += 1;
        }
        assert!(calls > 0, "the ets_update_cpu_frequency call was not found");
    }

    #[test]
    fn measured_clock_tolerance() {
        assert!(within_pct(360, 360, 5));
        assert!(within_pct(378, 360, 5));
        assert!(!within_pct(379, 360, 5));
        assert!(!within_pct(360, 400, 5)); // the #653 case: the ROM told 360 at a 400 MHz clock
        assert!(!within_pct(400, 360, 5));
        assert!(!within_pct(0, 0, 5));
    }
}

/// The SDMMC host's gate, reset, source and divider (#718); the host driver itself is #722. Slot 0 (the SD card) and
/// slot 1 (the C6) share this one controller, so there is one clock and one reset. Words from IDF 6.1 `sdmmc_ll.h`
/// (esp_hal_sd/esp32p4) and `hp_sys_clkrst_reg.h` / `lp_clkrst_reg.h` (hw_ver1).
pub mod sdmmc {
    use super::HP_CLKRST;
    use crate::mmio::{modify32, read32, write32};

    // HP_SYS_CLKRST SOC_CLK_CTRL1 (+0x18): SDMMC_SYS_CLK_EN bit 14.
    const SOC_CLK_CTRL1: usize = HP_CLKRST + 0x18;
    const SYS_CLK_EN: u32 = 1 << 14;
    // LP_CLKRST HP_SDMMC_EMAC_RST_CTRL (0x50111000 + 0x4C): RST_EN_SDMMC bit 28.
    const LP_RST_CTRL: usize = 0x5011_104C;
    const RST_EN: u32 = 1 << 28;
    // PERI_CLK_CTRL01 (+0x34): SDIO_HS_MODE bit 22, SDIO_LS_CLK_SRC_SEL bit 23 (0 PLL160M, 1 SDIO PLL 200 MHz),
    // SDIO_LS_CLK_EN bit 24.
    const CTRL01: usize = HP_CLKRST + 0x34;
    const HS_MODE: u32 = 1 << 22;
    const SRC_SEL: u32 = 1 << 23;
    const LS_CLK_EN: u32 = 1 << 24;
    // PERI_CLK_CTRL02 (+0x38): EDGE_CFG_UPDATE bit 8, EDGE_L [12:9], EDGE_H [16:13], EDGE_N [20:17].
    const CTRL02: usize = HP_CLKRST + 0x38;
    const UPDATE: u32 = 1 << 8;
    const EDGES_MASK: u32 = 0xFFF << 9;
    // CTRL02 phase fields (sdmmc_ll_init_phase_delay; hp_sys_clkrst_reg.h lines 1274-1311, all default 0):
    // SLF_CLK_EDGE_SEL [22:21], DRV_CLK_EDGE_SEL [24:23], SAM_CLK_EDGE_SEL [26:25], SLF/DRV/SAM_CLK_EN bits 27/28/29.
    const PHASE_MASK: u32 = 0x3 << 21 | 0x3 << 23 | 0x3 << 25 | 0x7 << 27;
    const PHASE_IDF: u32 = 1 << 23 | 0x7 << 27;
    // The 200 MHz SDIO PLL (sdmmc_ll_enable_sdio_pll). DR_REG_PMU_BASE = DR_REG_LPAON_BASE (0x5011_0000) + 0x5000,
    // DR_REG_LP_CLKRST_BASE = LPAON + 0x1000 (reg_base.h lines 11, 130, 135).
    // PMU_RF_PWC_REG (+0x15C, pmu_reg.h:2562), R/W: SDIO_PLL_XPD bit 25 (pmu_reg.h:2573). Its neighbours power other
    // RF/PHY blocks (MSPI_PHY_XPD bit 24, PERIF_I2C_RSTB bit 26), so it is a read-modify-write of bit 25 only.
    const PMU_RF_PWC: usize = 0x5011_515C;
    const SDIO_PLL_XPD: u32 = 1 << 25;
    // PMU_IMM_HP_CK_POWER_REG (+0xCC, pmu_reg.h:1563): write-trigger (WT) bits that act when written 1 and read 0,
    // except TIE_LOW_CALI_XTAL_ICG bit 0 and TIE_HIGH_CALI_XTAL_ICG bit 16 (pmu_reg.h:1564, 1676), which are R/W. A
    // WT bit reads 0, so no read-modify-write re-triggers the CPU/system PLL, APLL or XTAL triggers in the same word;
    // the two R/W bits are what a write must keep, so the word is the old bits 0 and 16 plus the SDIO PLL triggers:
    // TIE_HIGH_GLOBAL_SDIOPLL_ICG bit 20 (pmu_reg.h:1707), TIE_HIGH_XPD_SDIOPLL_I2C bit 26 (:1749),
    // TIE_HIGH_XPD_SDIOPLL bit 30 (:1777).
    const PMU_IMM_HP_CK_POWER: usize = 0x5011_50CC;
    const SDIO_PLL_TIE_HIGH: u32 = 1 << 20 | 1 << 26 | 1 << 30;
    const IMM_RW: u32 = 1 << 0 | 1 << 16;
    // LP_CLKRST_HP_CLK_CTRL_REG (+0x40, lp_clkrst_reg.h:661), R/W: HP_SDIO_PLL2/1/0_CLK_EN bits 21/22/23
    // (lp_clkrst_reg.h:808, 815, 822; default 1). The same word holds the HP root clock select [1:0]: bits 21-23 only.
    const LP_HP_CLK_CTRL: usize = 0x5011_1040;
    const SDIO_PLL_CLK_EN: u32 = 0x7 << 21;

    /// The host clock source (CTRL01 SDIO_LS_CLK_SRC_SEL; IDF `soc_periph_sdmmc_clk_src_t`).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Source {
        /// PLL_F160M (SDMMC_CLK_SRC_PLL160M, the default).
        Pll160,
        /// The 200 MHz SDIO PLL (SDMMC_CLK_SRC_SDIO_200M, CLK_LL_PLL_SDIO_FREQ_MHZ): what 50 MHz needs.
        Sdio200,
    }
    impl Source {
        pub const fn hz(self) -> u32 {
            match self {
                Source::Pll160 => 160_000_000,
                Source::Sdio200 => 200_000_000,
            }
        }
    }
    /// PLL_F160M's rate.
    pub const SOURCE_HZ: u32 = 160_000_000;
    /// The widest divider the 4-bit edge fields can express.
    pub const DIV_MAX: u32 = 16;

    /// The divider words as IDF programs them (EDGE_H / EDGE_N / EDGE_L of PERI_CLK_CTRL02): edge positions within the
    /// divided period, counted in source cycles from zero, `n` being the last cycle (period minus one). The header does not
    /// document them further, so the values are IDF's and nothing else is promised.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Edges {
        pub h: u32,
        pub n: u32,
        pub l: u32,
        /// Divide by 1: bypass the divider (SDIO_HS_MODE).
        pub hs: bool,
    }
    /// IDF `sdmmc_ll_set_clock_div`: for div > 1, h = div/2 - 1, n = l = div - 1; div 1 is the HS bypass with all zero.
    /// `None` for 0 or more than `DIV_MAX`.
    pub const fn edges(div: u32) -> Option<Edges> {
        if div == 0 || div > DIV_MAX {
            return None;
        }
        if div == 1 {
            return Some(Edges { h: 0, n: 0, l: 0, hs: true });
        }
        Some(Edges { h: div / 2 - 1, n: div - 1, l: div - 1, hs: false })
    }
    /// The host clock the controller sees for `div`.
    pub const fn host_hz(div: u32) -> u32 {
        match SOURCE_HZ.checked_div(div) {
            Some(hz) => hz,
            None => 0,
        }
    }
    pub const fn edges_word(e: Edges) -> u32 {
        e.l << 9 | e.h << 13 | e.n << 17
    }

    /// Gate the controller on and pulse its reset (only when the gate was off). Source, divider and phase are
    /// `configure`'s. Exactly one owner calls this, #722's host core (slot 0 and slot 1 share the controller); a
    /// second call is harmless: it skips the reset and leaves the source alone, so it cannot wipe or retune a running
    /// host. Returns whether it reset.
    pub fn enable() -> bool {
        // SAFETY: HP_SYS_CLKRST / LP_CLKRST bits of the SDMMC host, read-modify-write of those bits only, in IDF's order
        // (bus clock, reset, source). HP_SYS_CLKRST has the boot core as its single writer here.
        unsafe {
            let fresh = read32(SOC_CLK_CTRL1) & SYS_CLK_EN == 0;
            modify32(SOC_CLK_CTRL1, 0, SYS_CLK_EN);
            if fresh {
                modify32(LP_RST_CTRL, 0, RST_EN);
                modify32(LP_RST_CTRL, RST_EN, 0);
            }
            fresh
        }
    }
    /// CTRL01 with `src` selected and the LS clock on (sdmmc_ll_select_clk_source).
    pub const fn select_word(old: u32, src: Source) -> u32 {
        let sel = match src {
            Source::Pll160 => 0,
            Source::Sdio200 => SRC_SEL,
        };
        (old & !SRC_SEL) | sel | LS_CLK_EN
    }
    /// CTRL02 with IDF's phase setup: drive, sample and self clocks on, drive on edge 1, sample and self on edge 0
    /// (sdmmc_ll_init_phase_delay). Phase 0 is all Lichen uses: the sample-phase tuning is not ported.
    pub const fn phase_word(old: u32) -> u32 {
        (old & !PHASE_MASK) | PHASE_IDF
    }
    /// PMU_IMM_HP_CK_POWER's word for the SDIO PLL triggers: the R/W bits 0 and 16 as they were, the three triggers.
    pub const fn imm_word(old: u32) -> u32 {
        (old & IMM_RW) | SDIO_PLL_TIE_HIGH
    }
    /// The PMU_RF_PWC and LP HP_CLK_CTRL words that power the SDIO PLL and open its outputs, from the old words.
    pub const fn pll_words(rf_pwc: u32, hp_clk_ctrl: u32) -> (u32, u32) {
        (rf_pwc | SDIO_PLL_XPD, hp_clk_ctrl | SDIO_PLL_CLK_EN)
    }

    /// HP_SYS_CLKRST ANA_PLL_CTRL0 bit 4, REG_SDIO_PLL_CAL_END (rev-722 L4, carried by #720): read it after `configure`
    /// powered the SDIO PLL and log it at the S7a bench. If it rises on rev 1, `configure` gets a bounded poll on it.
    pub const SDIO_PLL_CAL_END: u32 = 1 << 4;

    /// Whether the SDIO PLL reports its calibration ended (`SDIO_PLL_CAL_END`). Read only.
    pub fn sdio_pll_cal_end() -> bool {
        // SAFETY: a read of an HP_SYS_CLKRST status register, no side effects.
        unsafe { read32(super::ANA_PLL_CTRL0) & SDIO_PLL_CAL_END != 0 }
    }

    /// Power the 200 MHz SDIO PLL and open its clocks (sdmmc_ll_enable_sdio_pll). Other domains: PMU_RF_PWC and
    /// HP_CLK_CTRL are read-modify-written in the SDIO bits only; PMU_IMM_HP_CK_POWER gets the SDIO triggers with its
    /// two R/W bits kept (`imm_word`). Never switched off again: the PLL feeds nothing else.
    fn enable_sdio_pll() {
        // SAFETY: LP-domain PMU and LP_CLKRST registers of this chip; only the SDIO PLL bits change (above).
        unsafe {
            let (pwc, ctrl) = pll_words(read32(PMU_RF_PWC), read32(LP_HP_CLK_CTRL));
            write32(PMU_RF_PWC, pwc);
            write32(PMU_IMM_HP_CK_POWER, imm_word(read32(PMU_IMM_HP_CK_POWER)));
            write32(LP_HP_CLK_CTRL, ctrl);
        }
    }

    /// The host clock as IDF's `sd_host_set_clk_div` sets it: divider, source, phase. The SDIO PLL is powered first
    /// when it is the source (IDF does it after the select; first means the controller never sees an unpowered
    /// source). The caller waits 10 us for the clock to settle. False for a divider `edges` refuses.
    pub fn configure(src: Source, div: u32) -> bool {
        if edges(div).is_none() {
            return false;
        }
        if src == Source::Sdio200 {
            enable_sdio_pll();
        }
        set_div(div);
        // SAFETY: CTRL01's SDIO source select and LS enable, CTRL02's SDIO phase fields; read-modify-write of those
        // bits only, the update bit a strobe written back to 0.
        unsafe {
            write32(CTRL01, select_word(read32(CTRL01), src));
            write32(CTRL02, phase_word(read32(CTRL02)) | UPDATE);
            modify32(CTRL02, UPDATE, 0);
        }
        true
    }

    /// Set the host clock divider (`edges`), latched by the update strobe.
    pub fn set_div(div: u32) -> bool {
        let Some(e) = edges(div) else { return false };
        // SAFETY: PERI_CLK_CTRL01/02 SDIO fields; the update bit is a strobe and is written back to 0.
        unsafe {
            modify32(CTRL01, HS_MODE, if e.hs { HS_MODE } else { 0 });
            modify32(CTRL02, EDGES_MASK | UPDATE, edges_word(e) | UPDATE);
            modify32(CTRL02, UPDATE, 0);
        }
        true
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn registers_match_the_v1_headers() {
            assert_eq!(SOC_CLK_CTRL1, 0x500E_6018);
            assert_eq!(CTRL01, 0x500E_6034); // HP_SYS_CLKRST_PERI_CLK_CTRL01_REG
            assert_eq!(CTRL02, 0x500E_6038);
            assert_eq!(LP_RST_CTRL, 0x5011_1000 + 0x4C); // LP_CLKRST_HP_SDMMC_EMAC_RST_CTRL_REG
                                                         // rev-722 L4: HP_SYS_CLKRST_ANA_PLL_CTRL0_REG, REG_SDIO_PLL_CAL_END bit 4
            assert_eq!((crate::clock::ANA_PLL_CTRL0, SDIO_PLL_CAL_END), (0x500E_60BC, 1 << 4));
        }
        #[test]
        fn pll_and_phase_registers_match_the_v1_headers() {
            assert_eq!(PMU_RF_PWC, 0x5011_0000 + 0x5000 + 0x15C); // PMU_RF_PWC_REG
            assert_eq!(PMU_IMM_HP_CK_POWER, 0x5011_0000 + 0x5000 + 0xCC); // PMU_IMM_HP_CK_POWER_REG
            assert_eq!(LP_HP_CLK_CTRL, 0x5011_0000 + 0x1000 + 0x40); // LP_CLKRST_HP_CLK_CTRL_REG
            assert_eq!(SDIO_PLL_TIE_HIGH, 0x4410_0000);
            assert_eq!(imm_word(0), 0x4410_0000);
            assert_eq!(imm_word(u32::MAX), 0x4410_0000 | 1 | 1 << 16); // CALI_XTAL_ICG kept, no other trigger
            assert_eq!(imm_word(1 << 27 | 1 << 31), 0x4410_0000); // a WT bit read back is never written again
        }
        #[test]
        fn source_select_words() {
            assert_eq!(select_word(0, Source::Pll160), 1 << 24); // SDIO_LS_CLK_EN, SRC_SEL 0
            assert_eq!(select_word(0, Source::Sdio200), 1 << 23 | 1 << 24);
            assert_eq!(select_word(u32::MAX, Source::Pll160), !(1 << 23)); // other bits kept
            assert_eq!(select_word(1 << 22, Source::Sdio200) & HS_MODE, HS_MODE); // the divide-by-1 bypass is set_div's
            assert_eq!((Source::Pll160.hz(), Source::Sdio200.hz()), (160_000_000, 200_000_000));
        }
        #[test]
        fn phase_words_follow_idf() {
            // drv/sam/slf clk_en = 1, drv edge = 1, sam = slf = 0.
            assert_eq!(phase_word(0), 1 << 27 | 1 << 28 | 1 << 29 | 1 << 23);
            // Edge fields cleared; divider, edges and update bit untouched.
            let w = phase_word(0x3 << 21 | 0x3 << 25 | 0x1F_FFFF);
            assert_eq!(w, 0x1F_FFFF | 1 << 23 | 0x7 << 27);
            assert_eq!(phase_word(u32::MAX), !(1 << 24 | 0x3 << 21 | 0x3 << 25));
        }
        #[test]
        fn pll_words_set_only_the_sdio_bits() {
            assert_eq!(pll_words(0, 0), (1 << 25, 0x7 << 21));
            let (pwc, ctrl) = pll_words(1 << 24 | 1 << 26, 0x1);
            assert_eq!(pwc, 1 << 24 | 1 << 25 | 1 << 26); // MSPI PHY and PERIF I2C kept
            assert_eq!(ctrl, 0x1 | 0x7 << 21); // the HP root clock select kept
        }
        #[test]
        fn dividers_follow_idf() {
            assert_eq!(edges(0), None);
            assert_eq!(edges(17), None);
            assert_eq!(edges(1), Some(Edges { h: 0, n: 0, l: 0, hs: true }));
            assert_eq!(edges(2), Some(Edges { h: 0, n: 1, l: 1, hs: false })); // SDMMC_LL_DEFAULT_DIV
            assert_eq!(edges(3), Some(Edges { h: 0, n: 2, l: 2, hs: false }));
            assert_eq!(edges(16), Some(Edges { h: 7, n: 15, l: 15, hs: false }));
            assert_eq!(host_hz(2), 80_000_000);
            assert_eq!(host_hz(0), 0);
        }
        #[test]
        fn edges_fit_their_fields() {
            for div in 1..=DIV_MAX {
                let w = edges_word(edges(div).unwrap());
                assert_eq!(w & !EDGES_MASK, 0, "div {div}");
            }
            assert_eq!(edges_word(Edges { h: 0, n: 1, l: 1, hs: false }), 1 << 9 | 1 << 17);
        }
    }
}
