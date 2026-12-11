//! PMU deep sleep (#631), the end of a power-off, for a chip below revision 3.0: the register writes ESP-IDF v6.1 makes
//! for deep sleep (`esp_hw_support/port/esp32p4/pmu_sleep.c`, `pmu_param.h`, `pmu_init.c`; Apache-2.0), reduced to the
//! one configuration used here: the HP domain (CPUs, peripherals, SRAM) and every PLL and the crystal off, the LP
//! peripherals left on so a pad hold stays, no reject sources. Wake is a reset: the ROM boots again.
//!
//! Two halves: `prepare` writes the sleep state, which changes nothing while the chip is active, and is cold code with
//! its table (feature `kcold`: only a cold function may call it); `enter` moves the clock and the supply and asks for
//! sleep, and stays in internal RAM.
//!
//! Before the request, in IDF's order: the CPU back on the crystal, and the HP rail handed from the DC-DC (which
//! `clock::cpu_to_360` switched on) to the internal regulator. Left out on purpose: the PSRAM LDO (nothing here may
//! stall on a dirty cache line) and retention (nothing is resumed).
//!
//! The table holds both what IDF writes at each sleep (`pmu_sleep.c`) and the HP_SLEEP defaults it writes once at boot
//! (`pmu_init`), which this kernel does not run: out of reset the PMU's wake waits are far too short (bench row C).
use crate::clock;
use crate::mmio::{modify32, read32, write32};

const PMU: usize = 0x5011_5000;
const LP_TIMER: usize = 0x5011_2000;
/// LP_IOMUX_LP_PAD_HOLD: bit n holds LP-capable pad GPIOn (0..=15) in its present state, through deep sleep.
const LP_PAD_HOLD: usize = 0x5012_B04C;

/// One read-modify-write of the sleep configuration: offset from `PMU`, bits cleared, bits set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field {
    pub offset: usize,
    pub clear: u32,
    pub set: u32,
}

const fn f(offset: usize, clear: u32, set: u32) -> Field {
    Field { offset, clear, set }
}

const ALL: u32 = u32::MAX;
/// The force bits of a power domain control register: reset, isolate, power up, no-reset, no-isolate, power down. Out
/// of reset the first three "keep it on" ones are set, which would override the sleep configuration.
const FORCE: u32 = 0x3F;

/// PMU wait times are counted in the slow RC (nominal 136 kHz) or the fast RC (nominal 17.5 MHz).
const fn slow_cycles(us: u32) -> u32 {
    (us as u64 * SLOW_HZ as u64 / 1_000_000) as u32
}
const fn fast_cycles(us: u32) -> u32 {
    (us as u64 * 17_500_000 / 1_000_000) as u32
}
/// POWER_WAIT_TIMERn: the supply wait [31:23] and the power-up wait [22:14].
const fn power_wait(supply_us: u32, up_us: u32) -> u32 {
    fast_cycles(supply_us) << 23 | fast_cycles(up_us) << 14
}

/// The deep sleep configuration: domains, power, clocks, regulators, then the wake's wait times (`PMU_SLEEP_MC_DEFAULT`).
#[cfg_attr(feature = "kcold", link_section = ".kcold.text.sleepcfg")]
pub static CONFIG: [Field; 29] = [
    // power domains TOP, CNNT, HP memory, LP peripherals: no forcing, the PMU's state machine decides
    f(0x0F4, FORCE, 0),
    f(0x0F8, FORCE, 0),
    f(0x0FC, FORCE, 0),
    f(0x110, FORCE, 0),
    // HP_SLEEP_DIG_POWER: DC-DC switch off (21), power down HP memory (23), CNNT (30) and TOP (31)
    f(0x068, ALL, 1 << 21 | 1 << 23 | 1 << 30 | 1 << 31),
    // HP_SLEEP_ICG_HP_FUNC: no function clock runs
    f(0x06C, ALL, 0),
    // HP_SLEEP_ICG_HP_APB: no bus clock runs
    f(0x070, ALL, 0),
    // HP_SLEEP_HP_SYS_CNTL: UART wake (24, no wake source enables it), the digital watchdogs pause (28), the CPUs
    // stall (29)
    f(0x078, 0x3F << 24, 1 << 24 | 1 << 28 | 1 << 29),
    // HP_SLEEP_SYSCLK: the PMU's own clock settings apply in sleep (28, 29), from the crystal
    f(0x08C, 0x3F << 26, 1 << 28 | 1 << 29),
    // HP_SLEEP_HP_CK_POWER: analog I2C isolated (21) and retained (22), no PLL
    f(0x07C, ALL, 1 << 21 | 1 << 22),
    // HP_SLEEP_XTAL: crystal off
    f(0x098, 1 << 31, 0),
    // the LP domain while HP sleeps, still active: nothing powered down; LP PLL (27) and RC_FAST (30) on
    f(0x0A8, ALL, 0),
    f(0x0AC, ALL, 1 << 27 | 1 << 30),
    // LP sleep: LP peripherals stay on, every LP clock source above the slow RC off
    f(0x0C0, ALL, 0),
    f(0x0C4, ALL, 0),
    f(0x0BC, 1 << 31, 0),
    // HP_SLEEP_BIAS: bias current off (30) and bias asleep (31)
    f(0x080, ALL, 1 << 30 | 1 << 31),
    // HP_SLEEP_HP_REGULATOR0: the HP regulator and its sleep outputs off
    f(0x090, 0x7 << 16 | 0xF << 23 | 0x1F << 27, 0),
    // HP_SLEEP_LP_REGULATOR0/1 (LP active): on (22), dbias 0x1a, drive 7
    f(0x09C, 0x3 << 21 | 0xF << 23 | 0x1F << 27, 1 << 22 | 0x1A << 27),
    f(0x0A0, 0x3F << 26, 0x7 << 26),
    // LP_SLEEP_LP_REGULATOR0/1: on (22), dbias 23 (0.7 V), drive 0
    f(0x0B4, 0x3 << 21 | 0xF << 23 | 0x1F << 27, 1 << 22 | 23 << 27),
    f(0x0B8, 0x3F << 26, 0),
    // LP_SLEEP_BIAS: attenuation 12, bias current off (30), bias asleep (31)
    f(0x0C8, 0x3F << 26, 12 << 26 | 1 << 30 | 1 << 31),
    // POWER_WAIT_TIMER0 (HP) and 1 (LP), POWER_CK_WAIT_CNTL (crystal [15:0], PLL [31:16])
    f(0x0EC, 0xFFFF_C000, power_wait(2, 26)),
    f(0x0F0, 0xFFFF_C000, power_wait(2, 2)),
    f(0x11C, ALL, fast_cycles(250) | fast_cycles(50) << 16),
    // SLP_WAKEUP_CNTL3: minimum sleep, LP [7:0] and HP [15:8]
    f(0x12C, 0xFFFF, slow_cycles(450) | slow_cycles(450) << 8),
    // CNTL5 / CNTL7: how long the LP and HP regulators get to come up before the wake goes on
    f(0x134, 0xFF << 24, slow_cycles(154) << 24),
    f(0x13C, 0xFFFF << 16, slow_cycles(260) << 16),
];

const SLP_REQ: usize = PMU + 0x120;
const SLP_REJECT: usize = PMU + 0x124;
const SLP_WAKEUP: usize = PMU + 0x128;
const REJECT_CAUSE_CLR: usize = PMU + 0x130;
const INT_RAW: usize = PMU + 0x164;
const INT_CLR: usize = PMU + 0x170;
/// INT bits: sleep rejected (30), woken (31).
const INT_SLEEP: u32 = 3 << 30;
/// SLP_WAKEUP_CNTL2: the LP timer wakes the chip.
const WAKE_LP_TIMER: u32 = 1 << 13;
/// The LP timer counts the slow RC (its reset source), about 136 kHz (`SOC_CLK_RC_SLOW_FREQ_APPROX`).
const SLOW_HZ: u32 = 136_000;
/// LP_STORE8 (`RTC_SLEEP_MODE_REG`): bit 0 tells the ROM a wake is from deep sleep.
const ROM_SLEEP_MODE: usize = 0x5011_004C;
const HP_ACTIVE_BIAS: usize = PMU + 0x18; // dcm_vset [22:18]
const IMM_PAD_HOLD_ALL: usize = PMU + 0xE4;
/// Switch the pads to their sleep settings now, before the PMU does it with its holds (`pmu_ll_imm_set_pad_slp_sel`).
const TIE_HIGH_PAD_SLP_SEL: u32 = 1 << 26;
/// LP_STORE0 (no ROM or Lichen user): how far the last `enter` got, for the next boot (`take_trace`). The low byte is
/// the stage: 1 entered (the clock and supply hand-over), 2 asked for sleep, 3 the request returned.
const TRACE: usize = 0x5011_002C;
const MARK: u32 = 0x5EE9_0000;
/// HP_SLEEP_HP_SYS_CNTL and its bit that pauses the watchdogs in sleep.
const HP_SLEEP_SYS_CNTL: usize = PMU + 0x078;
const PAUSE_WDT: u32 = 1 << 28;
const HP_ACTIVE_REG0: usize = PMU + 0x28; // dbias_sel 14, xpd 18, dbias [31:27]
const DCM_CTRL: usize = PMU + 0x204; // off_req 1, done_force 7
/// The regulator needs this long before it can take the rail over (`LDO_POWER_TAKEOVER_PREPARATION_TIME_US`).
const LDO_TAKEOVER_US: u32 = 185;

/// IDF `pvt_func_enable(false)`, `pmu_sleep_increase_ldo_volt` and `pmu_sleep_shutdown_dcdc`.
///
/// # Safety
/// Right before the sleep request: the core supply moves to the internal regulator.
unsafe fn rail_to_ldo() {
    modify32(HP_ACTIVE_REG0, 0, 1 << 14); // the PMU sets the regulator's voltage, not the PVT monitor
    modify32(HP_ACTIVE_REG0, 0x1F << 27, 30 << 27 | 1 << 18);
    modify32(HP_ACTIVE_BIAS, 0x1F << 18, 24 << 18);
    modify32(HP_ACTIVE_BIAS, 0x3 << 23, 0); // dcm_mode 0, as IDF's pmu_sleep_analog_init for a deep sleep
    clock::delay_us(LDO_TAKEOVER_US);
    modify32(DCM_CTRL, 0, 1 << 1 | 1 << 7);
    modify32(HP_ACTIVE_REG0, 0x1F << 27, 24 << 27);
}

/// Arm the LP timer `secs` from now.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
fn arm_timer(secs: u32) {
    // SAFETY: LP timer registers of this chip; nothing else in the kernel uses the timer.
    unsafe {
        write32(LP_TIMER + 0x10, 1 << 28); // snapshot the counter into MAIN_BUF0
        let now = u64::from(read32(LP_TIMER + 0x14)) | u64::from(read32(LP_TIMER + 0x18) & 0xFFFF) << 32;
        let at = now + u64::from(secs) * u64::from(SLOW_HZ);
        write32(LP_TIMER + 0x34, 1 << 31); // clear a stale wake flag
        write32(LP_TIMER, at as u32);
        write32(LP_TIMER + 0x04, (at >> 32) as u32 & 0xFFFF | 1 << 31);
    }
}

/// Whether pad `pin` is held (the read-back of `pad_hold`).
pub fn pad_held(pin: u32) -> bool {
    // SAFETY: a read of the LP IOMUX hold word.
    pin <= 15 && unsafe { read32(LP_PAD_HOLD) } & (1 << pin) != 0
}

/// Write the sleep state and the wake: after `wake_secs` (as a reset), or never. A sleep with a timed wake keeps the
/// watchdogs running, for the caller's backstop (IDF's `RTC_SLEEP_USE_RTC_WDT`). Nothing happens until `enter`.
#[cfg_attr(feature = "kcold", link_section = ".kcold.text")]
pub fn prepare(wake_secs: Option<u32>) {
    if let Some(s) = wake_secs {
        arm_timer(s);
    }
    // SAFETY: the PMU's sleep-state and wake registers and the ROM's sleep mode word, written in IDF's order; core 0
    // only, with the badge going down.
    unsafe {
        modify32(ROM_SLEEP_MODE, 0, 1);
        for c in &CONFIG {
            modify32(PMU + c.offset, c.clear, c.set);
        }
        if wake_secs.is_some() {
            modify32(HP_SLEEP_SYS_CNTL, PAUSE_WDT, 0);
        }
        write32(SLP_WAKEUP, if wake_secs.is_some() { WAKE_LP_TIMER } else { 0 });
        write32(SLP_REJECT, 0);
        write32(INT_CLR, INT_SLEEP);
        write32(REJECT_CAUSE_CLR, 1 << 31);
    }
}

/// Enter deep sleep after `prepare`. Returns only when the PMU did not take the request; the caller has already stopped
/// core 1 and the watchdogs.
pub fn enter() {
    // SAFETY: clock and PMU registers of this chip with the badge going down: core 1 is stalled (the caller's) and this
    // code runs from internal RAM, so the clock and supply may change under it.
    unsafe {
        write32(TRACE, MARK | 1);
        clock::cpu_to_default_for_reset();
        rail_to_ldo();
        write32(IMM_PAD_HOLD_ALL, TIE_HIGH_PAD_SLP_SEL);
        write32(TRACE, MARK | 2);
        write32(SLP_REQ, 1 << 31);
        // bounded: asleep, this never ends; a refused request must not hang here
        for _ in 0..1_000_000 {
            if read32(INT_RAW) & INT_SLEEP != 0 {
                break;
            }
        }
        write32(TRACE, MARK | 3);
    }
}

/// What the PMU and the LP timer still say about the last `enter` (a deep sleep wake or a watchdog reset keeps them, an
/// EN reset or a power cycle clears them).
#[derive(Clone, Copy, Debug)]
pub struct Trace {
    /// How far `enter` got (see `TRACE`).
    pub stage: u32,
    pub wake_cause: u32,
    pub reject_cause: u32,
    pub pmu_int: u32,
    /// LP timer INT_RAW; bit 31: the wake alarm fired.
    pub timer_int: u32,
}

/// The trace of a sleep request since the last call, or `None`.
pub fn take_trace() -> Option<Trace> {
    // SAFETY: LP-domain words of this chip: one LP_STORE word of this module's, and status reads.
    unsafe {
        let mark = read32(TRACE);
        if mark & !0xFF != MARK {
            return None;
        }
        write32(TRACE, 0);
        Some(Trace {
            stage: mark & 0xFF,
            wake_cause: read32(PMU + 0x144),
            reject_cause: read32(PMU + 0x148),
            pmu_int: read32(INT_RAW),
            timer_int: read32(LP_TIMER + 0x28),
        })
    }
}

/// Hold LP-capable pad `pin` (0..=15) as it is now, or let it follow its driver again. The hold survives deep sleep
/// and a wake from it; a chip reset (EN, power) clears it.
pub fn pad_hold(pin: u32, hold: bool) {
    if pin > 15 {
        return;
    }
    let bit = 1 << pin;
    // SAFETY: the LP IOMUX hold word of this chip; one bit, core 0 only.
    unsafe {
        let (clear, set) = if hold { (0, bit) } else { (bit, 0) };
        modify32(LP_PAD_HOLD, clear, set);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(offset: usize) -> Field {
        *CONFIG.iter().find(|c| c.offset == offset).unwrap()
    }

    #[test]
    fn the_hp_domains_are_powered_down_and_never_forced_up() {
        assert_eq!(at(0x068).set, 0xC0A0_0000);
        for domain in [0x0F4, 0x0F8, 0x0FC, 0x110] {
            assert_eq!(at(domain), f(domain, 0x3F, 0));
        }
    }

    #[test]
    fn no_field_sets_bits_outside_the_mask_it_writes_unless_it_is_a_pure_set() {
        for c in &CONFIG {
            assert!(c.clear == 0 || c.set & !c.clear == 0, "offset {:#x}", c.offset);
        }
    }

    #[test]
    fn the_wake_waits_are_the_times_idf_gives_the_regulators_and_clocks() {
        // slow RC cycles: 450 us minimum sleep, 154 us LP and 260 us HP regulator
        assert_eq!(at(0x12C).set, 61 | 61 << 8);
        assert_eq!(at(0x134).set, 20 << 24);
        assert_eq!(at(0x13C).set, 35 << 16);
        // fast RC cycles: 250 us crystal, 50 us PLL; 2 us supply and 26 us (HP) / 2 us (LP) power-up
        assert_eq!(at(0x11C).set, 875 << 16 | 4375);
        assert_eq!(at(0x0EC).set, 35 << 23 | 455 << 14);
        assert_eq!(at(0x0F0).set, 35 << 23 | 35 << 14);
    }

    #[test]
    fn each_register_is_written_once() {
        for (i, c) in CONFIG.iter().enumerate() {
            assert!(CONFIG[i + 1..].iter().all(|d| d.offset != c.offset), "offset {:#x}", c.offset);
        }
    }
}
