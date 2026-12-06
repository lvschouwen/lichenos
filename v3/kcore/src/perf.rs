//! Percentiles and time conversion for the PERF lines (#612). Pure. Checkpoint 3 adds timer jitter and microseconds
//! with two decimals, since a polled cross-core round trip is near 1 us at full clock.
use crate::timebase;
use core::fmt;

/// Median and 95th percentile (nearest rank) of `v`, sorting it in place. None for an empty slice.
pub fn median_p95(v: &mut [u32]) -> Option<(u32, u32)> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let n = v.len();
    let p95 = v[(n * 95).div_ceil(100) - 1];
    Some((v[n / 2], p95))
}

/// Nanoseconds for `ticks` at `hz`, rounded down (u64: no overflow for any u32 tick count at any plausible clock).
pub fn ticks_to_ns(ticks: u32, hz: u64) -> u64 {
    if hz == 0 {
        return 0;
    }
    ticks as u64 * 1_000_000_000 / hz
}

/// CPU clock in Hz from a cycle delta and a delta of a reference timebase running at `ref_hz`.
pub fn clock_hz(cycles: u32, ref_ticks: u32, ref_hz: u64) -> u64 {
    if ref_ticks == 0 {
        return 0;
    }
    cycles as u64 * ref_hz / ref_ticks as u64
}

/// The worst distance of a tick gap from the nominal period: max(period - gap_min, gap_max - period).
pub fn jitter_max(period: u64, gap_min: u64, gap_max: u64) -> u64 {
    period.saturating_sub(gap_min).max(gap_max.saturating_sub(period))
}

/// mtime ticks at the measured mtime rate (Hz, #654) shown as microseconds with two decimals (`1.85`), rounded to
/// the nearest hundredth.
#[derive(Clone, Copy)]
pub struct Us {
    pub ticks: u64,
    pub hz: u64,
}
impl fmt::Display for Us {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Us100(timebase::ticks_to_us100(self.ticks, self.hz)).fmt(f)
    }
}

/// Hundredths of a microsecond, shown as `x.yy`.
#[derive(Clone, Copy)]
pub struct Us100(pub u64);
impl fmt::Display for Us100 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:02}", self.0 / 100, self.0 % 100)
    }
}

/// CPU cycles at `hz` as hundredths of a microsecond, rounded (0 for an unknown clock). The cross-core round trip
/// is a few hundred cycles, too few for mtime's resolution at the ROM clock (25 ns at 40 MHz), so the RTT row counts
/// mcycle.
pub fn cycles_to_us100(cycles: u32, hz: u64) -> u64 {
    if hz == 0 {
        return 0;
    }
    (cycles as u64 * 100_000_000 + hz / 2) / hz
}

/// MB/s in hundredths from bytes moved in `us` microseconds (1 MB = 10^6 bytes, as #648's perf lab counts). 0 for no
/// time.
pub fn mb_s_x100(bytes: u64, us: u64) -> u64 {
    if us == 0 {
        return 0;
    }
    (bytes as u128 * 100 / us as u128) as u64
}

/// Frames per second in hundredths for a frame time of `us` microseconds (#689); 0 for no time.
pub fn fps_x100(us: u64) -> u64 {
    if us == 0 {
        return 0;
    }
    100_000_000 / us
}

/// `part` of `whole` in hundredths of a percent, at most 100.00 (#689: a core's busy share); 0 for no `whole`.
pub fn pct_x100(part: u64, whole: u64) -> u64 {
    if whole == 0 {
        return 0;
    }
    (part as u128 * 10_000 / whole as u128).min(10_000) as u64
}

/// Microseconds, shown as milliseconds with three decimals (`1.234`): a metric whose target is in ms (#663). A u32:
/// 71 minutes of microseconds, and 32-bit division is a few instructions on this core where 64-bit is a library call.
#[derive(Clone, Copy)]
pub struct Ms3(pub u32);
impl fmt::Display for Ms3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:03}", self.0 / 1000, self.0 % 1000)
    }
}

/// CPU cycles at `hz` as whole microseconds, rounded (0 for an unknown clock).
pub fn cycles_to_us(cycles: u32, hz: u64) -> u64 {
    if hz == 0 {
        return 0;
    }
    (cycles as u64 * 1_000_000 + hz / 2) / hz
}

/// Microseconds from the stage's jump to `kernel ready` (#663): the mtime ticks from the BootInfo stamp to the boot
/// epoch's start, at that epoch's rate (mtime changes rate at the 360 MHz switch, so the later part is the kernel
/// clock's own `since_epoch_us`). None for a stamp after the epoch start or an unknown rate: no number is better than
/// a wrong one. One 64-bit division only (this is in the prod image); saturates at `u32::MAX` (71 minutes).
pub fn jump_to_ready_us(jump_mtime: u64, epoch_mtime0: u64, epoch_hz: u64, since_epoch_us: u64) -> Option<u32> {
    let ticks = epoch_mtime0.checked_sub(jump_mtime)?;
    let gap = ticks.saturating_mul(1_000_000).checked_div(epoch_hz)?;
    Some(u32::try_from(gap.saturating_add(since_epoch_us)).unwrap_or(u32::MAX))
}

/// The CPU clock in Hz from a cycle delta and the mtime delta over the same window, at the mtime rate `mtime_hz`.
/// 0 for an empty window.
pub fn hz_from(cycle_delta: u32, mtime_delta: u64, mtime_hz: u64) -> u64 {
    (cycle_delta as u64 * mtime_hz).checked_div(mtime_delta).unwrap_or(0)
}

/// The fault-containment samples (#663) as the PERF line prints them, at the CPU clock `hz`.
pub struct FaultStats {
    pub n: usize,
    pub median_cycles: u32,
    pub median_us100: u64,
    pub p95_us100: u64,
    pub min_us100: u64,
    pub max_us100: u64,
    /// The p95 in whole microseconds, for `Ms3` (`p95_ms`).
    pub p95_us: u32,
}

/// Statistics of fault samples in cycles (sorts `s`); None without samples.
pub fn fault_stats(s: &mut [u32], hz: u64) -> Option<FaultStats> {
    let (med, p95) = median_p95(s)?;
    let (lo, hi) = (s[0], s[s.len() - 1]); // sorted by median_p95
    Some(FaultStats {
        n: s.len(),
        median_cycles: med,
        median_us100: cycles_to_us100(med, hz),
        p95_us100: cycles_to_us100(p95, hz),
        min_us100: cycles_to_us100(lo, hz),
        max_us100: cycles_to_us100(hi, hz),
        p95_us: cycles_to_us(p95, hz) as u32,
    })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::format;

    #[test]
    fn percentiles_use_nearest_rank() {
        assert_eq!(median_p95(&mut []), None);
        assert_eq!(median_p95(&mut [7]), Some((7, 7)));
        let mut v: [u32; 20] = core::array::from_fn(|i| (20 - i) as u32);
        assert_eq!(median_p95(&mut v), Some((11, 19)));
        let mut v: [u32; 100] = core::array::from_fn(|i| i as u32 + 1);
        assert_eq!(median_p95(&mut v), Some((51, 95)));
    }

    #[test]
    fn time_and_clock_conversion() {
        assert_eq!(ticks_to_ns(40, 40_000_000), 1000);
        assert_eq!(ticks_to_ns(u32::MAX, 40_000_000), 107_374_182_375);
        assert_eq!(clock_hz(400_000, 40_000, 40_000_000), 400_000_000);
        assert_eq!(clock_hz(1, 0, 40_000_000), 0);
    }
    #[test]
    fn jitter_from_the_checkpoint_1_run() {
        // gap min/max 39928/40002 at a 40000 period: 72 ticks = 1.80 us at the 40 MHz that run measured.
        assert_eq!(jitter_max(40_000, 39_928, 40_002), 72);
        assert_eq!(format!("{}", Us { ticks: 72, hz: 40_000_000 }), "1.80");
        assert_eq!(jitter_max(100, 100, 100), 0);
    }
    #[test]
    fn cycles_as_microseconds() {
        assert_eq!(cycles_to_us100(360, 360_000_000), 100); // 1 us at 360 MHz
        assert_eq!(cycles_to_us100(36, 360_000_000), 10);
        assert_eq!(cycles_to_us100(u32::MAX, 40_000_000), 10_737_418_238); // 107.37 s
        assert_eq!(cycles_to_us100(5, 0), 0);
        assert_eq!(format!("{}", Us100(1234)), "12.34");
    }
    #[test]
    fn formats_microseconds() {
        let at = |ticks, hz| format!("{}", Us { ticks, hz });
        assert_eq!(at(0, 40_000_000), "0.00");
        assert_eq!(at(1, 40_000_000), "0.03"); // 25 ns rounds to 0.03
        assert_eq!(at(40, 40_000_000), "1.00");
        assert_eq!(at(2000, 40_000_000), "50.00");
        assert_eq!(at(41, 40_000_000), "1.03");
        // At 360 MHz the same tick counts are nine times shorter.
        assert_eq!(at(360, 360_000_000), "1.00");
        assert_eq!(at(2000, 360_000_000), "5.56");
        assert_eq!(at(5, 0), "0.00");
    }
    #[test]
    fn gfx_bench_rates() {
        // 4 MB in 37 736 us is #648 C1's 111.3 MB/s read; 16.0 ms per frame is 62.50 fps
        assert_eq!(mb_s_x100(4 << 20, 37_736), 11_114);
        assert_eq!(mb_s_x100(1, 0), 0);
        assert_eq!(fps_x100(16_000), 6_250);
        assert_eq!(fps_x100(0), 0);
        assert_eq!(format!("{}", Us100(fps_x100(33_333))), "30.00");
        assert_eq!(pct_x100(250, 1000), 2_500);
        assert_eq!(pct_x100(2000, 1000), 10_000); // clamped
        assert_eq!(pct_x100(1, 0), 0);
        // a whole second of PSRAM at the 120 MHz x16 DDR wire rate does not overflow
        assert_eq!(mb_s_x100(480_000_000, 1_000_000), 48_000);
    }

    #[test]
    fn same_cycles_scale_with_the_cpu_clock() {
        // #663: the fault samples are mcycle; a CPU at 120 MHz takes three times as long as at 360 MHz for them, so
        // converting at the wrong clock (the mtime rate, say) is off by exactly that factor.
        assert_eq!(cycles_to_us100(7200, 360_000_000), 2000);
        assert_eq!(cycles_to_us100(7200, 120_000_000), 6000);
        assert_eq!(cycles_to_us(7200, 120_000_000), 3 * cycles_to_us(7200, 360_000_000));
    }
    #[test]
    fn fault_containment_units() {
        // 1800 cycles at 360 MHz are 5 us; 36 000 are 100 us, written as ms with three decimals.
        assert_eq!(cycles_to_us(1800, 360_000_000), 5);
        assert_eq!(cycles_to_us(36_000, 360_000_000), 100);
        assert_eq!(cycles_to_us(5, 0), 0);
        assert_eq!(format!("{}", Ms3(cycles_to_us(36_000, 360_000_000) as u32)), "0.100");
        assert_eq!(format!("{}", Ms3(1_234_567)), "1234.567");
        assert_eq!(format!("{}", Ms3(0)), "0.000");
    }
    #[test]
    fn jump_to_ready_adds_the_two_clock_generations() {
        // 2 ms of boot clock (40 MHz) between the jump and the epoch start, then 600 ms of kernel clock.
        assert_eq!(jump_to_ready_us(1_000, 81_000, 40_000_000, 600_000), Some(2_000 + 600_000));
        assert_eq!(jump_to_ready_us(0, u64::MAX, 40_000_000, 0), Some(u32::MAX));
        // saturates
    }
    #[test]
    fn jump_to_ready_has_no_number_for_a_bad_stamp() {
        // a stamp after the epoch start, or an unknown rate: no line, not a made-up gap of 0
        assert_eq!(jump_to_ready_us(90_000, 81_000, 40_000_000, 600_000), None);
        assert_eq!(jump_to_ready_us(0, 40_000_000, 0, 7), None);
    }
    #[test]
    fn cpu_clock_from_a_window() {
        // 2 ms at mtime 360 MHz: 720 000 mtime ticks, the same in CPU cycles
        assert_eq!(hz_from(720_000, 720_000, 360_000_000), 360_000_000);
        // mtime at 16 MHz (a boot clock), CPU 120 MHz: 32 000 ticks and 240 000 cycles in 2 ms
        assert_eq!(hz_from(240_000, 32_000, 16_000_000), 120_000_000);
        assert_eq!(hz_from(5, 0, 16_000_000), 0);
    }
    #[test]
    fn fault_stats_follow_the_clock_they_are_given() {
        let mk = || [3600u32, 7200, 7200, 10_800, 36_000];
        let a = fault_stats(&mut mk(), 360_000_000).unwrap();
        assert_eq!((a.n, a.median_cycles, a.median_us100, a.min_us100, a.max_us100), (5, 7200, 2000, 1000, 10_000));
        assert_eq!(format!("{}", Ms3(a.p95_us)), "0.100"); // 36 000 cycles = 100 us
                                                           // the same cycles at 16 MHz are 22.5 times as long: the wrong clock would show here
        let b = fault_stats(&mut mk(), 16_000_000).unwrap();
        assert_eq!(b.median_us100, 45_000);
        assert_eq!(format!("{}", Ms3(b.p95_us)), "2.250");
        assert!(fault_stats(&mut [], 360_000_000).is_none());
    }
}
