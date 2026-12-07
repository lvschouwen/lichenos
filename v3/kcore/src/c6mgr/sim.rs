//! A model of the C6 (flash per part, ROM loader, its own boot at power-on) and of the install record's two sysdata
//! sectors, with the oracles checked on every action: no erase or write without a durable record, no release
//! outside the release rule, and a C6 that boots only ever boots one whole image.
extern crate std;
use super::machine::exec;
use super::record::{self, Record, LEN};
use super::*;
use crate::c6rom::Part;
use std::vec::Vec;

pub const N: usize = 5;
/// The IDF layout with sector 0 split off: commit, bootloader rest, partition table, ota_data, app.
pub const LAYOUT: [(u32, u32); N] =
    [(0, 0x1000), (0x1000, 0x5000), (0x8000, 0x1000), (0xD000, 0x2000), (0x1_0000, 0x10_0000)];
pub const MAJOR: u8 = 1;

/// A C6 image: its fw_id and a generation per part (equal generations are equal bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Img {
    pub fw: u32,
    pub gens: [u8; N],
}
/// Today's image on the C6.
pub const A: Img = Img { fw: 0xA0A0, gens: [1, 1, 1, 1, 1] };
/// The paired image: the same bootloader and partition table, a new ota_data and app.
pub const B: Img = Img { fw: 0xB0B0, gens: [1, 1, 1, 2, 2] };
/// Another slot's image that shares nothing.
pub const C: Img = Img { fw: 0xC0C0, gens: [3, 3, 3, 3, 3] };
const KNOWN: [Img; 3] = [A, B, C];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cell {
    Gen(u8),
    Erased,
    Torn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Running its own flash.
    Running,
    /// In its ROM loader (or held in reset).
    Rom,
    /// Its flash does not boot: the ROM finds no bootloader.
    Dead,
}

pub fn md5_of(c: Cell, i: usize) -> [u8; 16] {
    let mut m = [0u8; 16];
    m[0] = match c {
        Cell::Gen(g) => g,
        Cell::Erased => 0xEE,
        Cell::Torn => 0xDD,
    };
    m[1] = i as u8;
    m
}

pub fn plan_of(img: Img) -> Plan {
    let parts: Vec<Part> = (0..N)
        .map(|i| Part {
            offset: LAYOUT[i].0,
            len: LAYOUT[i].1,
            crc32: i as u32,
            md5: md5_of(Cell::Gen(img.gens[i]), i),
        })
        .collect();
    Plan::new(img.fw, MAJOR, &parts).unwrap()
}

#[derive(Clone, Debug)]
pub struct Sim {
    pub flash: [Cell; N],
    pub mode: Mode,
    pub sectors: [[u8; LEN]; 2],
    /// The booted P4 slot's paired image.
    pub want: Img,
    // behaviour
    pub hello_ok: bool,
    pub uart_ok: bool,
    pub hung: bool,
    pub secured: bool,
    pub bundle_bad: bool,
    pub parts_bad: bool,
    pub record_fail: bool,
    pub rom_fail_left: u32,
    pub write_fail_left: u32,
    /// A failed write also tears this part (outside the write set): try 2 must not trust try 1's check.
    pub fail_tears: Option<usize>,
    // this boot (the oracles' view)
    pub erased: bool,
    pub verified: [bool; N],
    pub boot_erases: u32,
    pub boot_resets: u32,
    pub boot_writes: u32,
    pub boot_releases: u32,
    /// The masks `check_parts` was asked for this boot.
    pub boot_checks: Vec<u8>,
    // all boots
    pub total_erases: u32,
}

impl Sim {
    pub fn new(on_c6: Img, want: Img) -> Sim {
        let mut s = Sim {
            flash: on_c6.gens.map(Cell::Gen),
            mode: Mode::Running,
            sectors: [[0xFF; LEN]; 2],
            want,
            hello_ok: true,
            uart_ok: true,
            hung: false,
            secured: false,
            bundle_bad: false,
            parts_bad: false,
            record_fail: false,
            rom_fail_left: 0,
            write_fail_left: 0,
            fail_tears: None,
            erased: false,
            verified: [false; N],
            boot_erases: 0,
            boot_resets: 0,
            boot_writes: 0,
            boot_releases: 0,
            boot_checks: Vec::new(),
            total_erases: 0,
        };
        s.power_on();
        s
    }

    pub fn record(&self) -> Option<(u8, Record)> {
        record::current(Record::parse(&self.sectors[0]), Record::parse(&self.sectors[1]))
    }

    /// The image the flash holds as a whole, if any.
    pub fn image(&self) -> Option<Img> {
        KNOWN.into_iter().find(|k| (0..N).all(|i| self.flash[i] == Cell::Gen(k.gens[i])))
    }

    /// Bootable only means whole (the oracle every power-on and release checks).
    fn bootable(&self) -> bool {
        let boots = matches!(self.flash[0], Cell::Gen(_));
        assert!(!boots || self.image().is_some(), "a bootable C6 flash that is not one whole image: {:?}", self.flash);
        boots
    }

    /// The C6's own boot (EN pull-up at power-on, or a release).
    pub fn power_on(&mut self) {
        self.mode = if self.bootable() { Mode::Running } else { Mode::Dead };
    }

    /// A new P4 boot: the oracles' per-boot view starts again.
    pub fn new_boot(&mut self) {
        self.erased = false;
        self.verified = [false; N];
        self.boot_erases = 0;
        self.boot_resets = 0;
        self.boot_writes = 0;
        self.boot_releases = 0;
        self.boot_checks.clear();
    }

    fn ident(&self) -> Option<u32> {
        match (self.mode, self.hung) {
            (Mode::Running, false) => self.image().map(|i| i.fw),
            _ => None,
        }
    }

    fn index(&self, p: Part) -> usize {
        LAYOUT.iter().position(|&(o, _)| o == p.offset).unwrap()
    }

    fn assert_durable(&self) {
        let r = self.record();
        assert!(
            r.is_some_and(|(_, r)| r.installing() && r.fw_id == self.want.fw),
            "an erase or write without a durable install record: {r:?}"
        );
        assert_eq!(self.mode, Mode::Rom, "flash work outside the ROM loader");
    }

    /// A torn write of a record sector: erased, then the program cut before the CRC.
    pub fn tear_record(&mut self, sector: u8, r: &Record) {
        let s = &mut self.sectors[usize::from(sector)];
        *s = [0xFF; LEN];
        s[..LEN / 2].copy_from_slice(&r.encode()[..LEN / 2]);
    }

    /// Carry out `a` partly, as a power loss in the middle of it leaves it.
    pub fn partial(&mut self, a: Action) {
        match a {
            Action::WriteRecord { sector, record } => self.tear_record(sector, &record),
            Action::EraseCommit => self.flash[0] = Cell::Torn,
            Action::WritePart(p) => {
                let i = self.index(p);
                self.flash[i] = Cell::Torn;
            }
            Action::Rom { reset: true, .. } => self.mode = Mode::Rom,
            _ => {}
        }
    }

    pub fn exec(&mut self, plan: Option<&Plan>, a: Action) -> Option<Event> {
        exec(self, plan, a)
    }
}

impl Sim {
    /// The kernel's bundle check before `Manager::start`.
    pub fn bundle(&self) -> Result<Plan, &'static str> {
        if self.bundle_bad {
            return Err("bundle");
        }
        Ok(plan_of(self.want))
    }
}

impl Edges for Sim {
    fn release(&mut self) {
        let marker = self.record().is_some_and(|(_, r)| r.installing());
        let all = self.verified.iter().all(|&v| v);
        assert!((!self.erased && !marker) || all, "release outside the rule: erased={} marker={marker}", self.erased);
        if self.erased || marker {
            assert_eq!(self.image(), Some(self.want), "released onto an image that is not the paired one");
        }
        self.boot_releases += 1;
        // A release is level-only unless this boot put the C6 in its ROM loader (then the kernel pulses EN): a C6 left
        // in its ROM loader by a P4 reset stays there until this boot's own ROM entry.
        if self.mode == Mode::Rom && self.boot_resets > 0 {
            self.power_on();
        }
    }

    fn hello(&mut self) -> Option<(u32, u8)> {
        self.ident().filter(|_| self.hello_ok).map(|f| (f, MAJOR))
    }

    fn uart_id(&mut self) -> Option<u32> {
        self.ident().filter(|_| self.uart_ok)
    }

    fn rom(&mut self, reset: bool, _baud: u32) -> Result<(), &'static str> {
        if reset {
            self.boot_resets += 1;
            self.mode = Mode::Rom;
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

    fn md5(&mut self, part: Part) -> Result<[u8; 16], &'static str> {
        assert_eq!(self.mode, Mode::Rom);
        let i = self.index(part);
        let m = md5_of(self.flash[i], i);
        if m == part.md5 {
            self.verified[i] = true;
        }
        Ok(m)
    }

    fn check_parts(&mut self, _plan: &Plan, mask: u8) -> Result<(), &'static str> {
        self.boot_checks.push(mask);
        if self.parts_bad {
            return Err("part_crc");
        }
        Ok(())
    }

    fn write_record(&mut self, sector: u8, record: &Record) -> bool {
        assert_eq!(sector, record::next_sector(self.record()), "a record write over the record in force");
        if self.record_fail {
            return false;
        }
        self.sectors[usize::from(sector)] = record.encode();
        true
    }

    fn erase_commit(&mut self) -> Result<(), &'static str> {
        self.assert_durable();
        self.erased = true;
        self.verified[0] = false;
        self.boot_erases += 1;
        self.total_erases += 1;
        self.flash[0] = Cell::Erased;
        Ok(())
    }

    fn write_part(&mut self, part: Part) -> Result<(), &'static str> {
        self.assert_durable();
        let i = self.index(part);
        assert!(i != 0 || self.flash[1..].iter().zip(1..).all(|(&c, j)| c == Cell::Gen(self.want.gens[j])));
        self.erased = true;
        self.boot_writes += 1;
        if self.write_fail_left > 0 {
            self.write_fail_left -= 1;
            self.verified[i] = false;
            self.flash[i] = Cell::Torn;
            if let Some(j) = self.fail_tears.take() {
                self.flash[j] = Cell::Torn;
                self.verified[j] = false;
            }
            return Err("md5");
        }
        self.flash[i] = Cell::Gen(self.want.gens[i]);
        self.verified[i] = true;
        Ok(())
    }

    fn hold(&mut self) {
        self.mode = Mode::Rom;
    }
}

/// One P4 boot to rest: a fresh manager from the record in force, driven by the model. The manager and its resting
/// action.
pub fn boot(sim: &mut Sim) -> (Manager, Action) {
    sim.new_boot();
    let mut m = Manager::new(sim.record());
    let first = m.start(sim.bundle());
    let a = drive(&mut m, sim, first, 200);
    assert!(matches!(a, Action::Idle | Action::Hold), "not at rest: {a:?}");
    assert!(sim.boot_erases <= u32::from(TRIES_PER_BOOT), "more than {TRIES_PER_BOOT} tries in a boot");
    assert!(sim.boot_resets <= 2, "more than 2 ROM entries in a boot");
    (m, a)
}
