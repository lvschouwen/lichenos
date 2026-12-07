//! Quad-enable for the C6's flash (#735, directive §4): which parts may be switched to QIO, and the one status bit that
//! changes. An allowlist, never a default: IDF's catch-all entry (`flash_qio_mode.c`, "default flash chip QIO": write
//! SR2 bit 1 with 0x31 on any unknown part) is left out on purpose, since on a part without that mechanism the same
//! write can set a protection or OTP-lock bit. #584 holds no findings for the badge's part, so the first bench run
//! reports the JEDEC ID and an unlisted part stays on DIO with `reason=unknown-part`.
//!
//! The rows are IDF v6.1's `bootloader_flash_qe_support_list_default` entries with their own read and write commands
//! (the XM25QU64A row is left out: it needs an OTP-mode status read this stage does not have):
//!
//! | part | mfg | id/mask | status read | write | QE | datasheet |
//! |------|-----|---------|-------------|-------|----|-----------|
//! | MXIC MX25L/MX25U | 0xC2 | 0x2000/0xFF00 | RDSR 05h | WRSR 01h, 8 bit | SR bit 6 | MX25L6433F status register, QE bit 6 |
//! | ISSI IS25LP/WP | 0x9D | 0x4000/0xCF00 | RDSR 05h | WRSR 01h, 8 bit | SR bit 6 | IS25LP064A status register, QE bit 6 |
//! | Winbond W25Q..JV | 0xEF | 0x4000/0xFF00 | 05h + 35h | WRSR 01h, 16 bit | SR2 bit 1 (S9) | W25Q64JV status register 2, QE (S9); WRSR 01h takes two bytes |
//! | GigaDevice GD25LQ | 0xC8 | 0x6000/0xFF00 | 05h + 35h | WRSR 01h, 16 bit | SR2 bit 1 (S9) | GD25LQ64C status register, QE (S9) |
//! | TH | 0xCD | 0x6000/0xFF00 | 05h + 35h | WRSR 01h, 16 bit | SR2 bit 1 (S9) | IDF row only (as GD) |

/// How the QE bit is read and written. The status word is SR1 | SR2 << 8 in either case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QeMethod {
    /// QE is SR1 bit 6; WRSR (01h) takes SR1 alone.
    Sr1Bit6,
    /// QE is SR2 bit 1 (status bit 9); WRSR (01h) takes SR1 then SR2.
    Sr2Bit1Wrsr16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QePart {
    pub name: &'static str,
    pub mfg: u8,
    pub id: u16,
    pub mask: u16,
    pub method: QeMethod,
}

pub const QE_PARTS: [QePart; 5] = [
    QePart { name: "MXIC", mfg: 0xC2, id: 0x2000, mask: 0xFF00, method: QeMethod::Sr1Bit6 },
    QePart { name: "ISSI", mfg: 0x9D, id: 0x4000, mask: 0xCF00, method: QeMethod::Sr1Bit6 },
    QePart { name: "WinBond", mfg: 0xEF, id: 0x4000, mask: 0xFF00, method: QeMethod::Sr2Bit1Wrsr16 },
    QePart { name: "GD", mfg: 0xC8, id: 0x6000, mask: 0xFF00, method: QeMethod::Sr2Bit1Wrsr16 },
    QePart { name: "TH", mfg: 0xCD, id: 0x6000, mask: 0xFF00, method: QeMethod::Sr2Bit1Wrsr16 },
];

pub const OP_RDID: u8 = 0x9F;
pub const OP_RDSR: u8 = 0x05;
pub const OP_RDSR2: u8 = 0x35;
pub const OP_RDSR3: u8 = 0x15;
pub const OP_WREN: u8 = 0x06;
pub const OP_WRSR: u8 = 0x01;
/// Status bit 0: write in progress.
pub const SR_WIP: u32 = 1;

/// The allowlist row for a JEDEC ID (manufacturer << 16 | type << 8 | capacity), or why there is none.
pub fn qe_part(jedec: Option<u32>) -> Result<&'static QePart, crate::c6::FlashReason> {
    use crate::c6::FlashReason;
    let j = match jedec {
        Some(j) if j != 0 && j & 0xFF_FFFF != 0xFF_FFFF => j,
        _ => return Err(FlashReason::IdUnstable),
    };
    let mfg = (j >> 16) as u8;
    let id = j as u16;
    QE_PARTS.iter().find(|p| p.mfg == mfg && id & p.mask == p.id & p.mask).ok_or(FlashReason::UnknownPart)
}

impl QeMethod {
    /// The QE bit in the SR1 | SR2 << 8 word.
    pub const fn bit(self) -> u32 {
        match self {
            QeMethod::Sr1Bit6 => 1 << 6,
            QeMethod::Sr2Bit1Wrsr16 => 1 << 9,
        }
    }
    /// Does this method need SR2 (35h) read?
    pub const fn reads_sr2(self) -> bool {
        matches!(self, QeMethod::Sr2Bit1Wrsr16)
    }
    pub fn is_set(self, status: u32) -> bool {
        status & self.bit() != 0
    }
    /// The WRSR (01h) payload that sets QE and keeps every other status bit as read: (bits, data, first byte in the
    /// low byte as SPI sends it). `None` when QE is already set: no write at all (a non-volatile write, wear and a
    /// power-loss window, only when needed).
    pub fn write_for(self, status: u32) -> Option<(u8, u32)> {
        if self.is_set(status) {
            return None;
        }
        Some(match self {
            QeMethod::Sr1Bit6 => (8, (status & 0xFF) | self.bit()),
            QeMethod::Sr2Bit1Wrsr16 => (16, (status & 0xFFFF) | self.bit()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c6::FlashReason;

    #[test]
    fn listed_parts_are_found_and_nothing_else() {
        assert_eq!(qe_part(Some(0xEF_4017)).unwrap().name, "WinBond");
        assert_eq!(qe_part(Some(0xC2_2017)).unwrap().method, QeMethod::Sr1Bit6);
        assert_eq!(qe_part(Some(0x9D_7017)).unwrap().name, "ISSI", "ISSI 0x70xx through the CF00 mask");
        assert_eq!(qe_part(Some(0xC8_6017)).unwrap().name, "GD");
        // IDF's default row would take these; this allowlist does not (#735: unknown part stays DIO)
        for unknown in [0xC8_4017, 0x20_4017, 0x68_4017, 0xA1_4016, 0x5E_4017, 0xEF_6017] {
            assert_eq!(qe_part(Some(unknown)), Err(FlashReason::UnknownPart), "{unknown:#x}");
        }
        assert_eq!(qe_part(None), Err(FlashReason::IdUnstable));
        assert_eq!(qe_part(Some(0)), Err(FlashReason::IdUnstable));
        assert_eq!(qe_part(Some(0xFF_FFFF)), Err(FlashReason::IdUnstable));
    }

    #[test]
    fn the_write_changes_only_the_qe_bit_and_only_when_clear() {
        for m in [QeMethod::Sr1Bit6, QeMethod::Sr2Bit1Wrsr16] {
            for status in [0u32, 0x1C, 0x7C00, 0xFFFF & !m.bit(), 0x00FF_00A5 & !m.bit()] {
                let (bits, data) = m.write_for(status).unwrap();
                let width = (1u32 << bits) - 1;
                assert_eq!(data ^ (status & width), m.bit(), "{m:?} {status:#x}");
                assert!(m.is_set(data));
            }
            assert_eq!(m.write_for(m.bit()), None, "already set: no write");
            assert_eq!(m.write_for(0xFFFF), None);
        }
        assert_eq!(QeMethod::Sr1Bit6.write_for(0x02_00), Some((8, 0x40)), "SR2 is not written by an 8-bit WRSR");
        assert_eq!(QeMethod::Sr2Bit1Wrsr16.write_for(0x1C), Some((16, 0x021C)));
        assert!(QeMethod::Sr2Bit1Wrsr16.reads_sr2() && !QeMethod::Sr1Bit6.reads_sr2());
    }
}
