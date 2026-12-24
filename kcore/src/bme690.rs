//! The BME690: the temperature beside the cells, which the cell-side thermal shutdown reads (#631), and the air
//! pressure and humidity for the apps (#771, `air`). Pure logic over a bus function. The gas heater stays off: it biases
//! the temperature.
//!
//! **The temperature comes first.** `poll` is the thermal watch's: its transactions are those it needs for the
//! temperature, and no fault of the other two values reaches it. `air` runs after it, on the measurement `poll` has just
//! read: two more bytes, and the calibration of pressure and humidity when that is not known yet. What fails there is
//! missing from the air values only.
//!
//! One `poll` is a few short transactions and never waits: it takes the result of the forced measurement the previous
//! `poll` started and starts the next one. Any fault (no answer, another chip, an empty calibration, no new data, a
//! value outside the sensor's range) is "no reading", and the chip is set up again on the next call: a broken sensor
//! must never look like a hot one.
//!
//! One measurement is a temperature at 2x, a pressure at 4x and a humidity at 1x: seven conversions. The datasheet gives
//! 182 pressure samples per second at the lowest oversampling (table 9), so a conversion takes at most 5.5 ms and all of
//! it under 39 ms, of the watch's 5 s (measured on the badge: 16 ms, and 5 ms for the temperature alone). The sensor
//! converts the temperature first, and as often as without the others.
//!
//! The register layout and the temperature compensation follow Bosch Sensortec's BME69x SensorAPI (`bme69x.c`,
//! BSD-3-Clause, see `NOTICE`), rewritten here for the temperature alone. Pressure and humidity are not from there: see
//! `air`.
use crate::i2c::Txn;

mod air;

pub const ADDR: u8 = 0x76;
const CHIP_ID: u8 = 0x61;

const REG_FIELD: u8 = 0x1D; // status (new data: bit 7), ..., pressure ADC in bytes 2..5, temperature in 5..8
const REG_CTRL_GAS_0: u8 = 0x70; // heat_off: bit 3
const REG_CTRL_GAS_1: u8 = 0x71; // run_gas: off at 0
const REG_CTRL_HUM: u8 = 0x72;
const REG_CTRL_MEAS: u8 = 0x74; // osrs_t [7:5], osrs_p [4:2], mode [1:0]
const REG_CONFIG: u8 = 0x75; // filter [4:2], spi_3w_en [0]
const REG_PAR_T2: u8 = 0x8A; // par_t2 (2, little endian), par_t3 (1)
const REG_CHIP_ID: u8 = 0xD0;
const REG_PAR_T1: u8 = 0xE9; // par_t1 (2, little endian)
/// Temperature oversampling 2x, pressure 4x, forced mode.
pub const MEASURE: u8 = 2 << 5 | 3 << 2 | 1;
/// The same without pressure: with the humidity off too, a measurement of the temperature alone (the bench times it).
pub const MEASURE_TEMP: u8 = 2 << 5 | 1;
/// Humidity oversampling 1x.
pub const HUMIDITY: u8 = 1;
const NEW_DATA: u8 = 0x80;
/// In the status byte while a measurement runs.
pub const MEASURING: u8 = 0x20;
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

    /// The temperature in degrees C times 2^16 for a 24-bit ADC value.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn linear(&self, adc: u32) -> i64 {
        let d = i64::from(adc & 0x00FF_FFFF) - 256 * i64::from(self.t1);
        (d * i64::from(self.t2) * (1 << 18) + d * d * i64::from(self.t3)) / (1 << 32)
    }

    /// The temperature in milli-degrees C for a 24-bit ADC value.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn millicelsius(&self, adc: u32) -> i32 {
        // linear * 25 / 16384 is centi-degrees
        (self.linear(adc) * 25 / 16_384) as i32 * 10
    }
}

/// The 24-bit value of a field's three bytes.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn adc(b: &[u8]) -> u32 {
    b.iter().fold(0, |v, &x| v << 8 | u32::from(x))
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
    write(bus, REG_CTRL_HUM, HUMIDITY)?;
    // No filter, as after a power-on: it would hold a rising temperature back.
    write(bus, REG_CONFIG, 0)?;
    write(bus, REG_CTRL_MEAS, MEASURE)?;
    Some(c)
}

/// What `poll` read of a measurement and `air` needs: the temperature (degrees C, 2^16) and the raw pressure.
#[derive(Clone, Copy, Debug)]
struct Taken {
    mc: i32,
    linear: i64,
    pressure: u32,
}

/// The last measurement, and the next one started.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn take(bus: &mut impl Bus, c: &Calib) -> Option<Taken> {
    let mut f = [0u8; 8];
    read(bus, REG_FIELD, &mut f)?;
    write(bus, REG_CTRL_MEAS, MEASURE)?;
    // Never a value of a measurement that is not finished: the chip fills these registers, and sets this flag, only when a
    // whole measurement is done (sections 5.3.5 and 5.3.6: shadowed while they are read), and the flag and the value come
    // out of one transaction. A poll that comes too soon after the last (a stalled serve pass) finds the flag clear, which
    // is no reading.
    if f[0] & NEW_DATA == 0 {
        return None;
    }
    let raw = adc(&f[5..]);
    let mc = c.millicelsius(raw);
    RANGE_MC.contains(&mc).then(|| Taken { mc, linear: c.linear(raw), pressure: adc(&f[2..5]) })
}

/// The air values of one measurement; None for one that could not be read or is outside the sensor's range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Air {
    pub pressure_pa: Option<u32>,
    /// Relative humidity in tenths of a percent, 0..=1000: of the air at the sensor's own temperature.
    pub humidity_pm: Option<u16>,
}

/// The sensor's state: its calibration while it works, that of pressure and humidity once it was read, and the
/// measurement the last `poll` read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Bme690 {
    calib: Option<Calib>,
    air: Option<air::Calib>,
    taken: Option<Taken>,
}

impl Bme690 {
    pub const fn new() -> Self {
        Bme690 { calib: None, air: None, taken: None }
    }

    /// The temperature in milli-degrees C, or 0 (no reading). The first call after a fault only sets the chip up.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn poll(&mut self, bus: &mut impl Bus) -> i32 {
        self.taken = None;
        let Some(c) = self.calib else {
            self.calib = set_up(bus);
            self.air = None;
            return 0;
        };
        self.taken = take(bus, &c);
        if self.taken.is_none() {
            self.calib = None;
        }
        self.taken.map_or(0, |t| t.mc)
    }

    /// Pressure and humidity of the measurement the last `poll` returned a temperature for; None without one. Call it
    /// right after `poll`: the humidity stays in its register until the measurement started there is complete.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn air(&mut self, bus: &mut impl Bus) -> Option<Air> {
        let t = self.taken.take()?;
        let hum = air::raw_humidity(bus);
        if self.air.is_none() && hum.is_some() {
            self.air = air::Calib::read(bus);
        }
        let Some(c) = self.air else { return Some(Air::default()) };
        Some(Air {
            pressure_pa: c.pascal(t.linear, t.pressure),
            humidity_pm: hum.and_then(|h| c.permille(t.linear, h)),
        })
    }
}

#[cfg(test)]
mod tests;
