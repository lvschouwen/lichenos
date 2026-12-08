//! VDD_MIPI_DPHY: LDO channel 3 (unit 2) at 2500 mV, as v2 acquires it (`esp_ldo_acquire_channel({3, 2500})`).
//! The (dref, mul) search is ESP-IDF v6.1 `ldo_ll_voltage_to_dref_mul` (Apache-2.0) for unit 2, with the eFuse
//! calibration constants K, Vos and C of `rd_mac_sys_3`. The PSRAM rail's unit 1 has its own port in `psram::ldo`.

pub const VO3_MV: i32 = 2500;

/// The eFuse fields unit 2 consults, raw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vo3Efuse {
    /// BLK_VERSION_MAJOR * 100 + BLK_VERSION_MINOR (`rd_mac_sys_2` [12:11], [10:8]).
    pub blk_version: u32,
    /// `ldo_vo3_k` [13:6], `ldo_vo3_vos` [19:14], `ldo_vo3_c` [25:20] of `rd_mac_sys_3`.
    pub k: u8,
    pub vos: u8,
    pub c: u8,
}

pub fn decode_efuse(rd_mac_sys_2: u32, rd_mac_sys_3: u32) -> Vo3Efuse {
    Vo3Efuse {
        blk_version: ((rd_mac_sys_2 >> 11) & 3) * 100 + ((rd_mac_sys_2 >> 8) & 7),
        k: ((rd_mac_sys_3 >> 6) & 0xFF) as u8,
        vos: ((rd_mac_sys_3 >> 14) & 0x3F) as u8,
        c: ((rd_mac_sys_3 >> 20) & 0x3F) as u8,
    }
}

/// (K, Vos, C) in 1/1000, IDF's fixed point: the defaults unless the block version is at least 1 and the field is
/// non-zero. The fields are sign-magnitude around an offset.
pub fn constants(e: &Vo3Efuse) -> (i32, i32, i32) {
    let (mut k, mut vos, mut c) = (1000, 0, 1000);
    if e.blk_version >= 1 {
        let (ek, ev, ec) = (e.k as i32, e.vos as i32, e.c as i32);
        if ek != 0 {
            k = if ek & 0x80 != 0 { 975 - (ek & 0x7F) } else { 975 + ek };
        }
        if ev != 0 {
            vos = if ev & 0x20 != 0 { -(ev & 0x1F) - 3 } else { ev - 3 };
        }
        if ec != 0 {
            c = if ec & 0x20 != 0 { 990 - (ec & 0x1F) } else { 990 + ec };
        }
    }
    (k, vos, c)
}

/// The (dref, mul) whose output is closest to `mv`; the first minimum wins, as IDF's loop. i32 holds every term:
/// at most (38 * 1102 + 20 * 28) * (4000 + 7 * 1021) < 5e8.
pub fn dref_mul(mv: i32, e: &Vo3Efuse) -> (u8, u8) {
    let (k, vos, c) = constants(e);
    let mut best = (0u8, 0u8);
    let mut min_diff = 400_000_000;
    for dref in 0u8..16 {
        let d = dref as i32;
        let vref_20 = if d < 9 { 10 + d } else { 20 + (d - 9) * 2 };
        for mul in 0u8..8 {
            let vout = (vref_20 * k + 20 * vos) * (4000 + mul as i32 * c);
            let diff = (mv * 80_000 - vout).abs();
            if diff < min_diff {
                min_diff = diff;
                best = (dref, mul);
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn fuse(blk_version: u32, k: u8, vos: u8, c: u8) -> Vo3Efuse {
        Vo3Efuse { blk_version, k, vos, c }
    }

    #[test]
    fn uncalibrated_2500_is_exactly_2v5() {
        // vref 20 * (4 + 6) / 80 = 2.5 V
        assert_eq!(dref_mul(VO3_MV, &fuse(0, 0, 0, 0)), (9, 6));
        assert_eq!(dref_mul(VO3_MV, &fuse(1, 0, 0, 0)), (9, 6));
    }

    #[test]
    fn golden_values_from_idf_compiled_on_a_host() {
        // ldo_ll_voltage_to_dref_mul's arithmetic built with gcc and run with these fields (scratch program, #684).
        assert_eq!(dref_mul(2500, &fuse(0, 0x30, 0x05, 0x10)), (9, 6)); // block version 0: fields ignored
        assert_eq!(dref_mul(2500, &fuse(1, 0x30, 0x05, 0x10)), (13, 3));
        assert_eq!(dref_mul(2500, &fuse(1, 0xA5, 0x25, 0x3F)), (10, 6));
        assert_eq!(dref_mul(2500, &fuse(1, 0x7F, 0x1F, 0x1F)), (10, 4));
        assert_eq!(dref_mul(2500, &fuse(1, 0xFF, 0x3F, 0x3F)), (13, 5));
        assert_eq!(dref_mul(2500, &fuse(1, 0x19, 0, 0)), (9, 6));
        assert_eq!(dref_mul(1800, &fuse(1, 0x99, 0x21, 0x30)), (10, 3));
    }

    #[test]
    fn efuse_fields_decode() {
        // major 1 minor 2; k 0xA5 [13:6], vos 0x25 [19:14], c 0x3F [25:20]
        let e = decode_efuse((1 << 11) | (2 << 8), (0xA5 << 6) | (0x25 << 14) | (0x3F << 20));
        assert_eq!(e, fuse(102, 0xA5, 0x25, 0x3F));
        // neighbouring bits do not leak in
        let e = decode_efuse(!0x1F00, !0x03FF_FFC0);
        assert_eq!(e, fuse(0, 0, 0, 0));
    }

    #[test]
    fn constants_follow_the_sign_bits() {
        assert_eq!(constants(&fuse(1, 0x85, 0x21, 0x21)), (970, -4, 989));
        assert_eq!(constants(&fuse(1, 0x05, 0x01, 0x01)), (980, -2, 991));
    }
}
