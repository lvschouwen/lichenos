extern crate std;
use super::*;
use std::vec::Vec;

const CAL: Calib = Calib { t1: 30_000, t2: 18_000, t3: -3 };

/// A chip as a register file; `dead` answers nothing.
struct Chip {
    regs: [u8; 256],
    dead: bool,
    /// Registers that no longer answer.
    mute: fn(u8) -> bool,
    /// The register whose next read has one bit wrong.
    glitch: Option<u8>,
    writes: Vec<(u8, u8)>,
    /// The first register of each transaction, in order.
    log: Vec<u8>,
}

impl Chip {
    fn new(adc: u32) -> Self {
        let mut regs = [0u8; 256];
        regs[REG_CHIP_ID as usize] = CHIP_ID;
        regs[0x8A..0x8C].copy_from_slice(&CAL.t2.to_le_bytes());
        regs[0x8C] = CAL.t3 as u8;
        regs[0xE9..0xEB].copy_from_slice(&CAL.t1.to_le_bytes());
        // pressure and humidity: a calibration and raw values that give 100000 Pa and 40.0 %
        regs[0x94..0x96].copy_from_slice(&12_500u16.to_le_bytes());
        regs[0x8E..0x92].copy_from_slice(&[0x00, 0x40, 0x00, 0x40]); // par_p5 and p6: 2^14, a slope of nothing
        regs[0x9C] = 0; // p9 to p11: a bend too small to see
        regs[0x9F] = 1;
        regs[0x1F..0x22].copy_from_slice(&[0x01, 0, 0]);
        regs[0xE1..0xE4].copy_from_slice(&[0x40, 0, 0]); // par_h5 1024 (the gain is 1/64), par_h1 0
        regs[0x25..0x27].copy_from_slice(&2560u16.to_be_bytes());
        regs[REG_FIELD as usize] = NEW_DATA;
        let mut c = Chip { regs, dead: false, mute: |_| false, glitch: None, writes: Vec::new(), log: Vec::new() };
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
        self.log.push(t.write()[0]);
        if self.dead || (self.mute)(t.write()[0]) {
            return false;
        }
        match *t.write() {
            [reg] => {
                rx.copy_from_slice(&self.regs[reg as usize..reg as usize + rx.len()]);
                if self.glitch.take_if(|g| *g == reg).is_some() {
                    rx[0] ^= 0x10;
                }
            }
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
    assert_eq!(chip.writes, [(0x70, 0x08), (0x71, 0), (0x72, 1), (0x75, 0), (0x74, 0x4D)]);
    assert_eq!(s.poll(&mut chip), 24_970);
    assert_eq!(chip.writes.last(), Some(&(0x74, 0x4D)), "the next measurement is started");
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

#[test]
fn pressure_and_humidity_come_from_the_measurement_the_temperature_came_from() {
    let mut chip = Chip::new(9_171_308);
    let mut s = Bme690::new();
    assert_eq!(s.air(&mut chip), None, "nothing was measured");
    s.poll(&mut chip);
    assert_eq!(s.air(&mut chip), None, "only set up");
    assert_eq!(s.poll(&mut chip), 24_970);
    assert_eq!(s.air(&mut chip), Some(Air { pressure_pa: Some(100_000), humidity_pm: Some(400) }));
    assert_eq!(s.air(&mut chip), None, "one measurement is one sample");
    s.poll(&mut chip);
    chip.log.clear();
    assert!(s.air(&mut chip).is_some());
    assert_eq!(chip.log, [0x25], "the calibration is read once");
}

#[test]
fn the_thermal_watchs_reading_takes_two_transactions_and_none_for_the_air() {
    let mut chip = Chip::new(9_171_308);
    let mut s = Bme690::new();
    s.poll(&mut chip);
    assert_eq!(chip.log, [0xD0, 0x8A, 0xE9, 0x70, 0x71, 0x72, 0x75, 0x74]);
    chip.log.clear();
    assert_eq!(s.poll(&mut chip), 24_970);
    assert_eq!(chip.log, [0x1D, 0x74]);
}

#[test]
fn what_fails_for_the_air_never_reaches_the_temperature() {
    // the humidity's register, then each of the three calibration blocks
    let mutes: [fn(u8) -> bool; 4] = [|r| r == 0x25, |r| r == 0x8E, |r| r == 0x9C, |r| r == 0xE1];
    for (i, mute) in mutes.into_iter().enumerate() {
        let mut chip = Chip::new(9_171_308);
        chip.mute = mute;
        let mut s = Bme690::new();
        s.poll(&mut chip);
        for round in 0..3 {
            assert_eq!(s.poll(&mut chip), 24_970, "mute {i}, round {round}");
            assert_eq!(s.air(&mut chip), Some(Air::default()), "mute {i}, round {round}");
        }
        chip.mute = |_| false;
        assert_eq!(s.poll(&mut chip), 24_970);
        assert_eq!(s.air(&mut chip), Some(Air { pressure_pa: Some(100_000), humidity_pm: Some(400) }), "mute {i}");
    }
}

#[test]
fn a_calibration_with_a_wrong_bit_is_not_kept() {
    let good = Some(Air { pressure_pa: Some(100_000), humidity_pm: Some(400) });
    for block in [0x8E, 0x9C, 0xE1] {
        let mut chip = Chip::new(9_171_308);
        chip.glitch = Some(block);
        let mut s = Bme690::new();
        s.poll(&mut chip);
        assert_eq!(s.poll(&mut chip), 24_970);
        assert_eq!(s.air(&mut chip), Some(Air::default()), "block {block:#x}");
        assert_eq!(s.poll(&mut chip), 24_970);
        assert_eq!(s.air(&mut chip), good, "block {block:#x}: read again with the next measurement");
    }
}

#[test]
fn a_humidity_that_was_skipped_is_none() {
    let mut chip = Chip::new(9_171_308);
    // a gain at which 0x8000 would be 50 %
    chip.regs[0xE1..0xE4].copy_from_slice(&[0x06, 0x40, 0]);
    let mut s = Bme690::new();
    s.poll(&mut chip);
    for (raw, want) in [(0x7FFFu16, Some(500)), (0x8000, None), (0x8001, Some(500))] {
        chip.regs[0x25..0x27].copy_from_slice(&raw.to_be_bytes());
        s.poll(&mut chip);
        assert_eq!(s.air(&mut chip), Some(Air { pressure_pa: Some(100_000), humidity_pm: want }), "{raw:#x}");
    }
}

/// The development badge's own bytes and what it made of them (check-a rows `air.calib` and `air.read`, 2026-12-24).
#[test]
fn the_badges_own_bytes_give_the_values_the_badge_showed() {
    const READ: [([u8; 8], i32, u32, u16); 10] = [
        ([0x6A, 0x66, 0x80, 0x70, 0x27, 0x00, 0x55, 0xE2], 32_370, 101_453, 236),
        ([0x6A, 0x67, 0x00, 0x70, 0x28, 0x00, 0x55, 0xE3], 32_370, 101_453, 236),
        ([0x6A, 0x67, 0x40, 0x70, 0x29, 0x00, 0x55, 0xDF], 32_380, 101_454, 236),
        ([0x6A, 0x68, 0x00, 0x70, 0x29, 0x80, 0x55, 0xE1], 32_380, 101_452, 236),
        ([0x6A, 0x68, 0x80, 0x70, 0x29, 0x80, 0x55, 0xE1], 32_380, 101_451, 236),
        ([0x6A, 0x68, 0x00, 0x70, 0x29, 0x00, 0x55, 0xE0], 32_380, 101_452, 236),
        ([0x6A, 0x69, 0x00, 0x70, 0x29, 0x80, 0x55, 0xDF], 32_380, 101_450, 236),
        ([0x6A, 0x67, 0x80, 0x70, 0x2A, 0x80, 0x55, 0xDF], 32_380, 101_455, 235),
        ([0x6A, 0x66, 0xC0, 0x70, 0x2A, 0x80, 0x55, 0xDE], 32_380, 101_457, 235),
        ([0x6A, 0x68, 0x80, 0x70, 0x2B, 0x00, 0x55, 0xE1], 32_390, 101_453, 236),
    ];
    let mut chip = Chip::new(0);
    chip.regs[0x8A..0x8D].copy_from_slice(&[0x27, 0x56, 0xF9]);
    chip.regs[0x8E..0x9A].copy_from_slice(&[0x5D, 0x17, 0xB5, 0x0F, 0x06, 0x01, 0x38, 0x4F, 0xE7, 0x62, 0x03, 0xFA]);
    chip.regs[0x9C..0xA0].copy_from_slice(&[0xE0, 0x12, 0x06, 0xF5]);
    chip.regs[0xE1..0xE8].copy_from_slice(&[0x17, 0xC6, 0x11, 0x32, 0x1E, 0x00, 0x4B]);
    chip.regs[0xE9..0xEB].copy_from_slice(&[0x0F, 0x58]);
    let mut s = Bme690::new();
    s.poll(&mut chip);
    for (i, (raw, mc, pa, pm)) in READ.into_iter().enumerate() {
        chip.regs[0x1F..0x27].copy_from_slice(&raw);
        assert_eq!(s.poll(&mut chip), mc, "reading {i}");
        assert_eq!(s.air(&mut chip), Some(Air { pressure_pa: Some(pa), humidity_pm: Some(pm) }), "reading {i}");
    }
}

#[test]
fn a_calibration_of_a_stuck_bus_and_a_pressure_out_of_range_are_no_air_values() {
    for stuck in [0u8, 0xFF] {
        let mut chip = Chip::new(9_171_308);
        chip.regs[0x8E..0x9A].fill(stuck);
        let mut s = Bme690::new();
        s.poll(&mut chip);
        assert_eq!(s.poll(&mut chip), 24_970);
        assert_eq!(s.air(&mut chip), Some(Air::default()));
    }
    let mut chip = Chip::new(9_171_308);
    chip.regs[0x94..0x96].copy_from_slice(&20_000u16.to_le_bytes()); // 160000 Pa
    let mut s = Bme690::new();
    s.poll(&mut chip);
    s.poll(&mut chip);
    assert_eq!(s.air(&mut chip), Some(Air { pressure_pa: None, humidity_pm: Some(400) }));
}
