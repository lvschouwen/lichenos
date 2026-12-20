//! PSRAM bring-up without IDF (M3-1, #620): LDO channel, MPLL, MSPI timing, the IDF write command.
//!
//! Ported from ESP-IDF v6.1 (Apache-2.0) and the Lichen patches of the v2 tree (`tools/idf-patches` 0001 120 MHz,
//! 0003 runtime select, 0004 4x refresh). The order is `esp_psram_impl_enable()` of `esp_psram_impl_ap_hex.c`:
//!
//! 1. `ldo`: the PSRAM rail (LDO channel 2, 1.8 V), then `pll`: MPLL 480 MHz through the analog I2C master.
//! 2. controller: module clock, reset, MPLL as source, pin drive, DQS, CS timing, ECC (#917), bus clock 480 / 4 = 120 MHz, DLL.
//! 3. chip: mode registers over the FIFO path (latency codes, refresh 4x from the first access, burst), connection check.
//! 4. `regs::CONFIG_FOR_PSRAM` (the cache/AXI path) and `tune`: reference data at 20 MHz, DQS phase and delay-line sweep at 120 MHz.
//!
//! Floor: 120 MHz (memory: PSRAM stays >= 120 MHz; DMA bit flips #121/#569). `SPEED_120` is the default and there is no lower
//! speed on purpose; `SPEED_160` is an explicit experiment. Faults are fixed at the clock (refresh, timing), never by slowing down.
//!
//! The CPU/AXI clock must be at least the PSRAM clock (IDF `clk_utils.c` BELOW_FREQ_THRESHOLD on the P4: the MSPI write
//! FIFO can overflow otherwise). This module does not touch the CPU clock; `init` only reports it (`cpu_clock_ok`).
pub mod clockmath;
// The raw-address AXI-DMA copy of the #620 workaround test: probe builds only. The kernel's one DMA entry is
// `crate::dma` (KernelBuf), review-622 A3.
#[cfg(feature = "bench-experiments")]
pub mod dma;
pub mod ldo;
pub mod map;
pub mod mspi;
pub mod patterns;
pub mod pll;
pub mod pmutab;
pub mod regs;
#[cfg(feature = "bench-experiments")]
pub mod speed;
#[cfg(not(feature = "bench-experiments"))]
mod speed;
pub mod systimer;
pub mod tune;

use crate::mmio::{modify32, read32, write32};
use speed::{Speed, SPEED_120};
#[cfg(feature = "bench-experiments")]
pub use speed::{SPEED_160, SPEED_200};

pub const PSRAM_MHZ: u32 = 120;
pub const MPLL_MHZ: u32 = 480;

static CURRENT_MHZ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(PSRAM_MHZ);
/// PSRAM clock of the last `init`.
pub fn current_mhz() -> u32 {
    CURRENT_MHZ.load(core::sync::atomic::Ordering::Relaxed)
}
const LOW_SPEED_MHZ: u32 = 20; // mspi_timing_get_psram_low_speed_freq_mhz(): reference data and tuning start

/// How far `init` goes (the probe runs the stages one image at a time).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Upto {
    /// LDO on only.
    Ldo,
    /// + MPLL at 480 MHz.
    Mpll,
    /// + controller clocks and the chip's mode registers (FIFO path only, no AXI access yet).
    Chip,
    /// + AXI configuration and timing tuning: PSRAM usable through the cache once an MMU page is mapped.
    Tuned,
}

/// The MSPI ECC of the cache side (#917): `On` for the kernel (16 data bytes stored as 18, so 7/8 of the chip is usable and
/// a single flipped bit is corrected), `Off` for the probes, which test the raw chip over all of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ecc {
    On,
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The MPLL calibration never finished.
    MpllCalibration,
    /// The write/read at address 0 did not come back (IDF: "PSRAM chip is not connected").
    NotConnected,
    /// Timing tuning found no passing DQS phase or delay line: the chip answers but is not reliable at this speed. The details are
    /// in the `tune:` log line; `Info` is not returned.
    TuningFallback,
    /// The mode registers read back after the write are not what was written (or the chip is not the expected part).
    ModeMismatch,
    /// The ECC registers do not read back as the requested `Ecc` (#917): never reported as on when it is not.
    EccMismatch,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Info {
    pub ldo_dref: u8,
    pub ldo_mul: u8,
    pub mpll_mhz: u32,
    pub modes_before: mspi::ModeRegs,
    pub modes: mspi::ModeRegs,
    pub size_bytes: u32,
    /// What the cache side can address: `size_bytes`, or 7/8 of it with ECC.
    pub usable_bytes: u32,
    pub ecc: bool,
    pub tuned: Option<tune::Tuned>,
}

/// Progress lines for the caller's console; this crate prints nothing itself.
pub type Log<'a> = &'a mut dyn FnMut(core::fmt::Arguments);

/// `psram_ctrlr_ll_set_core_clock_div(1)` + `enable_core_clock` + both bus clocks for `mhz`
/// (`mspi_timing_config_set_psram_clock`: divider = MPLL / core divider 1 / mhz).
unsafe fn set_psram_clock(mpll: u32, mhz: u32) {
    unsafe {
        modify32(regs::PERI_CLK_CTRL00, regs::CORE_CLOCK_DIV_MASK, 0);
        modify32(regs::PERI_CLK_CTRL00, 0, regs::CORE_CLOCK_EN);
        regs::set_bus_clock(mpll / mhz);
    }
}

/// `mspi_timing_psram_config_clear_tuning_regs`
unsafe fn clear_tuning() {
    unsafe {
        regs::set_dqs_phase(0);
        regs::set_delaylines(0, 0);
    }
}

fn ecc_word(s: regs::EccState) -> &'static str {
    match s {
        regs::EccState::On => "on",
        regs::EccState::Off => "off",
        regs::EccState::Mismatch => "MISMATCH",
    }
}

/// Bench override of the tuning choice (the probe's way to compare tuning points at 120 MHz): `None` keeps IDF's pick.
#[derive(Clone, Copy, Debug, Default)]
pub struct TuneOverride {
    pub phase: Option<u32>,
    pub data_dl: Option<u32>,
    pub dqs_dl: Option<u32>,
}

/// Bring the PSRAM up to `upto`. Returns what was set and read; every step is logged through `log`.
///
/// # Safety
/// Owns the PSRAM supply, MPLL, the PSRAM controller and its pins: call once, from the boot hart, with nothing else
/// using PSRAM or the MSPI IOMUX. Reads two eFuse read registers (`ldo::read_ldo_efuse`) and writes none.
pub unsafe fn init(upto: Upto, over: TuneOverride, ecc: Ecc, log: Log) -> Result<Info, Error> {
    unsafe { init_checked(upto, over, SPEED_120, ecc, log) }
}

/// `init` at an explicit speed (120 MHz is the default and the floor; `SPEED_160` is an experiment, only reachable with the
/// `bench-experiments` feature).
///
/// # Safety
/// As `init`.
#[cfg(feature = "bench-experiments")]
pub unsafe fn init_with(upto: Upto, over: TuneOverride, sp: Speed, log: Log) -> Result<Info, Error> {
    unsafe { init_checked(upto, over, sp, Ecc::Off, log) }
}

/// `init_run`, recording the speed in `current_mhz` only when it succeeded.
unsafe fn init_checked(upto: Upto, over: TuneOverride, sp: Speed, ecc: Ecc, log: Log) -> Result<Info, Error> {
    unsafe {
        let r = init_run(upto, over, sp, ecc, log);
        if r.is_ok() {
            CURRENT_MHZ.store(sp.mhz, core::sync::atomic::Ordering::Relaxed);
        }
        r
    }
}

unsafe fn init_run(upto: Upto, over: TuneOverride, sp: Speed, ecc: Ecc, log: Log) -> Result<Info, Error> {
    unsafe {
        let mut info = Info::default();
        // The FIFO-path dummies stay those of the speed the chip is programmed for (the previous init, or the 120 MHz reset
        // default) until the mode registers are written below: mode registers are read with the chip's current read latency.

        // 1. LDO, then MPLL (esp_clk_tree_mpll_acquire, esp_clk_tree_mpll_freq_set)
        let e = ldo::read_ldo_efuse();
        let (dref, mul) = ldo::ldo_unit1_dref_mul(ldo::LDO_PSRAM_MV, &e);
        (info.ldo_dref, info.ldo_mul) = (dref, mul);
        log(format_args!(
            "ldo: efuse blk_version={} vo2_dref={} vo2_mul={}; programming dref={dref} mul={mul} for {} mV on channel {}",
            e.blk_version,
            e.vo2_dref,
            e.vo2_mul,
            ldo::LDO_PSRAM_MV,
            ldo::LDO_PSRAM_CHANNEL
        ));
        ldo::ldo_psram_enable(dref, mul, mspi::delay_us);
        let (l, a) = ldo::ldo_psram_state();
        let f = ldo::ldo_fields(l, a);
        log(format_args!("ldo: now xpd={} sw_owner={} tieh={} dref={} mul={}", f[0], f[1], f[3], f[4], f[5]));
        if upto == Upto::Ldo {
            return Ok(info);
        }
        // The PSRAM core clock comes from the MPLL: stop it before the MPLL is reprogrammed (a re-init after another speed).
        modify32(regs::PERI_CLK_CTRL00, regs::CORE_CLOCK_EN, 0);
        pll::mpll_enable();
        let mpll = pll::mpll_configure(sp.mpll, 2_000_000).ok_or(Error::MpllCalibration)?;
        info.mpll_mhz = mpll;
        log(format_args!("mpll: configured {} MHz, analog registers read back {mpll} MHz", sp.mpll));
        if upto == Upto::Mpll {
            return Ok(info);
        }

        // 2. controller (esp_psram_impl_enable, after the MPLL)
        regs::apply(&regs::MODULE_CLOCK_ON);
        write32(regs::HP_RST_EN0, read32(regs::HP_RST_EN0) | regs::RST_AXI);
        write32(regs::HP_RST_EN0, read32(regs::HP_RST_EN0) | regs::RST_APB);
        write32(regs::HP_RST_EN0, read32(regs::HP_RST_EN0) & !regs::RST_APB);
        write32(regs::HP_RST_EN0, read32(regs::HP_RST_EN0) & !regs::RST_AXI);
        regs::apply(&regs::CLK_SRC_MPLL);
        regs::pin_drv_set(2);
        regs::apply(&regs::DQS_ON);
        regs::apply(&regs::CS_TIMING);
        // Both tables write every ECC bit: they survive a software reset, so an earlier image's ECC never lingers.
        regs::apply(if ecc == Ecc::On { &regs::ECC_ON } else { &regs::ECC_OFF });
        // reported from the registers, not from the request: a write that did not take fails the init
        let want = if ecc == Ecc::On { regs::EccState::On } else { regs::EccState::Off };
        let got = regs::ecc_read_back();
        info.ecc = got == regs::EccState::On;
        // the diagnostic chip reads follow what the controller does, whatever was asked
        map::set_ecc(info.ecc);
        regs::set_bus_clock(sp.mpll / sp.mhz);
        regs::apply(&regs::DLL_ON);
        log(format_args!(
            "ctrl: module clock on, reset, MPLL source, bus clock {} / {} = {} MHz (words {:#010x} / {:#010x} read back), DLL on",
            sp.mpll,
            sp.mpll / sp.mhz,
            sp.mhz,
            read32(regs::BUS_CLOCK_SPIMEM2),
            read32(regs::BUS_CLOCK_SPIMEM3)
        ));
        log(format_args!(
            "ctrl: ecc {} read back, {} wanted (ac {:#010x} ecc_ctrl {:#010x} pms0 {:#x} pms1 {:#x})",
            ecc_word(got),
            ecc_word(want),
            read32(regs::SPIMEM2 + 0x1A0),
            read32(regs::SPIMEM2 + 0x174),
            read32(regs::SPIMEM2 + 0x130),
            read32(regs::SPIMEM2 + 0x134)
        ));
        if got != want {
            return Err(Error::EccMismatch);
        }

        // 3. the chip: mode registers (latency codes, refresh 4x, burst), then the connection check
        // A failed earlier speed change can leave the chip at another latency than the dummies say: read MR0 with the dummy that
        // matches the chip before trusting any mode-register read (a no-op in the default build, and on the first init of a boot, when the
        // chip still has its power-on MR0 and the dummies are right by construction).
        if speed::KNOWN_REG_DUMMIES.len() > 1 && mspi::mode_programmed() {
            let picked =
                mspi::pick_reg_dummy(speed::KNOWN_REG_DUMMIES, mspi::reg_dummy(), &mut |d| mspi::read_regs_with(d));
            if picked != mspi::reg_dummy() {
                log(format_args!(
                    "chip: mode registers answer to read dummy {picked}, not {}: using it",
                    mspi::reg_dummy()
                ));
                mspi::set_reg_dummy(picked);
            }
        }
        info.modes_before = mspi::read_mode_regs();
        log(format_args!(
            "chip: modes before: mr0={:#04x} mr1={:#04x} mr2={:#04x} mr3={:#04x} mr4={:#04x} mr8={:#04x}",
            info.modes_before.mr0,
            info.modes_before.mr1,
            info.modes_before.mr2,
            info.modes_before.mr3,
            info.modes_before.mr4,
            info.modes_before.mr8
        ));
        mspi::init_mode_regs(sp.rd_lat, sp.wr_lat);
        mspi::set_timing(sp.rd_dummy, sp.rd_reg_dummy, sp.wr_dummy);
        if !mspi::check_connected() {
            return Err(Error::NotConnected);
        }
        info.modes = mspi::read_mode_regs();
        if !info.modes.matches_init(sp.rd_lat, sp.wr_lat) {
            log(format_args!(
                "chip: mode registers do not read back as written (rl {} wl {}): mr0={:#04x} mr1={:#04x} mr2={:#04x} mr4={:#04x} mr8={:#04x}",
                sp.rd_lat, sp.wr_lat, info.modes.mr0, info.modes.mr1, info.modes.mr2, info.modes.mr4, info.modes.mr8
            ));
            return Err(Error::ModeMismatch);
        }
        info.size_bytes = info.modes.size_bytes();
        info.usable_bytes = if info.ecc { regs::ecc_usable(info.size_bytes as usize) as u32 } else { info.size_bytes };
        log(format_args!(
            "chip: vendor={:#x} density={} ({} MB) good_die={} mr0={:#04x} mr4={:#04x} (refresh={}) mr8={:#04x}",
            info.modes.vendor_id(),
            info.modes.density(),
            info.size_bytes >> 20,
            info.modes.known_good_die(),
            info.modes.mr0,
            info.modes.mr4,
            info.modes.refresh(),
            info.modes.mr8
        ));
        if upto == Upto::Chip {
            return Ok(info);
        }

        // 4. AXI configuration and tuning (mspi_timing_psram_tuning)
        regs::apply(&regs::CONFIG_FOR_PSRAM);
        // AXI-side dummy cycles for this speed, always derived from `sp` (the table holds the 120 MHz values)
        let (rd_f, wr_f) = speed::axi_dummy_fields(&sp);
        modify32(regs::SPIMEM2 + 0x40, 0x0000_0FC0, rd_f);
        modify32(regs::SPIMEM2 + 0x40, 0x0FC0_0000, wr_f);
        log(format_args!(
            "ctrl: AXI dummies rd {} wr {} bits, SPIMEM2+0x40 = {:#010x} read back",
            sp.rd_dummy,
            sp.wr_dummy,
            read32(regs::SPIMEM2 + 0x40)
        ));
        set_psram_clock(sp.mpll, LOW_SPEED_MHZ);
        clear_tuning();
        mspi::write_data(&tune::REFERENCE, tune::TEST_ADDR);
        regs::apply(&[regs::VAR_DUMMY_FIFO_OFF]);
        set_psram_clock(sp.mpll, sp.mhz);
        let mut matches = || {
            let mut got = [0u32; tune::TEST_WORDS];
            mspi::read_data(&mut got, tune::TEST_ADDR);
            got == tune::REFERENCE
        };
        let t = tune::sweep(&mut matches);
        log(format_args!(
            "tune: phase eye {:?}; phase id {} (run {}{}), delay line id {} data {} dqs {} (run {}{}); good reads of 100 per delay line: {:?}",
            t.phase_good,
            t.phase_id,
            t.phase_run,
            if t.phase_ok { "" } else { ", FALLBACK" },
            t.delayline_id,
            t.data_dl,
            t.dqs_dl,
            t.delayline_run,
            if t.delayline_ok { "" } else { ", FALLBACK" },
            t.dl_good
        ));
        let mut t = t;
        if over.phase.is_some() || over.data_dl.is_some() || over.dqs_dl.is_some() {
            let phase = over.phase.unwrap_or(tune::PHASES[t.phase_id]);
            (t.data_dl, t.dqs_dl) = (over.data_dl.unwrap_or(t.data_dl), over.dqs_dl.unwrap_or(t.dqs_dl));
            regs::set_dqs_phase(phase);
            regs::set_delaylines(t.data_dl, t.dqs_dl);
            log(format_args!("tune: OVERRIDE phase {phase} data {} dqs {}", t.data_dl, t.dqs_dl));
        }
        set_psram_clock(sp.mpll, sp.mhz);
        regs::apply(&regs::VAR_DUMMY_ON);
        info.tuned = Some(t);
        if !t.phase_ok || !t.delayline_ok {
            return Err(Error::TuningFallback);
        }
        Ok(info)
    }
}
