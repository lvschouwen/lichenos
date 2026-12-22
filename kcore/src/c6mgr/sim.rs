//! A model of the C6 with A/B slots (its stage, two kernel slots, the two selector records, its ROM loader and its own
//! boot) and of the install record's two sysdata sectors, with the oracles checked on every action: no stage or kernel
//! write without a durable install record, never a write into the slot that is not the target's, no release outside the
//! release rule, and a C6 that boots only ever boots one whole image from the slot its selector names.
extern crate std;
use super::machine::exec;
use super::record::{self, Record, LEN};
use super::*;
use crate::c6rom::Part;
use std::vec::Vec;

pub const MAJOR: u8 = 1;
/// The booted P4 slot's pair, the recovery image, and another pair (the rollback's, or an old one).
pub const T: u32 = 0xA0A0;
pub const R: u32 = 0xEC0E;
pub const O: u32 = 0xB0B0;
/// A new pair, installed into the other slot by a full-image install (#734).
pub const N: u32 = 0xC0C0;
/// The stage generations: the one the manifest names (= the recovery bundle's), and an old or foreign one.
pub const STAGE_OK: u8 = 1;
pub const STAGE_OLD: u8 = 9;
/// The recovery bundle's own stage build (another length than the manifest's; any stage boots the selected slot).
pub const STAGE_REC: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cell {
    /// A whole stage (by generation) or kernel (by fw_id).
    Whole(u32),
    Erased,
    Torn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelRec {
    Absent,
    Corrupt,
    Valid { slot: u8, trial: bool, seq: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Running its own flash: the image and the slot it booted.
    Running { fw: u32, slot: u8 },
    /// In its ROM loader (or held in reset).
    Rom,
    /// The stage parked (no valid selector, a slot that does not verify) or there is no stage.
    Dead,
}

/// The ROM's MD5 of `len` bytes holding `c`: like the real one it depends on the range's length, so the recovery
/// image (shorter than the target) is only recognised by an MD5 over its own length.
pub fn md5_of(c: Cell, salt: u8, len: u32) -> [u8; 16] {
    let mut m = [0u8; 16];
    m[8..12].copy_from_slice(&len.to_le_bytes());
    match c {
        Cell::Whole(v) => m[..4].copy_from_slice(&v.to_le_bytes()),
        Cell::Erased => m[0] = 0xEE,
        Cell::Torn => m[0] = 0xDD,
    }
    m[15] = salt;
    m
}

/// Lengths: the target's stage and kernel, and the recovery bundle's (its kernel is the short radio-less one, its
/// stage a build of another length).
pub const STAGE_LEN_T: u32 = 0x3F00;
pub const STAGE_LEN_R: u32 = 0x3E00;
pub const KERNEL_LEN_T: u32 = 0x8_0000;
pub const KERNEL_LEN_R: u32 = 0x1_1000;

fn part(offset: u32, c: Cell, len: u32) -> Part {
    Part { offset, len, crc32: 0, md5: md5_of(c, (offset >> 16) as u8, len) }
}

/// What a C6 cell reads as over `len` bytes: a whole image only over its own length.
fn reads(c: Cell, len: u32) -> Cell {
    match c {
        Cell::Whole(v) if len == len_of(v) => c,
        Cell::Whole(_) => Cell::Torn,
        x => x,
    }
}

fn len_of(v: u32) -> u32 {
    match v {
        R => KERNEL_LEN_R,
        x if x == u32::from(STAGE_REC) => STAGE_LEN_R,
        x if x < 0x100 => STAGE_LEN_T,
        _ => KERNEL_LEN_T,
    }
}

pub fn target(slot: u8) -> Target {
    target_fw(slot, T)
}

/// The pair `fw` in C6 slot `slot` whose manifest names stage generation `stage` (pairs with stages of their own).
pub fn target_staged(slot: u8, fw: u32, stage: u8) -> Target {
    Target { stage: part(0, Cell::Whole(u32::from(stage)), STAGE_LEN_T), ..target_fw(slot, fw) }
}

/// The pair `fw` in C6 slot `slot`, as a P4 slot's manifest names it (the stage the manifest's).
pub fn target_fw(slot: u8, fw: u32) -> Target {
    let at = SLOT_AT[usize::from(slot)];
    let stage = part(0, Cell::Whole(u32::from(STAGE_OK)), STAGE_LEN_T);
    Target::new(slot, fw, MAJOR, stage, part(at, Cell::Whole(fw), KERNEL_LEN_T)).unwrap()
}

pub fn rescue(slot: u8) -> Rescue {
    let at = SLOT_AT[usize::from(slot)];
    let stage = part(0, Cell::Whole(u32::from(STAGE_REC)), STAGE_LEN_R);
    Rescue::new(slot, R, stage, part(at, Cell::Whole(R), KERNEL_LEN_R)).unwrap()
}

#[derive(Clone, Debug)]
pub struct Sim {
    pub stage: Cell,
    pub slots: [Cell; 2],
    pub sel: [SelRec; 2],
    pub mode: Mode,
    pub sectors: [[u8; LEN]; 2],
    /// The booted P4 slot (= the target's C6 slot) and whether the P4 boots on trial.
    pub slot: u8,
    pub p4_trial: bool,
    /// The pair the booted P4 slot's manifest names (T unless a test installed another).
    pub pair: u32,
    /// The stage generation that manifest names (`STAGE_OK` unless a test gives the pair its own).
    pub pair_stage: u8,
    // behaviour
    pub hello_ok: bool,
    pub uart_ok: bool,
    pub hung: bool,
    pub watchdog: bool,
    pub secured: bool,
    pub no_manifest: bool,
    /// A manifest that gives no target, and why.
    pub no_target: Option<&'static str>,
    pub no_rescue: bool,
    pub rescue_bad: bool,
    pub record_fail: bool,
    pub rom_fail_left: u32,
    pub write_fail_left: u32,
    /// The reason a failed stream gives.
    pub stream_err: &'static str,
    /// A stage write that reports success and leaves other bytes (its MD5 check then fails).
    pub stage_miswrite: bool,
    // this boot (the oracles' view)
    pub written: bool,
    pub verified: [bool; 3],
    pub boot_resets: u32,
    pub boot_writes: Vec<u32>,
    pub boot_releases: u32,
    /// The ROM session's selector read (the kernel keeps it for the next write).
    pub read: Option<[SelRec; 2]>,
}

impl Sim {
    /// A C6 with slot A holding `a`, slot B `b`, the selector naming `sel` (GOOD), the stage the manifest's.
    pub fn new(a: Cell, b: Cell, sel: Option<u8>, p4_slot: u8) -> Sim {
        let mut s = Sim {
            stage: Cell::Whole(u32::from(STAGE_OK)),
            slots: [a, b],
            sel: [sel.map_or(SelRec::Absent, |slot| SelRec::Valid { slot, trial: false, seq: 1 }), SelRec::Absent],
            mode: Mode::Rom,
            sectors: [[0xFF; LEN]; 2],
            slot: p4_slot,
            p4_trial: false,
            pair: T,
            pair_stage: STAGE_OK,
            hello_ok: true,
            uart_ok: true,
            hung: false,
            watchdog: false,
            secured: false,
            no_manifest: false,
            no_target: None,
            no_rescue: false,
            rescue_bad: false,
            record_fail: false,
            rom_fail_left: 0,
            write_fail_left: 0,
            stream_err: "md5",
            stage_miswrite: false,
            written: false,
            verified: [false; 3],
            boot_resets: 0,
            boot_writes: Vec::new(),
            boot_releases: 0,
            read: None,
        };
        s.power_on();
        s
    }

    pub fn record(&self) -> Option<(u8, Record)> {
        record::current(Record::parse(&self.sectors[0]), Record::parse(&self.sectors[1]))
    }

    /// What the C6 stage chooses (boot-core `c6sel::choose`): the newest valid record, slot A when both are absent,
    /// None (park) when none is valid and one is corrupt.
    pub fn choice(sel: [SelRec; 2]) -> Option<(u8, bool)> {
        match sel {
            [SelRec::Valid { slot: a, trial: ta, seq: sa }, SelRec::Valid { slot: b, trial: tb, seq: sb }] => {
                Some(if (sb.wrapping_sub(sa) as i32) > 0 { (b, tb) } else { (a, ta) })
            }
            [SelRec::Valid { slot, trial, .. }, _] | [_, SelRec::Valid { slot, trial, .. }] => Some((slot, trial)),
            [SelRec::Absent, SelRec::Absent] => Some((0, false)),
            _ => None,
        }
    }

    /// The C6's own boot: a whole stage, a selector it can read, a whole image in the slot it names; else it parks.
    pub fn power_on(&mut self) {
        self.mode = match (self.stage, Self::choice(self.sel)) {
            (Cell::Whole(_), Some((slot, _))) => match self.slots[usize::from(slot)] {
                Cell::Whole(fw) => Mode::Running { fw, slot },
                _ => Mode::Dead,
            },
            _ => Mode::Dead,
        };
    }

    pub fn new_boot(&mut self) {
        self.written = false;
        self.verified = [false; 3];
        self.boot_resets = 0;
        self.boot_writes.clear();
        self.boot_releases = 0;
        self.read = None;
        // the C6 boots its own flash at the P4's power-on, before any P4 code (EN pull-up)
        if self.mode != Mode::Rom || self.boot_resets == 0 {
            self.power_on();
        }
    }

    pub fn start(&mut self, m: &mut Manager) -> Action {
        let t = match (self.no_manifest, self.no_target) {
            (true, _) => Err("no_manifest"),
            (_, Some(why)) => Err(why),
            _ => Ok(target_staged(self.slot, self.pair, self.pair_stage)),
        };
        let r = (!self.no_rescue).then(|| rescue(self.slot));
        m.start(t, r, self.p4_trial)
    }

    fn running(&self) -> Option<(u32, u8)> {
        match (self.mode, self.hung) {
            (Mode::Running { fw, slot }, false) => Some((fw, slot)),
            _ => None,
        }
    }

    fn assert_durable(&self) {
        let r = self.record();
        assert!(r.is_some_and(|(_, r)| r.installing()), "a stage or kernel write without a durable record: {r:?}");
        assert_eq!(self.mode, Mode::Rom, "flash work outside the ROM loader");
    }

    /// Carry out `a` partly, as a power loss in the middle of it leaves it.
    pub fn partial(&mut self, a: Action) {
        match a {
            Action::WriteRecord { sector, record } => {
                let s = &mut self.sectors[usize::from(sector)];
                *s = [0xFF; LEN];
                s[..LEN / 2].copy_from_slice(&record.encode()[..LEN / 2]);
            }
            Action::WritePart(p) if p.offset == 0 => self.stage = Cell::Torn,
            Action::WriteStage { .. } => self.stage = Cell::Torn,
            Action::WritePart(p) => {
                let i = SLOT_AT.iter().position(|&a| a == p.offset).unwrap();
                self.slots[i] = Cell::Torn;
            }
            Action::WriteSelector { .. } => {
                let (sector, _) = self.next_write();
                self.sel[sector] = SelRec::Corrupt;
            }
            Action::Stream(p) => {
                let i = SLOT_AT.iter().position(|&a| a == p.offset).unwrap();
                self.slots[i] = Cell::Torn;
            }
            Action::Rom { reset: true, .. } => self.mode = Mode::Rom,
            _ => {}
        }
    }

    fn next_write(&self) -> (usize, u32) {
        let seq = |x: SelRec| match x {
            SelRec::Valid { seq, .. } => Some(seq),
            _ => None,
        };
        let r = self.read.expect("a selector write without this session's read");
        let from = match r {
            [SelRec::Valid { seq: a, .. }, SelRec::Valid { seq: b, .. }] => {
                Some(usize::from((b.wrapping_sub(a) as i32) > 0))
            }
            [SelRec::Valid { .. }, _] => Some(0),
            [_, SelRec::Valid { .. }] => Some(1),
            _ => None,
        };
        match from {
            Some(i) => (1 - i, seq(r[i]).unwrap().wrapping_add(1)),
            None => (0, 1),
        }
    }

    pub fn exec(&mut self, a: Action) -> Option<Event> {
        exec(self, a)
    }
}

impl Edges for Sim {
    fn release(&mut self) {
        let marker = self.record().is_some_and(|(_, r)| r.installing());
        let all = self.verified.iter().all(|&v| v);
        assert!(
            (!self.written && !marker) || all,
            "release outside the rule: written={} marker={marker}",
            self.written
        );
        self.boot_releases += 1;
        if self.mode == Mode::Rom && self.boot_resets > 0 {
            self.power_on();
        }
    }

    fn hello(&mut self) -> Option<(u32, u8)> {
        self.running().filter(|_| self.hello_ok).map(|(fw, _)| (fw, MAJOR))
    }

    fn uart_id(&mut self) -> Option<Ident> {
        let (fw, slot) = self.running().filter(|_| self.uart_ok)?;
        let trial = Self::choice(self.sel).map(|(_, t)| t);
        Some(Ident { fw_id: fw, link_major: Some(MAJOR), watchdog: self.watchdog, slot: Some(slot), trial })
    }

    fn rom(&mut self, reset: bool, _baud: u32) -> Result<(), &'static str> {
        if reset {
            self.boot_resets += 1;
            self.mode = Mode::Rom;
            self.read = None;
        } else {
            assert_eq!(self.mode, Mode::Rom, "a rate change outside the ROM loader");
        }
        if self.secured {
            return Err("secure_boot");
        }
        if self.rom_fail_left > 0 {
            self.rom_fail_left -= 1;
            return Err("sync");
        }
        Ok(())
    }

    fn read_selector(&mut self) -> Result<Sel, &'static str> {
        assert_eq!(self.mode, Mode::Rom);
        self.read = Some(self.sel);
        let c = Self::choice(self.sel);
        self.verified[2] = c.is_some_and(|(s, _)| s == self.slot);
        Ok(c)
    }

    fn md5(&mut self, p: Part) -> Result<[u8; 16], &'static str> {
        assert_eq!(self.mode, Mode::Rom);
        if p.offset == 0 {
            let m = md5_of(reads(self.stage, p.len), 0, p.len);
            if m == p.md5 {
                self.verified[0] = true;
            }
            return Ok(m);
        }
        let i = SLOT_AT.iter().position(|&a| a == p.offset).unwrap();
        assert_eq!(i, usize::from(self.slot), "a check of the slot that is not the target's");
        let m = md5_of(reads(self.slots[i], p.len), (p.offset >> 16) as u8, p.len);
        if m == p.md5 {
            self.verified[1] = true;
        }
        Ok(m)
    }

    fn check_rescue(&mut self, _stage: bool, _kernel: bool) -> Result<(), &'static str> {
        if self.rescue_bad {
            return Err("rescue_crc");
        }
        Ok(())
    }

    fn write_record(&mut self, sector: u8, r: &Record) -> bool {
        if self.record_fail {
            return false;
        }
        let s = &mut self.sectors[usize::from(sector)];
        *s = [0xFF; LEN];
        s[..LEN].copy_from_slice(&r.encode());
        true
    }

    fn write_part(&mut self, p: Part) -> Result<(), &'static str> {
        self.assert_durable();
        self.written = true;
        let (cell, bit) = if p.offset == 0 {
            (&mut self.stage, 0)
        } else {
            let i = SLOT_AT.iter().position(|&a| a == p.offset).unwrap();
            assert_eq!(i, usize::from(self.slot), "a write into the slot that is not the target's");
            (&mut self.slots[i], 1)
        };
        self.boot_writes.push(p.offset);
        if self.write_fail_left > 0 {
            self.write_fail_left -= 1;
            *cell = Cell::Torn;
            self.verified[bit] = false;
            return Err("write");
        }
        *cell = if p.offset == 0 { Cell::Whole(u32::from(STAGE_REC)) } else { Cell::Whole(R) };
        self.verified[bit] = true;
        Ok(())
    }

    fn write_selector(&mut self, slot: u8, trial: bool) -> Result<(), &'static str> {
        assert_eq!(self.mode, Mode::Rom, "a selector write outside the ROM loader");
        assert_eq!(slot, self.slot, "a selector for a slot that is not the target's");
        let (sector, seq) = self.next_write();
        // a selector write never leaves an image half-written (the old record stays), so it does not count against
        // the release rule; but moving the boot to the target's slot needs that slot's image checked first
        if Self::choice(self.sel).is_none_or(|(s, _)| s != slot) {
            assert!(self.verified[1], "the selector flipped to a slot not verified this boot");
        }
        self.boot_writes.push(0x8000 + 0x1000 * sector as u32);
        if self.write_fail_left > 0 {
            self.write_fail_left -= 1;
            self.sel[sector] = SelRec::Corrupt;
            return Err("write");
        }
        self.sel[sector] = SelRec::Valid { slot, trial, seq };
        self.read = Some(self.sel);
        self.verified[2] = true;
        Ok(())
    }

    /// The stage rewritten (#734): with a durable record, in the ROM; the recovery bundle's or the install's image.
    fn write_stage(&mut self, p: Part, rescue: bool) -> Result<(), &'static str> {
        self.assert_durable();
        assert_eq!(p.offset, 0);
        self.written = true;
        self.boot_writes.push(0);
        self.verified[0] = false;
        if self.write_fail_left > 0 {
            self.write_fail_left -= 1;
            self.stage = Cell::Torn;
            return Err("write");
        }
        let gen_no = u32::from_le_bytes([p.md5[0], p.md5[1], p.md5[2], p.md5[3]]);
        self.stage = Cell::Whole(if rescue { u32::from(STAGE_REC) } else { gen_no });
        if self.stage_miswrite && !rescue {
            self.stage = Cell::Whole(u32::from(STAGE_OLD));
        }
        self.verified[0] = true;
        Ok(())
    }

    /// A full-image install (#734): only ever into the slot the booted P4 slot does not pair with, in the ROM, and
    /// never counted against the release rule (the oracles' `written` is the booted slot's).
    fn stream(&mut self, p: Part) -> Result<(), &'static str> {
        assert_eq!(self.mode, Mode::Rom, "an install outside the ROM loader");
        let i = SLOT_AT.iter().position(|&a| a == p.offset).unwrap();
        // the working pair's slot only as a repair (it holds c6rec): a session like the boot's, its record durable
        let own = i == usize::from(self.slot);
        if own {
            self.assert_durable();
            self.written = true;
            self.verified[1] = false;
        }
        self.boot_writes.push(p.offset);
        if self.write_fail_left > 0 {
            self.write_fail_left -= 1;
            self.slots[i] = Cell::Torn;
            return Err(self.stream_err);
        }
        let fw = u32::from_le_bytes([p.md5[0], p.md5[1], p.md5[2], p.md5[3]]);
        self.slots[i] = Cell::Whole(fw);
        self.verified[1] |= own;
        Ok(())
    }

    fn hold(&mut self) {}
}
