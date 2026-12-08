//! The AXI ICM SYS address-hole INFO word (icm_sys_reg.h, #684), split into its raw fields; pure so the host tests run
//! it. `trap::icm_record` reads the registers.

/// ICM_INT_RAW: bit 1 = SYS addrhole (a master), bit 2 = CPU addrhole.
pub const ICM_SYS_HOLE: u32 = 1 << 1;
pub const ICM_CPU_HOLE: u32 = 1 << 2;

/// ICM_SYS_ADDRHOLE_INFO_REG, split but not interpreted (review-684 L3): `id` = bits 0..7, the master id; `b8`, `b9`
/// = bits 8 and 9. Bench-owed: icm_sys_reg.h names bit 8 `_WR` while other sources read it as illegal address vs no
/// permission, names bit 9 secure, and the CID/UID nibble order inside `id` (IDF: CID 5/6 = the DW-GDMA's AXI masters)
/// is unproven. A bench row with a deliberate DMA hole settles them; until then the dump prints the raw fields only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HoleInfo {
    pub id: u8,
    pub b8: bool,
    pub b9: bool,
}
pub const fn hole_info(info: u32) -> HoleInfo {
    HoleInfo { id: (info & 0xFF) as u8, b8: info & (1 << 8) != 0, b9: info & (1 << 9) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sys_hole_info_splits_the_raw_fields() {
        assert_eq!(hole_info(0x52), HoleInfo { id: 0x52, b8: false, b9: false });
        assert_eq!(hole_info(0x360), HoleInfo { id: 0x60, b8: true, b9: true });
        assert_eq!(hole_info(0xFFFF_FC00), HoleInfo { id: 0, b8: false, b9: false });
    }
}
