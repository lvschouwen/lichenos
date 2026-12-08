//! The D-PHY PLL: M/N for a lane rate from the reference, and the test-interface writes that program it. Ported from
//! ESP-IDF v6.1 `mipi_dsi_hal_configure_phy_pll` (Apache-2.0) in integer maths, and the range table of
//! `esp_hal_lcd/esp32p4/mipi_dsi_periph.c`.

/// The PHY PLL reference on rev 1: PLL_F20M (SPLL 480 / 24).
pub const REF_MHZ: u32 = 20;
/// Two lanes at 1000 Mbps, as v2.
pub const LANE_MBPS: u32 = 1000;

/// (start, end inclusive, hsfreqrange) in Mbps.
const RANGES: [(u16, u16, u8); 39] = [
    (80, 89, 0x00),
    (90, 99, 0x10),
    (100, 109, 0x20),
    (110, 129, 0x01),
    (130, 139, 0x11),
    (140, 149, 0x21),
    (150, 169, 0x02),
    (170, 179, 0x12),
    (180, 199, 0x22),
    (200, 219, 0x03),
    (220, 239, 0x13),
    (240, 249, 0x23),
    (250, 269, 0x04),
    (270, 299, 0x14),
    (300, 329, 0x05),
    (330, 359, 0x15),
    (360, 399, 0x25),
    (400, 449, 0x06),
    (450, 499, 0x16),
    (500, 549, 0x07),
    (550, 599, 0x17),
    (600, 649, 0x08),
    (650, 699, 0x18),
    (700, 749, 0x09),
    (750, 799, 0x19),
    (800, 849, 0x29),
    (850, 899, 0x39),
    (900, 949, 0x0A),
    (950, 999, 0x1A),
    (1000, 1049, 0x2A),
    (1050, 1099, 0x3A),
    (1100, 1149, 0x0B),
    (1150, 1199, 0x1B),
    (1200, 1249, 0x2B),
    (1250, 1299, 0x3B),
    (1300, 1349, 0x0C),
    (1350, 1399, 0x1C),
    (1400, 1449, 0x2C),
    (1450, 1500, 0x3C),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pll {
    pub m: u32,
    pub n: u32,
    pub hsfreq: u8,
}

/// IDF's search: N with 5 <= f_ref / N <= 40 MHz, M = floor(rate * N / f_ref) and even, the smallest |rate - f_ref *
/// M / N| (first wins; it stops below 0.01 Mbps). The delta is compared in 1/1000 Mbps. `None` where IDF asserts.
pub fn configure(ref_mhz: u32, lane_mbps: u32) -> Option<Pll> {
    let (min_n, max_n) = ((ref_mhz / 40).max(1), ref_mhz / 5);
    let mut best: Option<(u32, u32, u32)> = None;
    for n in min_n..=max_n {
        let m = lane_mbps * n / ref_mhz;
        if m & 1 != 0 {
            continue;
        }
        let delta = (lane_mbps * n - ref_mhz * m) * 1000 / n;
        if best.is_none_or(|(d, _, _)| delta < d) {
            best = Some((delta, m, n));
            if delta < 10 {
                break;
            }
        }
    }
    let (_, m, n) = best.filter(|&(_, m, _)| m != 0)?;
    let hsfreq = RANGES.iter().find(|r| (r.0 as u32..=r.1 as u32).contains(&lane_mbps))?.2;
    Some(Pll { m, n, hsfreq })
}

/// The (PHY register, value) writes in IDF's order.
pub fn writes(p: &Pll, lane_mbps: u32) -> [(u8, u8); 6] {
    let m1 = p.m - 1;
    [
        (0x44, p.hsfreq << 1),
        (0x22, if lane_mbps >= 1000 { 0x88 } else { 0x80 }), // the 1-1.5 Gbps analog support
        (0x19, 0x30),                                        // use the N and M of 0x17 and 0x18
        (0x17, (p.n - 1) as u8),
        (0x18, (m1 & 0x1F) as u8),
        (0x18, 0x80 | ((m1 >> 5) & 0x0F) as u8),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_lane_rate_is_m50_n1() {
        let p = configure(REF_MHZ, LANE_MBPS).unwrap();
        assert_eq!(p, Pll { m: 50, n: 1, hsfreq: 0x2A });
        assert_eq!(
            writes(&p, LANE_MBPS),
            [(0x44, 0x54), (0x22, 0x88), (0x19, 0x30), (0x17, 0x00), (0x18, 0x11), (0x18, 0x81)]
        );
    }

    #[test]
    fn other_rates_follow_the_search() {
        // 20 MHz ref, 970 Mbps: n=1 m=48 (delta 10), n=2 m=97 odd, n=3 m=145 odd, n=4 m=194 (delta 0): N=4 wins.
        assert_eq!(configure(20, 970), Some(Pll { m: 194, n: 4, hsfreq: 0x1A }));
        assert_eq!(writes(&configure(20, 970).unwrap(), 970)[1], (0x22, 0x80));
        // outside the table: none, as IDF would leave hsfreq 0 (we refuse instead)
        assert_eq!(configure(20, 1600), None);
        assert_eq!(configure(4, 1000), None); // no N in range
    }
}
