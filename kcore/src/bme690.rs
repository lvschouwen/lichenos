//! The BME690's temperature, and nothing else (#631): the sensor beside the cells, which the cell-side thermal
//! shutdown reads. Pure logic over a bus function. The gas heater stays off (it biases the reading) and pressure and
//! humidity are skipped.
//!
//! One `poll` is a few short transactions and never waits: it takes the result of the forced measurement the previous
//! `poll` started and starts the next one. Any fault (no answer, another chip, an empty calibration, no new data, a
//! value outside the sensor's range) is "no reading", and the chip is set up again on the next call: a broken sensor
//! must never look like a hot one.
//!
//! The register layout and the temperature compensation follow Bosch Sensortec's BME69x SensorAPI (`bme69x.c`,
//! BSD-3-Clause, see `NOTICE`), rewritten here for the temperature alone.
use crate::i2c::Txn;

pub const ADDR: u8 = 0x76;
const CHIP_ID: u8 = 0x61;

const REG_FIELD: u8 = 0x1D; // status (new data: bit 7), ..., temperature ADC in bytes 5..8
const REG_CTRL_GAS_0: u8 = 0x70; // heat_off: bit 3
const REG_CTRL_GAS_1: u8 = 0x71; // run_gas: off at 0
const REG_CTRL_HUM: u8 = 0x72;
const REG_CTRL_MEAS: u8 = 0x74; // osrs_t [7:5], osrs_p [4:2], mode [1:0]
const REG_PAR_T2: u8 = 0x8A; // par_t2 (2, little endian), par_t3 (1)
const REG_CHIP_ID: u8 = 0xD0;
const REG_PAR_T1: u8 = 0xE9; // par_t1 (2, little endian)
/// Temperature oversampling 2x, pressure skipped, forced mode.
const MEASURE: u8 = 2 << 5 | 1;
const NEW_DATA: u8 = 0x80;
/// The sensor's operating range in milli-degrees C.
const RANGE_MC: core::ops::RangeInclusive<i32> = -40_000..=85_000;

/// The chip's temperature calibration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Calib {
    pub t1: u16,
    pub t2: u16,
    pub t3: i8,
}

impl Calib {
    /// A bus stuck low or high reads as all zeros or all ones: neither is a calibration.
    fn plausible(&self) -> bool {
        self.t1 != 0 && self.t1 != u16::MAX && self.t2 != 0 && self.t2 != u16::MAX
    }

    /// The temperature in milli-degrees C for a 24-bit ADC value.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn millicelsius(&self, adc: u32) -> i32 {
        let d = i64::from(adc & 0x00FF_FFFF) - 256 * i64::from(self.t1);
        let linear = (d * i64::from(self.t2) * (1 << 18) + d * d * i64::from(self.t3)) / (1 << 32);
        // linear * 25 / 16384 is centi-degrees
        (linear * 25 / 16_384) as i32 * 10
    }
}

/// One transaction: writes then reads, true when the chip answered both.
pub trait Bus {
    fn transfer(&mut self, t: &Txn, rx: &mut [u8]) -> bool;
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn read(bus: &mut impl Bus, reg: u8, out: &mut [u8]) -> Option<()> {
    let t = Txn::new(ADDR, &[reg], out.len())?;
    bus.transfer(&t, out).then_some(())
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn write(bus: &mut impl Bus, reg: u8, value: u8) -> Option<()> {
    let t = Txn::new(ADDR, &[reg, value], 0)?;
    bus.transfer(&t, &mut []).then_some(())
}

/// Checks the chip, reads its calibration, turns the heater off and starts the first measurement.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn set_up(bus: &mut impl Bus) -> Option<Calib> {
    let (mut id, mut t2, mut t1) = ([0u8; 1], [0u8; 3], [0u8; 2]);
    read(bus, REG_CHIP_ID, &mut id)?;
    if id[0] != CHIP_ID {
        return None;
    }
    read(bus, REG_PAR_T2, &mut t2)?;
    read(bus, REG_PAR_T1, &mut t1)?;
    let c = Calib { t1: u16::from_le_bytes(t1), t2: u16::from_le_bytes([t2[0], t2[1]]), t3: t2[2] as i8 };
    if !c.plausible() {
        return None;
    }
    write(bus, REG_CTRL_GAS_0, 0x08)?;
    write(bus, REG_CTRL_GAS_1, 0)?;
    write(bus, REG_CTRL_HUM, 0)?;
    write(bus, REG_CTRL_MEAS, MEASURE)?;
    Some(c)
}

/// The last measurement's temperature, and the next one started.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn take(bus: &mut impl Bus, c: &Calib) -> Option<i32> {
    let mut f = [0u8; 8];
    read(bus, REG_FIELD, &mut f)?;
    write(bus, REG_CTRL_MEAS, MEASURE)?;
    if f[0] & NEW_DATA == 0 {
        return None;
    }
    let mc = c.millicelsius(u32::from(f[5]) << 16 | u32::from(f[6]) << 8 | u32::from(f[7]));
    RANGE_MC.contains(&mc).then_some(mc)
}

/// The sensor's state: its calibration while it works.
#[derive(Clone, Copy, Debug, Default)]
pub struct Bme690 {
    calib: Option<Calib>,
}

impl Bme690 {
    pub const fn new() -> Self {
        Bme690 { calib: None }
    }

    /// The temperature in milli-degrees C, or 0 (no reading). The first call after a fault only sets the chip up.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn poll(&mut self, bus: &mut impl Bus) -> i32 {
        let Some(c) = self.calib else {
            self.calib = set_up(bus);
            return 0;
        };
        match take(bus, &c) {
            Some(mc) => mc,
            None => {
                self.calib = None;
                0
            }
        }
    }
}

#[cfg(test)]
mod tests;
