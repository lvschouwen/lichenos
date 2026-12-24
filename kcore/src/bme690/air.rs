//! The BME690's air pressure and relative humidity (#771): the calibration registers and the compensation.
//!
//! Written from Bosch Sensortec's datasheet BST-BME690-DS001-04: the registers of tables 14 and 15, and the floating-point
//! formulas of section 3.6. Which calibration values are signed it does not say: see `Calib` for where that comes from. The
//! fixed point is our own, and so is every line of code: nothing here comes from Bosch's SensorAPI or another driver. Of the
//! datasheet's integer listing one fact is used, the place of h3 in the humidity's formula (`humidity_q16`).
//!
//! **Number ranges.** The temperature `t` is in degrees C times 2^16 and at most `T_MAX` away from 0 (`super::take`
//! refuses a reading outside the sensor's range first); a raw value is 24 or 16 bits by its registers. Each comment
//! `|x| < 2^n` below holds for every calibration a chip could hold, whichever of its values are signed: every step
//! is a sum of products of a calibration value, `t` and the raw value, so it is largest at the ends of their ranges, and
//! `no_calibration_and_no_reading_overflows` runs all of those ends.
use super::{read, Bus};

/// The largest temperature either way, in degrees C times 2^16: a little over the sensor's 85 C.
const T_MAX: i64 = 86 << 16;
/// `super::take` lets nothing past it (its milli-degrees are cut to tens).
const _: () = assert!(((*super::RANGE_MC.end() as i64 + 10) << 16) / 1000 <= T_MAX);
const _: () = assert!(((*super::RANGE_MC.start() as i64 - 10) << 16) / 1000 >= -T_MAX);

const REG_P_LOW: u8 = 0x8E; // par_p5 (2), p6 (2), p7, p8, p1 (2), p2 (2), p3, p4
const REG_P_HIGH: u8 = 0x9C; // par_p9 (2), p10, p11
const REG_H: u8 = 0xE1; // par_h5 [11:4], h5 [3:0] | h1 [3:0], h1 [11:4], h2, h4, h3, h6
const REG_HUM: u8 = 0x25; // the humidity's raw value, high byte first

/// The raw humidity when none was measured (section 5.3.3.1).
const SKIPPED: u16 = 0x8000;
/// The full accuracy range of the pressure (table 9), in Pa. Outside it is no reading.
const RANGE_PA: core::ops::RangeInclusive<i64> = 30_000..=110_000;
const FULL_PM: i64 = 1000;
/// How far past 0 or 100 % still counts as 0 or 100 %: the sensor's accuracy and hysteresis (table 8), and a little. A value
/// further out is no reading.
const OVER_PM: i64 = 50;

/// `x t + c 2^up`, down by 2^down: one step of a polynomial. Out of line, for size.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn step(x: i64, t: i64, c: i64, up: u32, down: u32) -> i64 {
    (x * t + (c << up)) >> down
}

/// The calibration of pressure (`p[0]` is par_p1) and humidity (`h[0]` is par_h1).
///
/// The BME690's datasheet names the registers and does not say which values are signed. The types here were looked up in the
/// documentation of public drivers for two older sensors of the same maker, whose formulas have the same terms and scales;
/// it cites the sections of their datasheets named below. Only the types are from there, no code:
/// - **Pressure: the BMP390** (BST-BMP390-DS002, sections 8.4 and 8.6). p1 to p4 are its P5 to P8 (u16, u16, s8, s8), p5 to p8
///   its P1 to P4 (s16, s16, s8, s8), and p9 to p11 its P9 to P11 (s16, s8, s8).
/// - **Humidity: the BME280** (BST-BME280-DS001, table 16). h2 is its H5 (s16), h3 its H3 (u8), h4 its H6 (s8) and h6 its H1
///   (u8); h2 has 8 bits here. h1 and h5 are its H4 and H2, both s16 there. Here they have 12 bits and are read as
///   positive: the humidity's zero and its gain, neither of them negative in a sensor that works.
///
/// The arithmetic below holds for both readings of every value all the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Calib {
    pub p: [i32; 11],
    pub h: [i32; 6],
}

impl Calib {
    /// None when a block reads as a bus stuck low or high, which is no calibration.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn parse(a: &[u8; 12], b: &[u8; 4], h: &[u8; 7]) -> Option<Calib> {
        let stuck = |s: &[u8]| s.iter().all(|&x| x == 0) || s.iter().all(|&x| x == 0xFF);
        if stuck(a) || stuck(b) || stuck(h) {
            return None;
        }
        let u16_at = |lo: u8, hi: u8| i32::from(u16::from_le_bytes([lo, hi]));
        let i16_at = |lo: u8, hi: u8| i32::from(i16::from_le_bytes([lo, hi]));
        let i8_at = |x: u8| i32::from(x as i8);
        let u12_at = |lo: u8, hi: u8| i32::from(hi) << 4 | i32::from(lo & 0x0F);
        Some(Calib {
            p: [
                u16_at(a[6], a[7]),
                u16_at(a[8], a[9]),
                i8_at(a[10]),
                i8_at(a[11]),
                i16_at(a[0], a[1]),
                i16_at(a[2], a[3]),
                i8_at(a[4]),
                i8_at(a[5]),
                i16_at(b[0], b[1]),
                i8_at(b[2]),
                i8_at(b[3]),
            ],
            h: [u12_at(h[1], h[2]), i8_at(h[3]), h[5].into(), i8_at(h[4]), u12_at(h[1] >> 4, h[0]), h[6].into()],
        })
    }

    /// Read twice, None when the two differ: the calibration is kept for as long as the sensor works, and nothing else would
    /// show a bit that fell over on the bus.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub(super) fn read(bus: &mut impl Bus) -> Option<Calib> {
        let c = Calib::read_once(bus)?;
        (Calib::read_once(bus)? == c).then_some(c)
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn read_once(bus: &mut impl Bus) -> Option<Calib> {
        let (mut a, mut b, mut h) = ([0u8; 12], [0u8; 4], [0u8; 7]);
        read(bus, REG_P_LOW, &mut a)?;
        read(bus, REG_P_HIGH, &mut b)?;
        read(bus, REG_H, &mut h)?;
        Calib::parse(&a, &b, &h)
    }

    /// The pressure in 1/256 Pa for temperature `t` (degrees C, 2^16) and the raw 24-bit value.
    ///
    /// With T in degrees C and N the raw value, the datasheet's formula is the sum of
    /// - `8 p1 + p2 T/2^6 + p3 T^2/2^8 + p4 T^3/2^15`,
    /// - `N ((p5 - 2^14) + (p6 - 2^14) T/2^9 + p7 T^2/2^12 + p8 T^3/2^17) / 2^20`,
    /// - `(N/2^24)^2 (p9 + p10 T + p11 N/2^17)`,
    ///
    /// each worked from the highest power of T down, so that no product needs more than 64 bits. A line's comment gives
    /// the power of two its result is held in, the bound of the sum in `step` and the bound of the result.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub(super) fn pressure_q8(&self, t: i64, adc: u32) -> i64 {
        let p = |i: usize| i64::from(self.p[i]);
        let n = i64::from(adc & 0x00FF_FFFF);
        // the offset: p4 T/2^7 + p3 (2^23, < 2^32), that by T/2^2 + p2 (2^41 to 2^16, < 2^58 to < 2^33), that by T/2^6 + 8 p1
        // (2^38 to 2^16, < 2^58 to < 2^36)
        let x = step(p(3), t, p(2), 23, 0);
        let x = step(x, t, p(1), 41, 25);
        let offset = step(x, t, p(0), 41, 22);
        // the slope: p8 T/2^5 + p7 (2^21, < 2^31), that by T/2^3 + (p6 - 2^14) (2^40 to 2^16, < 2^57 to < 2^33), that by
        // T/2^9 + (p5 - 2^14) (2^41 to 2^16, < 2^58 to < 2^33)
        let x = step(p(7), t, p(6), 21, 0);
        let x = step(x, t, p(5) - 16_384, 40, 24);
        let slope = step(x, t, p(4) - 16_384, 41, 25);
        // the slope times N/2^20 (2^36 to 2^16, < 2^57 to < 2^37) with the offset
        let straight = step(slope, n, offset, 20, 20);
        // the bend: p9 + p10 T + p11 N/2^17 (2^17, < 2^34), and that by (N/2^24)^2 at 2^26 (2^43 to 2^16, < 2^60 to < 2^33)
        let x = step(p(9) * 2, t, p(8), 17, 0) + p(10) * n;
        let bend = step(x, (n * n) >> 22, 0, 0, 27);
        (straight + bend) >> 8
    }

    /// The relative humidity in percent times 2^16, before it is cut to 0..=100 %.
    ///
    /// With D = T - 15 the datasheet's formula is
    /// `d = (N - 64 h1 - h2 D 5/2^4) h5/2^16 (1 + h4 D 5/2^16 (1 + h3 D 5/2^16))` and then `d (1 - h6 d/2^19)`
    /// (its first line, `5120 T - 76800`, is 5120 D).
    ///
    /// The datasheet's two listings differ in the place of h3: the integer one has it inside the term of h4, as above, the
    /// floating-point one has two factors, `(1 + h4 D 5/2^16) (1 + h3 D 5/2^16)`. The first is followed: the BME280's
    /// floating-point listing, with the same terms, has it inside too. They are the same where h3 is 0, as on the
    /// development badge, which so cannot tell them apart.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub(super) fn humidity_q16(&self, t: i64, adc: u16) -> i64 {
        let h = |i: usize| i64::from(self.h[i]);
        // 5 D at 2^16, < 2^25
        let d5 = (t - (15 << 16)) * 5;
        // N - 64 h1 - h2 D 5/2^4 at 2^20, < 2^39; by h5/2^16: 2^36 to 2^16, < 2^51 to < 2^31
        let raw = step(-h(1), d5, i64::from(adc) - 64 * h(0), 20, 0);
        let gain = step(raw, h(4), 0, 0, 20);
        // the temperature's factor: h3's part 2^32 to 2^24, < 2^34 to < 2^26; h4 D 5 (< 2^33) times that: 2^56 to 2^24,
        // < 2^59 to < 2^27
        let warmth = step(h(3) * d5, step(h(2), d5, 1, 32, 8), 1, 56, 32);
        // d: 2^40 to 2^16, < 2^58 to < 2^33; its square's part from d at 2^8 (< 2^25): 2^16 times 2^19, < 2^58
        let d = step(gain, warmth, 0, 0, 24);
        let d8 = d >> 8;
        d - step(h(5) * d8, d8, 0, 0, 19)
    }

    /// The pressure in Pa, None outside the sensor's range.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub(super) fn pascal(&self, t: i64, adc: u32) -> Option<u32> {
        let pa = (self.pressure_q8(t, adc) + 128) >> 8;
        RANGE_PA.contains(&pa).then_some(pa as u32)
    }

    /// The relative humidity in tenths of a percent, 0..=1000. The datasheet cuts any result to that; here only one that is
    /// near it, so that a calibration read wrongly shows nothing instead of 0 or 100 %.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub(super) fn permille(&self, t: i64, adc: u16) -> Option<u16> {
        if adc == SKIPPED {
            return None;
        }
        let pm = (self.humidity_q16(t, adc) * 10 + (1 << 15)) >> 16;
        (-OVER_PM..=FULL_PM + OVER_PM).contains(&pm).then(|| pm.clamp(0, FULL_PM) as u16)
    }
}

/// The raw humidity of the last measurement.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn raw_humidity(bus: &mut impl Bus) -> Option<u16> {
    let mut b = [0u8; 2];
    read(bus, REG_HUM, &mut b)?;
    Some(u16::from_be_bytes(b))
}

#[cfg(test)]
mod tests;
