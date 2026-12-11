extern crate std;
use super::*;
use std::vec::Vec;

const CAL: Calib = Calib { t1: 30_000, t2: 18_000, t3: -3 };

/// A chip as a register file; `dead` answers nothing.
struct Chip {
    regs: [u8; 256],
    dead: bool,
    writes: Vec<(u8, u8)>,
}

impl Chip {
    fn new(adc: u32) -> Self {
        let mut regs = [0u8; 256];
        regs[REG_CHIP_ID as usize] = CHIP_ID;
        regs[0x8A..0x8C].copy_from_slice(&CAL.t2.to_le_bytes());
        regs[0x8C] = CAL.t3 as u8;
        regs[0xE9..0xEB].copy_from_slice(&CAL.t1.to_le_bytes());
        regs[REG_FIELD as usize] = NEW_DATA;
        let mut c = Chip { regs, dead: false, writes: Vec::new() };
        c.adc(adc);
        c
    }
    fn adc(&mut self, adc: u32) {
        let at = REG_FIELD as usize + 5;
        self.regs[at..at + 3].copy_from_slice(&adc.to_be_bytes()[1..]);
    }
}

impl Bus for Chip {
    fn transfer(&mut self, t: &Txn, rx: &mut [u8]) -> bool {
        assert_eq!(t.addr(), ADDR);
        if self.dead {
            return false;
        }
        match *t.write() {
            [reg] => rx.copy_from_slice(&self.regs[reg as usize..reg as usize + rx.len()]),
            [reg, v] => self.writes.push((reg, v)),
            _ => panic!("transaction {:?}", t.write()),
        }
        true
    }
}

#[test]
fn the_compensation_matches_the_reference_formula() {
    assert_eq!(CAL.millicelsius(9_171_308), 24_970);
    assert_eq!(CAL.millicelsius(6_000_000), -28_190);
}

#[test]
fn the_first_call_sets_the_chip_up_with_the_heater_off_and_the_next_one_reads() {
    let mut chip = Chip::new(9_171_308);
    let mut s = Bme690::new();
    assert_eq!(s.poll(&mut chip), 0);
    assert_eq!(chip.writes, [(0x70, 0x08), (0x71, 0), (0x72, 0), (0x74, 0x41)]);
    assert_eq!(s.poll(&mut chip), 24_970);
    assert_eq!(chip.writes.last(), Some(&(0x74, 0x41)), "the next measurement is started");
}

#[test]
fn a_broken_sensor_gives_no_reading_never_a_hot_one() {
    let faults: [fn(&mut Chip); 5] = [
        |c| c.dead = true,
        |c| c.regs[REG_FIELD as usize] = 0, // no new data
        |c| c.adc(13_000_000),              // 88.9 C: past the sensor's range
        |c| c.adc(0x00FF_FFFF),             // a bus stuck high
        |c| c.adc(0),
    ];
    for (i, fault) in faults.iter().enumerate() {
        let mut chip = Chip::new(9_171_308);
        let mut s = Bme690::new();
        s.poll(&mut chip);
        fault(&mut chip);
        assert_eq!(s.poll(&mut chip), 0, "fault {i}");
    }
}

#[test]
fn another_chip_or_an_empty_calibration_is_refused() {
    let bad: [fn(&mut Chip); 3] =
        [|c| c.regs[REG_CHIP_ID as usize] = 0x60, |c| c.regs[0xE9..0xEB].fill(0), |c| c.regs[0x8A..0x8C].fill(0xFF)];
    for b in bad {
        let mut chip = Chip::new(9_171_308);
        b(&mut chip);
        let mut s = Bme690::new();
        assert_eq!((s.poll(&mut chip), s.poll(&mut chip)), (0, 0));
        assert!(chip.writes.is_empty(), "nothing is written to a chip that is not recognised");
    }
}

#[test]
fn a_sensor_that_comes_back_is_set_up_again() {
    let mut chip = Chip::new(9_171_308);
    let mut s = Bme690::new();
    s.poll(&mut chip);
    chip.dead = true;
    assert_eq!(s.poll(&mut chip), 0);
    chip.dead = false;
    assert_eq!(s.poll(&mut chip), 0, "set up again");
    assert_eq!(s.poll(&mut chip), 24_970);
}
