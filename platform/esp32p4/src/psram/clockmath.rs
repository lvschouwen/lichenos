//! Pure arithmetic of the CPU clock bring-up (probe-psram/src/clock.rs), kept here so the host tests cover it.

/// dbias from the eFuse field and IDF's rule (`pmu_param.c` get_act_hp_dbias / get_act_lp_dbias): 0 = not calibrated, use
/// the default; else field + `add` (16 for HP, 20 for LP), at most 31.
pub const fn dbias(efuse_field: u32, add: u32, default: u32) -> u32 {
    if efuse_field == 0 {
        default
    } else if efuse_field + add > 31 {
        31
    } else {
        efuse_field + add
    }
}

/// Gate of `get_act_*_dbias`: block version >= 2 and not 100.
pub const fn dbias_calibrated(blk_version: u32) -> bool {
    blk_version >= 2 && blk_version != 100
}

/// CPU MHz from mcycle cycles counted over `ticks` SYSTIMER ticks (16 MHz, the XTAL-derived timer: independent of the CPU
/// clock, unlike the CLINT mtime which runs at the CPU clock on this chip).
pub fn mhz_from_systimer(cycles: u32, ticks: u32) -> u32 {
    if ticks == 0 {
        return 0;
    }
    (cycles as u64 * 16 / ticks as u64) as u32
}

/// APS256XXN tCEM (CE# low pulse width, max) at standard temperature, datasheet Rev 1.5 Table 30: 4 us (1 us at extended
/// temperature, which the badge does not run at). A burst longer than this blocks the device's own refresh (#917).
pub const TCEM_MAX_NS: u32 = 4000;
/// APS256XXN tCPH (CE# high between bursts, min): 15 / 18 / 24 ns for the 133 / 166 / 200 MHz speed grades. The 200 MHz
/// grade's 24 ns is the strictest, so it holds for any grade the part may be (the badge's grade is not marked).
pub const TCPH_MIN_NS: u32 = 24;
/// Clocks of one burst that move no data: command, address and the two latency counts at LC5 (model, #917 diagnosis).
pub const BURST_OVERHEAD_CLK: u32 = 13;
/// x16 DDR: two bytes per edge, four per clock.
pub const BYTES_PER_CLK: u32 = 4;

/// The longest CE#-low time, in picoseconds, of one burst that runs to the page corner: the controller splices sequential
/// AXI requests up to `page_bytes` (`SPI_MEM_S_SMEM_PAGE_SIZE`: 256 << field) into one burst.
pub const fn max_burst_ps(page_bytes: u32, mhz: u32) -> u64 {
    let clks = (page_bytes / BYTES_PER_CLK + BURST_OVERHEAD_CLK) as u64;
    clks * 1_000_000 / mhz as u64
}

/// The CE#-high time between bursts, in picoseconds: `SPI_MEM_S_SMEM_CS_HOLD_DELAY` + 1 MSPI core clocks (the core clock
/// is the MPLL, `mpll_mhz`).
pub const fn cs_high_ps(cs_hold_delay_field: u32, mpll_mhz: u32) -> u64 {
    (cs_hold_delay_field as u64 + 1) * 1_000_000 / mpll_mhz as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::psram::regs::{CS_AND_ECC, SPIMEM2};
    use crate::psram::speed::SPEED_120;

    /// The value of the field `mask` of register `addr` in the CS_AND_ECC table (the one op that owns exactly that field).
    fn field(addr: usize, mask: u32) -> u32 {
        let mut hits = CS_AND_ECC.iter().filter(|op| op.0 == addr && op.1 == mask);
        let op = hits.next().expect("the table sets the field");
        assert!(hits.next().is_none(), "the table sets the field once");
        op.2 >> mask.trailing_zeros()
    }

    #[test]
    fn the_120_config_meets_tcem_and_tcph() {
        let page = 256 << field(SPIMEM2 + 0x174, 0x000C_0000); // SPI_MEM_S_SMEM_PAGE_SIZE [19:18]
        let burst = max_burst_ps(page, SPEED_120.mhz);
        assert!(burst < TCEM_MAX_NS as u64 * 1000, "a {page} B burst is {burst} ps against {TCEM_MAX_NS} ns");
        let high = cs_high_ps(field(SPIMEM2 + 0x1A0, 0x7E00_0000), SPEED_120.mpll); // SMEM_CS_HOLD_DELAY [30:25]
        assert!(high >= TCPH_MIN_NS as u64 * 1000, "CE# high {high} ps against {TCPH_MIN_NS} ns");
    }

    #[test]
    fn the_model_fails_the_old_values_and_passes_the_new() {
        // 2048 B at 120 MHz: (512 + 13) clocks = 4.375 us, over tCEM; 1024 B: 2.24 us. 3 clocks at 480 MHz = 6.25 ns.
        assert!(max_burst_ps(2048, 120) > TCEM_MAX_NS as u64 * 1000);
        assert!(max_burst_ps(1024, 120) < TCEM_MAX_NS as u64 * 1000);
        assert_eq!(cs_high_ps(2, 480), 6_250);
        assert!(cs_high_ps(10, 480) < TCPH_MIN_NS as u64 * 1000); // 11 clocks = 22.9 ns: one short
        assert!(cs_high_ps(11, 480) >= TCPH_MIN_NS as u64 * 1000); // 12 clocks = 25 ns
    }

    #[test]
    fn dbias_rule_follows_pmu_param() {
        assert_eq!(dbias(0, 16, 24), 24);
        assert_eq!(dbias(5, 16, 24), 21);
        assert_eq!(dbias(15, 16, 24), 31);
        assert_eq!(dbias(10, 20, 29), 30);
        assert_eq!(dbias(12, 20, 29), 31);
        assert!(dbias_calibrated(3) && dbias_calibrated(102) && !dbias_calibrated(100) && !dbias_calibrated(1));
    }

    #[test]
    fn mhz_from_systimer_ticks() {
        assert_eq!(mhz_from_systimer(360_000, 16_000), 360); // 1 ms
        assert_eq!(mhz_from_systimer(40_000, 16_000), 40);
        assert_eq!(mhz_from_systimer(1, 0), 0);
    }
}
