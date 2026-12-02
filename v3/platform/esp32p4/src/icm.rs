//! The AXI ICM address-hole INFO decoding (icm_sys_reg.h, #684), pure so the host tests run it; `trap::icm_record`
//! reads the registers.

/// ICM_INT_RAW: bit 1 = SYS addrhole (a master), bit 2 = CPU addrhole.
pub const ICM_SYS_HOLE: u32 = 1 << 1;
pub const ICM_CPU_HOLE: u32 = 1 << 2;

/// A decoded SYS addrhole INFO word (ICM_SYS_ADDRHOLE_INFO_REG): the master id is a 4-bit CID (the ICM's master) and a
/// 4-bit UID (inside it); `illegal` = bit 8 (an illegal address; clear = an access without permission), `secure` = bit 9.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HoleInfo {
    pub cid: u8,
    pub uid: u8,
    pub illegal: bool,
    pub secure: bool,
}
pub const fn hole_info(info: u32) -> HoleInfo {
    HoleInfo {
        cid: ((info >> 4) & 0xF) as u8,
        uid: (info & 0xF) as u8,
        illegal: info & (1 << 8) != 0,
        secure: info & (1 << 9) != 0,
    }
}
/// The ICM's name for a master CID (icm_sys_reg.h): 1 cache, 5/6 the DW-GDMA's two AXI masters (the display scan-out
/// DMA, #684), 8 AXI PDMA, 0xA DMA2D, 0xB/0xC H264.
pub const fn icm_master(cid: u8) -> &'static str {
    match cid {
        0x1 => "cache",
        0x5 => "gdma-mst1",
        0x6 => "gdma-mst2",
        0x8 => "axi-pdma",
        0xA => "dma2d",
        0xB => "h264-mst1",
        0xC => "h264-mst2",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sys_hole_info_decodes_the_master() {
        // CID 5 (DW-GDMA master 1) UID 2, without permission.
        assert_eq!(hole_info(0x52), HoleInfo { cid: 5, uid: 2, illegal: false, secure: false });
        assert_eq!(icm_master(hole_info(0x52).cid), "gdma-mst1");
        assert_eq!(hole_info(0x360), HoleInfo { cid: 6, uid: 0, illegal: true, secure: true });
        assert_eq!(icm_master(hole_info(0x360).cid), "gdma-mst2");
        assert_eq!(icm_master(0xF), "unknown");
    }
}
