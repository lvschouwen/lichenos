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
        let mut c = Chip { regs, dead: false, mute: |_| false, writes: Vec::new(), log: Vec::new() };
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
    assert_eq!(chip.writes, [(0x70, 0x08), (0x71, 0), (0x72, 1), (0x74, 0x4D)]);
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
fn the_thermal_watchs_reading_takes_the_same_transactions_as_before_and_none_for_the_air() {
    let mut chip = Chip::new(9_171_308);
    let mut s = Bme690::new();
    s.poll(&mut chip);
    assert_eq!(chip.log, [0xD0, 0x8A, 0xE9, 0x70, 0x71, 0x72, 0x74]);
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
