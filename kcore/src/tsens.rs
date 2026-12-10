//! The P4's temperature sensor (LP_TSENS), pure part (#631): raw reading to milli-degrees, the five measuring ranges
//! and the rule for moving between them, and the factory calibration word. The kernel's platform code owns the
//! registers; this module only turns numbers into numbers, so the conversion is host-tested.
//!
//! The sensor output is one byte. Which temperature it means depends on the analog DAC range selected through the
//! SAR-ADC analog register (`Range::reg`): a reading is converted with the offset of the range in force, and a reading
//! near the edge of its range makes the driver retune to the neighbour and read again after the sensor settled.
//! Facts: the ESP32-P4 TRM and the IDF v6.1 register headers and sensor tables (read as a reference, no code taken).

/// A measuring range: the conversion offset, the analog register value that selects it, the measuring span in whole
/// degrees C, and the datasheet error bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub offset: i8,
    pub reg: u8,
    pub min: i16,
    pub max: i16,
    pub error: u8,
}

/// Hottest range first; the middle one is the default after power-up.
pub const RANGES: [Range; 5] = [
    Range { offset: -2, reg: 5, min: 50, max: 125, error: 3 },
    Range { offset: -1, reg: 7, min: 20, max: 100, error: 2 },
    Range { offset: 0, reg: 15, min: -10, max: 80, error: 1 },
    Range { offset: 1, reg: 11, min: -30, max: 50, error: 2 },
    Range { offset: 2, reg: 10, min: -40, max: 20, error: 3 },
];
pub const DEFAULT_RANGE: usize = 2;

/// The sensor's absolute measuring limits in whole degrees C: a reading outside is not believed.
pub const MEASURE_MIN_C: i32 = -40;
pub const MEASURE_MAX_C: i32 = 125;

/// Settling time the sensor needs after power-up, a range change or a reset before its output is true.
pub const SETTLE_US: u32 = 300;

/// Milli-degrees C of `raw` in range `range` (before calibration): `0.4386 * raw - 27.88 * offset - 20.52` degrees,
/// in fixed point.
pub const fn millidegrees(raw: u8, range: usize) -> i32 {
    (4386 * raw as i32 - 278_800 * RANGES[range].offset as i32 - 205_200) / 10
}

/// The calibration in tenths of a degree from the eFuse word (`RD_SYS_PART2_DATA3`, field TEMPERATURE_SENSOR): bits
/// 7..0 are the magnitude, bit 8 the sign (1 negative). 0 means "not calibrated".
pub const fn calibration_tenths(efuse_word: u32) -> i32 {
    let mag = (efuse_word & 0xFF) as i32;
    if efuse_word & 0x100 != 0 {
        -mag
    } else {
        mag
    }
}

/// The range a reading of `deg_c` whole degrees belongs to, from the edges of the tables (hottest above the second
/// range's maximum, and so on); the middle range between -10 and 80.
pub const fn range_for(deg_c: i32) -> usize {
    if deg_c >= RANGES[1].max as i32 {
        0
    } else if deg_c >= RANGES[2].max as i32 {
        1
    } else if deg_c <= RANGES[3].min as i32 {
        4
    } else if deg_c <= RANGES[2].min as i32 {
        3
    } else {
        DEFAULT_RANGE
    }
}

/// What the sensor wants after a raw reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// The temperature in milli-degrees C (calibrated).
    Temp(i32),
    /// Write `reg` to the analog range register, wait `SETTLE_US`, read again.
    Retune { reg: u8 },
    /// The reading is outside what the sensor can measure.
    OutOfRange,
}

/// The sensor's range state. The first reading always selects (and so writes) a range, as after power-up the analog
/// register's value is not known to be this one.
#[derive(Clone, Copy, Debug)]
pub struct Sensor {
    range: usize,
    selected: bool,
    calib_tenths: i32,
}

impl Sensor {
    pub const fn new(calib_tenths: i32) -> Self {
        Self { range: DEFAULT_RANGE, selected: false, calib_tenths }
    }

    pub const fn range(&self) -> usize {
        self.range
    }

    /// The analog register value of the range in force.
    pub const fn reg(&self) -> u8 {
        RANGES[self.range].reg
    }

    /// Takes one raw byte. After `Retune` the caller waits and reads again; a second retune in a row is impossible
    /// for a steady temperature, and callers bound the loop anyway.
    pub fn feed(&mut self, raw: u8) -> Reading {
        let mc = millidegrees(raw, self.range);
        let deg = mc / 1000;
        let r = RANGES[self.range];
        if self.selected && deg >= i32::from(r.min) && deg <= i32::from(r.max) {
            return self.finish(mc);
        }
        let next = range_for(deg);
        if self.selected && next == self.range {
            // Outside every range's span in the same direction (hotter than the hottest, colder than the coldest).
            return self.finish(mc);
        }
        self.range = next;
        self.selected = true;
        Reading::Retune { reg: RANGES[next].reg }
    }

    fn finish(&self, mc: i32) -> Reading {
        let cal = mc - self.calib_tenths * 100;
        if (MEASURE_MIN_C * 1000..=MEASURE_MAX_C * 1000).contains(&cal) {
            Reading::Temp(cal)
        } else {
            Reading::OutOfRange
        }
    }
}

#[cfg(test)]
mod tests;
