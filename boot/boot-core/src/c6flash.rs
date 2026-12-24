//! Quad-enable for the C6's flash (#735, directive §4): which parts may be switched to QIO, and the one status bit that
//! changes. An allowlist, never a default: IDF's catch-all entry (`flash_qio_mode.c`, "default flash chip QIO": write
//! SR2 bit 1 with 0x31 on any unknown part) is left out on purpose, since on a part without that mechanism the same
//! write can set a protection or OTP-lock bit. #584 holds no findings for the badge's part, so the first bench run
//! reports the JEDEC ID and an unlisted part stays on DIO with `reason=unknown-part`.
//!
//! The rows are IDF v6.1's `bootloader_flash_qe_support_list_default` entries with their own read and write commands
//! (the XM25QU64A row is left out: it needs an OTP-mode status read this stage does not have; the TH row is left out:
//! no datasheet to cite, rev-735 L6):
//!
//! | part | mfg | id/mask | status read | write | QE | datasheet |
//! |------|-----|---------|-------------|-------|----|-----------|
//! | MXIC MX25L (3 V, type 0x20) | 0xC2 | 0x2000/0xFF00 | RDSR 05h | WRSR 01h, 8 bit | SR bit 6 | MX25L6433F status register, QE bit 6 |
//! | ISSI IS25LP/WP | 0x9D | 0x4000/0xCF00 | RDSR 05h | WRSR 01h, 8 bit | SR bit 6 | IS25LP064A status register, QE bit 6 |
//! | Winbond W25Q..JV | 0xEF | 0x4000/0xFF00 | 05h + 35h | WRSR 01h, 16 bit | SR2 bit 1 (S9) | W25Q64JV status register 2, QE (S9); WRSR 01h takes two bytes |
//! | GigaDevice GD25LQ | 0xC8 | 0x6000/0xFF00 | 05h + 35h | WRSR 01h, 16 bit | SR2 bit 1 (S9) | GD25LQ64C status register, QE (S9) |
//! | XMC XM25QH64C (the badge's C6 module, JEDEC 20 40 17) | 0x20 | 0x4017/0xFFFF | 05h + 35h | none: read only | SR2 bit 1 (S9) | XM25QH64C status register, QE (S9) |
//!
//! The XMC row is read only (#735 step 2, bench 2026-12-07: RDID 0x204017, SR2 0x02, so QE already reads set): the
//! stage switches to QIO only when QE reads set and never writes this part's status register, since no write mechanism
//! is cited for it (IDF reaches it only through its default row). If QE ever reads clear the flash stays on DIO with
//! `reason=qe-clear-read-only`; if the bit were the wrong one, the kernel's SHA-256 over QIO fails and the stage
//! retries on DIO (`qio-verify-failed`).
//!
//! The write itself (`quad_enable`) is a fixed sequence over a command closure, host-tested: the guard against a
//! misread status is the allowlisted RDID plus the stage only trying at a working 80 MHz clock (rev-735 M1); the
//! three agreeing reads equal to the ID step's read catch an unstable bus, not a stable bit shift.
//!
//! **XMC start-up (#774).** A supply that dips while an XMC part starts or writes can leave it with a wrong ID, and it
//! stays that way until its supply goes away, which a reset of the C6 does not do. XMC's way out is a trip through its two
//! power-down states (`XMC_START`), commands only: no status write, no erase. The order, the waits and the condition are
//! IDF v6.1's `bootloader_flash_xmc_startup`: only a part whose ID is wrong and whose SFDP table still names XMC gets it.

/// How the QE bit is read and written. The status word is SR1 | SR2 << 8 in either case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QeMethod {
    /// QE is SR1 bit 6; WRSR (01h) takes SR1 alone.
    Sr1Bit6,
    /// QE is SR2 bit 1 (status bit 9); WRSR (01h) takes SR1 then SR2.
    Sr2Bit1Wrsr16,
    /// QE is SR2 bit 1 (status bit 9), read only: QIO when it reads set, never a status write.
    Sr2Bit1ReadOnly,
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
    QePart { name: "XMC", mfg: 0x20, id: 0x4017, mask: 0xFFFF, method: QeMethod::Sr2Bit1ReadOnly },
];

pub const OP_RDID: u8 = 0x9F;
pub const OP_RDSR: u8 = 0x05;
pub const OP_RDSR2: u8 = 0x35;
pub const OP_RDSR3: u8 = 0x15;
pub const OP_WREN: u8 = 0x06;
pub const OP_WRSR: u8 = 0x01;
pub const OP_WRDI: u8 = 0x04;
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
            QeMethod::Sr2Bit1Wrsr16 | QeMethod::Sr2Bit1ReadOnly => 1 << 9,
        }
    }
    /// Does the stage know how to write this part's QE bit?
    pub const fn writable(self) -> bool {
        !matches!(self, QeMethod::Sr2Bit1ReadOnly)
    }
    /// Does this method need SR2 (35h) read?
    pub const fn reads_sr2(self) -> bool {
        matches!(self, QeMethod::Sr2Bit1Wrsr16 | QeMethod::Sr2Bit1ReadOnly)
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
            QeMethod::Sr2Bit1ReadOnly => return None,
        })
    }
}

/// One single-line flash command: opcode, `mosi_bits` of `mosi` (first byte in the low byte), then `miso_bits` read
/// back. `None`: the controller was busy or the command did not finish.
pub type Command<'a> = &'a mut dyn FnMut(u8, u32, u32, u32) -> Option<u32>;

/// How `quad_enable` ended. Only `AlreadySet` and `Set` allow QIO.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QeOutcome {
    /// QE was set already: nothing written.
    AlreadySet,
    /// QE was clear, written and read back set.
    Set,
    /// Three status reads did not agree, or one failed: nothing written.
    Unstable,
    /// The status differs from the ID step's read: nothing written.
    Mismatch,
    /// QE is clear and this boot may not write it (not a cold boot, rev-735 L3): nothing written.
    WriteNotAllowed,
    /// WREN/WRSR failed, WIP never cleared, or QE did not read back set (WIP waited for, WRDI sent).
    Failed,
    /// QE reads clear on a read-only part: nothing written.
    ClearReadOnly,
}

/// WIP polls after a status write: each RDSR is several microseconds, so this is well over the parts' 15..40 ms.
pub const WIP_POLLS: u32 = 100_000;

fn status_word(m: QeMethod, cmd: Command) -> Option<u32> {
    let sr1 = cmd(OP_RDSR, 0, 0, 8)?;
    Some(if m.reads_sr2() { sr1 | cmd(OP_RDSR2, 0, 0, 8)? << 8 } else { sr1 })
}

/// Three agreeing reads, or None.
fn stable_status(m: QeMethod, cmd: Command) -> Option<u32> {
    let first = status_word(m, cmd)?;
    (status_word(m, cmd)? == first && status_word(m, cmd)? == first).then_some(first)
}

/// Wait for WIP to clear (bounded); false on a failed read or the bound.
fn wait_idle(cmd: Command) -> bool {
    for _ in 0..WIP_POLLS {
        match cmd(OP_RDSR, 0, 0, 8) {
            Some(sr) if sr & SR_WIP == 0 => return true,
            Some(_) => {}
            None => return false,
        }
    }
    false
}

/// Set QE when it is clear, the one non-volatile write the stage makes. `before` is the ID step's SR1 | SR2 << 8 | SR3
/// << 16; `allow_write` is false except on a cold boot. Order: three agreeing reads equal to `before` in the bits the
/// method writes, then WREN + WRSR with every other bit as read, a bounded WIP wait and three agreeing read-backs.
/// After WREN every failure waits for WIP and sends WRDI, so no write is left running or enabled (rev-735 L2).
pub fn quad_enable(m: QeMethod, before: u32, allow_write: bool, cmd: Command) -> QeOutcome {
    let Some(s) = stable_status(m, cmd) else { return QeOutcome::Unstable };
    let width = if m.reads_sr2() { 0xFFFF } else { 0xFF };
    if s != before & width {
        return QeOutcome::Mismatch;
    }
    if m.is_set(s) {
        return QeOutcome::AlreadySet;
    }
    if !m.writable() {
        return QeOutcome::ClearReadOnly;
    }
    let Some((bits, data)) = m.write_for(s) else { return QeOutcome::AlreadySet };
    if !allow_write {
        return QeOutcome::WriteNotAllowed;
    }
    let ok = cmd(OP_WREN, 0, 0, 0).is_some()
        && cmd(OP_WRSR, bits as u32, data, 0).is_some()
        && wait_idle(cmd)
        && stable_status(m, cmd).is_some_and(|s| m.is_set(s));
    if ok {
        return QeOutcome::Set;
    }
    wait_idle(cmd);
    let _ = cmd(OP_WRDI, 0, 0, 0);
    QeOutcome::Failed
}

/// Read the part's own parameter table (JESD216): opcode, a 24-bit address, 8 dummy clocks.
pub const OP_RDSFDP: u8 = 0x5A;
/// Where that table repeats the manufacturer (the ID byte of its second parameter header).
pub const SFDP_MFG: u32 = 0x10;
/// XMC, in the JEDEC ID and in the parameter table.
pub const MFG_XMC: u8 = 0x20;

/// One step of the XMC start-up flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// A command without data.
    Op(u8),
    WaitUs(u32),
}

/// Deep power-down and the time it takes (the flow in IDF does not wait here; a command that comes too early is not
/// heard), ultra-deep power-down, out of it, the time that takes, release from power-down.
pub const XMC_START: [Step; 7] = [
    Step::Op(0xB9),
    Step::WaitUs(5),
    Step::Op(0x79),
    Step::Op(0xFF),
    Step::WaitUs(2000),
    Step::Op(0xAB),
    Step::WaitUs(20),
];

/// An ID that an XMC part gives when it started well (IDF `is_xmc_chip_strict`).
pub fn is_xmc(jedec: u32) -> bool {
    let (mfg, kind, capacity) = ((jedec >> 16) as u8, (jedec >> 8) as u8, jedec as u8);
    mfg == MFG_XMC
        && match kind {
            0x40 => (0x13..=0x20).contains(&capacity),
            0x41 => (0x17..=0x20).contains(&capacity),
            0x50 => (0x15..=0x16).contains(&capacity),
            _ => false,
        }
}

/// The part is XMC's by its own table and does not say so in its ID: it did not start well.
pub fn xmc_lost(jedec: Option<u32>, sfdp_mfg: Option<u8>) -> bool {
    !jedec.is_some_and(is_xmc) && sfdp_mfg == Some(MFG_XMC)
}

/// Runs `XMC_START`. False when a command did not finish (no further one is sent then). Read the ID again afterwards.
pub fn xmc_start(cmd: Command, wait_us: &mut dyn FnMut(u32)) -> bool {
    for step in XMC_START {
        match step {
            Step::Op(op) if cmd(op, 0, 0, 0).is_none() => return false,
            Step::Op(_) => {}
            Step::WaitUs(us) => wait_us(us),
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::c6::FlashReason;

    #[test]
    fn only_an_xmc_part_with_a_wrong_id_gets_the_start_up_flow() {
        // the badge's part, and the other families of the list
        for id in [0x20_4017, 0x20_4013, 0x20_4020, 0x20_4117, 0x20_5015, 0x20_5016] {
            assert!(is_xmc(id), "{id:#x}");
            assert!(!xmc_lost(Some(id), Some(MFG_XMC)), "{id:#x} started well");
        }
        // an ID that no healthy XMC part gives, or none at all, while the table says XMC
        for id in [None, Some(0), Some(0xFF_FFFF), Some(0x20_4012), Some(0x20_4116), Some(0x20_5017), Some(0x10_2008)] {
            assert!(xmc_lost(id, Some(MFG_XMC)), "{id:x?}");
        }
        // another maker's part is left alone whatever its ID, and so is one whose table cannot be read
        for sfdp in [None, Some(0), Some(0xFF), Some(0xEF)] {
            assert!(!xmc_lost(None, sfdp) && !xmc_lost(Some(0xEF_4017), sfdp), "{sfdp:x?}");
        }
    }

    #[test]
    fn the_start_up_flow_sends_its_commands_in_order_and_waits_between_them() {
        let log = core::cell::RefCell::new(std::vec::Vec::new());
        let run = |fails: Option<u8>| {
            log.borrow_mut().clear();
            let mut cmd = |op: u8, out: u32, data: u32, back: u32| {
                assert_eq!((out, data, back), (0, 0, 0), "a command without data");
                log.borrow_mut().push(Step::Op(op));
                (Some(op) != fails).then_some(0)
            };
            xmc_start(&mut cmd, &mut |us| log.borrow_mut().push(Step::WaitUs(us)))
        };
        assert!(run(None));
        use Step::{Op, WaitUs};
        assert_eq!(*log.borrow(), [Op(0xB9), WaitUs(5), Op(0x79), Op(0xFF), WaitUs(2000), Op(0xAB), WaitUs(20)]);
        // a controller that hangs gets no further command
        assert!(!run(Some(0x79)));
        assert_eq!(*log.borrow(), [Op(0xB9), WaitUs(5), Op(0x79)]);
    }

    #[test]
    fn listed_parts_are_found_and_nothing_else() {
        assert_eq!(qe_part(Some(0xEF_4017)).unwrap().name, "WinBond");
        assert_eq!(qe_part(Some(0xC2_2017)).unwrap().method, QeMethod::Sr1Bit6);
        assert_eq!(qe_part(Some(0x9D_7017)).unwrap().name, "ISSI", "ISSI 0x70xx through the CF00 mask");
        assert_eq!(qe_part(Some(0xC8_6017)).unwrap().name, "GD");
        // IDF's default row would take these; this allowlist does not (#735: unknown part stays DIO)
        for unknown in [0xC8_4017, 0x20_4018, 0x68_4017, 0xA1_4016, 0x5E_4017, 0xEF_6017, 0xCD_6017, 0xC2_2537] {
            assert_eq!(qe_part(Some(unknown)), Err(FlashReason::UnknownPart), "{unknown:#x}");
        }
        assert_eq!(qe_part(None), Err(FlashReason::IdUnstable));
        assert_eq!(qe_part(Some(0)), Err(FlashReason::IdUnstable));
        assert_eq!(qe_part(Some(0xFF_FFFF)), Err(FlashReason::IdUnstable));
    }

    /// A fake part: status registers, a WIP countdown after WRSR, a script of read faults; records every opcode.
    struct Part {
        sr: [u32; 2],
        wel: bool,
        busy: u32,
        ops: std::vec::Vec<u8>,
        /// Read n (0-based, RDSR/RDSR2 only) returns this instead.
        glitch: Option<(usize, Option<u32>)>,
        reads: usize,
        /// The part ignores the QE bit (another QE mechanism under the same ID).
        no_qe: bool,
        wrsr_fails: bool,
    }

    impl Part {
        fn new(sr1: u32, sr2: u32) -> Self {
            Part {
                sr: [sr1, sr2],
                wel: false,
                busy: 0,
                ops: std::vec::Vec::new(),
                glitch: None,
                reads: 0,
                no_qe: false,
                wrsr_fails: false,
            }
        }
        fn cmd(&mut self, op: u8, bits: u32, mosi: u32, _miso: u32) -> Option<u32> {
            self.ops.push(op);
            match op {
                OP_RDSR | OP_RDSR2 => {
                    let n = self.reads;
                    self.reads += 1;
                    if let Some((at, v)) = self.glitch
                        && at == n
                    {
                        return v;
                    }
                    let i = (op == OP_RDSR2) as usize;
                    let wip = if self.busy > 0 {
                        self.busy -= 1;
                        1
                    } else {
                        0
                    };
                    Some(self.sr[i] | if i == 0 { wip } else { 0 })
                }
                OP_WREN => {
                    self.wel = true;
                    Some(0)
                }
                OP_WRDI => {
                    self.wel = false;
                    Some(0)
                }
                OP_WRSR => {
                    if self.wrsr_fails {
                        return None;
                    }
                    assert!(self.wel, "WRSR without WREN");
                    let mut v = mosi;
                    if self.no_qe {
                        v &= !(1 << 9) & !(1 << 6);
                    }
                    self.sr[0] = v & 0xFF;
                    if bits == 16 {
                        self.sr[1] = (v >> 8) & 0xFF;
                    }
                    self.wel = false;
                    self.busy = 3;
                    Some(0)
                }
                _ => panic!("unexpected op {op:#x}"),
            }
        }
        fn run(&mut self, m: QeMethod, before: u32, allow: bool) -> QeOutcome {
            quad_enable(m, before, allow, &mut |o, b, d, r| self.cmd(o, b, d, r))
        }
    }

    const W: QeMethod = QeMethod::Sr2Bit1Wrsr16;

    #[test]
    fn a_clear_qe_is_set_with_every_other_bit_kept() {
        let mut p = Part::new(0x1C, 0x00);
        assert_eq!(p.run(W, 0x00_001C, true), QeOutcome::Set);
        assert_eq!(p.sr, [0x1C, 0x02]);
        assert!(!p.wel);
        assert_eq!(p.ops.iter().filter(|&&o| o == OP_WRSR).count(), 1);
        let mut p = Part::new(0x00, 0x00);
        assert_eq!(p.run(QeMethod::Sr1Bit6, 0, true), QeOutcome::Set);
        assert_eq!(p.sr, [0x40, 0x00]);
    }

    #[test]
    fn any_doubt_before_the_write_issues_no_wren() {
        let no_write = |p: &Part| !p.ops.iter().any(|&o| o == OP_WREN || o == OP_WRSR);
        // already set
        let mut p = Part::new(0x00, 0x02);
        assert_eq!(p.run(W, 0x0200, true), QeOutcome::AlreadySet);
        assert!(no_write(&p));
        // differs from the ID step's read (SR3 above the method's width is ignored)
        let mut p = Part::new(0x1C, 0x00);
        assert_eq!(p.run(W, 0x00_000C, true), QeOutcome::Mismatch);
        assert!(no_write(&p));
        let mut p = Part::new(0x1C, 0x00);
        assert_eq!(p.run(W, 0xAB_001C, true), QeOutcome::Set, "SR3 is not compared");
        // one read of the six differs, or fails
        for at in 0..6 {
            for v in [Some(0x1D), None] {
                let mut p = Part::new(0x1C, 0x00);
                p.glitch = Some((at, v));
                assert_eq!(p.run(W, 0x1C, true), QeOutcome::Unstable, "read {at} -> {v:?}");
                assert!(no_write(&p));
            }
        }
        // not a cold boot
        let mut p = Part::new(0x1C, 0x00);
        assert_eq!(p.run(W, 0x1C, false), QeOutcome::WriteNotAllowed);
        assert!(no_write(&p));
    }

    #[test]
    fn a_failed_write_waits_and_disables_writes() {
        let mut p = Part::new(0x00, 0x00);
        p.no_qe = true;
        assert_eq!(p.run(W, 0, true), QeOutcome::Failed);
        assert_eq!(p.ops.last(), Some(&OP_WRDI));
        let mut p = Part::new(0x00, 0x00);
        p.wrsr_fails = true;
        assert_eq!(p.run(W, 0, true), QeOutcome::Failed);
        assert_eq!(p.ops.last(), Some(&OP_WRDI));
        assert!(!p.wel, "WEL cleared by WRDI");
        // WIP never clears: bounded, then WRDI
        let mut q = Part::new(0x00, 0x00);
        // a part stuck busy from the WRSR on
        assert_eq!(
            quad_enable(W, 0, true, &mut |o, b, d, r| {
                let v = q.cmd(o, b, d, r);
                if o == OP_WRSR {
                    q.busy = u32::MAX;
                }
                v
            }),
            QeOutcome::Failed
        );
        assert_eq!(q.ops.last(), Some(&OP_WRDI));
    }

    #[test]
    fn the_badges_xmc_part_switches_to_qio_only_when_qe_reads_set_and_is_never_written() {
        let part = qe_part(Some(0x20_4017)).unwrap();
        assert_eq!((part.name, part.method), ("XMC", QeMethod::Sr2Bit1ReadOnly));
        assert_eq!(qe_part(Some(0x20_4018)), Err(FlashReason::UnknownPart), "only this exact ID");
        // the bench read: SR1 0x00, SR2 0x02 (QE set), SR3 0x20
        let mut p = Part::new(0x00, 0x02);
        assert_eq!(p.run(QeMethod::Sr2Bit1ReadOnly, 0x0020_0200, true), QeOutcome::AlreadySet);
        assert!(!p.ops.iter().any(|&o| o == OP_WREN || o == OP_WRSR));
        // QE clear: never written, even on a cold boot
        let mut p = Part::new(0x00, 0x00);
        assert_eq!(p.run(QeMethod::Sr2Bit1ReadOnly, 0, true), QeOutcome::ClearReadOnly);
        assert!(!p.ops.iter().any(|&o| o == OP_WREN || o == OP_WRSR));
        assert_eq!(QeMethod::Sr2Bit1ReadOnly.write_for(0), None);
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
