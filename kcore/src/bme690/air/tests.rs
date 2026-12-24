extern crate std;
use super::*;

/// What a calibration value of `bits` bits can be, signed or not.
fn span(bits: u32) -> [i32; 2] {
    [-(1 << (bits - 1)), (1 << bits) - 1]
}
const P_BITS: [u32; 11] = [16, 16, 8, 8, 16, 16, 8, 8, 16, 8, 8];
const H_BITS: [u32; 6] = [12, 8, 8, 8, 12, 8];

/// The datasheet's floating-point formula for the pressure (section 3.6), in Pa: the independent calculation.
fn reference_pa(c: &Calib, t: f64, adc: u32) -> f64 {
    let p = c.p.map(f64::from);
    let two = |e: i32| 2f64.powi(e);
    let n = f64::from(adc);
    let offset = p[0] * 8.0 + p[1] / two(6) * t + p[2] / two(8) * t * t + p[3] / two(15) * t * t * t;
    let slope = (p[4] - two(14)) / two(20)
        + (p[5] - two(14)) / two(29) * t
        + p[6] / two(32) * t * t
        + p[7] / two(37) * t * t * t;
    let square = p[8] / two(48) + p[9] / two(48) * t;
    offset + n * slope + n * n * square + n * n * n * p[10] / two(65)
}

/// The same for the humidity, in percent, before the cut to 0..=100; h3 stands inside h4's term (see `humidity_q16`).
fn reference_rh(c: &Calib, t: f64, adc: u16) -> f64 {
    let h = c.h.map(f64::from);
    let v1 = t * 5120.0 - 76_800.0;
    let v2 = f64::from(adc) - (h[0] * 64.0 + h[1] / 16_384.0 * v1);
    let v3 = v2 * h[4] / 65_536.0 * (1.0 + h[3] / 67_108_864.0 * v1 * (1.0 + h[2] / 67_108_864.0 * v1));
    v3 * (1.0 - h[5] / 524_288.0 * v3)
}

/// xorshift64*: the same numbers in every run.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 16
    }
    fn within(&mut self, [lo, hi]: [i32; 2]) -> i32 {
        lo + (self.next() % (hi - lo + 1) as u64) as i32
    }
    fn calib(&mut self) -> Calib {
        Calib { p: P_BITS.map(|b| self.within(span(b))), h: H_BITS.map(|b| self.within(span(b))) }
    }
    fn t(&mut self) -> i64 {
        i64::from(self.within([-T_MAX as i32, T_MAX as i32]))
    }
}

#[test]
fn no_calibration_and_no_reading_overflows() {
    // the arithmetic below is only checked in a build that traps an overflow: make sure this one does
    let max = std::hint::black_box(i64::MAX);
    assert!(std::panic::catch_unwind(|| max + 1).is_err(), "built without overflow checks");
    for t in [-T_MAX, 0, 15 << 16, T_MAX] {
        for corner in 0..1u32 << 11 {
            let mut c = Calib { p: [0; 11], h: [0; 6] };
            for (i, p) in c.p.iter_mut().enumerate() {
                *p = span(P_BITS[i])[(corner >> i & 1) as usize];
            }
            for (i, h) in c.h.iter_mut().enumerate() {
                *h = span(H_BITS[i])[(corner >> i & 1) as usize];
            }
            for adc in [0, 0x00FF_FFFF] {
                c.pressure_q8(t, adc);
                c.pascal(t, adc);
                assert!(c.permille(t, adc as u16).is_none_or(|pm| pm <= 1000));
            }
        }
    }
}

#[test]
fn the_fixed_point_agrees_with_the_datasheets_formula_for_any_calibration_and_reading() {
    let mut r = Rng(0x771);
    let (mut worst_pa, mut worst_rh) = (0f64, 0f64);
    for _ in 0..400_000 {
        let (c, t, n) = (r.calib(), r.t(), r.next() as u32);
        let deg = t as f64 / 65_536.0;
        let adc = n & 0x00FF_FFFF;
        worst_pa = worst_pa.max((c.pressure_q8(t, adc) as f64 / 256.0 - reference_pa(&c, deg, adc)).abs());
        let hum = (n >> 8) as u16;
        let (got, want) = (c.humidity_q16(t, hum) as f64 / 65_536.0, reference_rh(&c, deg, hum));
        worst_rh = worst_rh.max((got.clamp(0.0, 100.0) - want.clamp(0.0, 100.0)).abs());
    }
    assert!(worst_pa < 0.01, "pressure off by {worst_pa} Pa");
    assert!(worst_rh < 0.02, "humidity off by {worst_rh} %");
}

#[test]
fn values_a_badge_reads_come_out_to_the_pascal_and_the_tenth_of_a_percent() {
    // Made up, of the size a real chip's have: near 1000 hPa and 50 % in a room.
    let c = Calib { p: [30_000, 20_000, -7, 1, 1500, -500, 30, 0, 5000, 20, -60], h: [280, 0, 10, 30, 1000, 30] };
    let mut seen = 0;
    for t in (0..=40).map(|d| d << 16) {
        for step in 0..200u32 {
            let (n, hum) = (7_000_000 + step * 20_000, (18_000 + step * 80) as u16);
            let deg = t as f64 / 65_536.0;
            let want = reference_pa(&c, deg, n);
            match c.pascal(t, n) {
                Some(pa) => {
                    seen += 1;
                    assert!((f64::from(pa) - want).abs() <= 0.51, "{pa} for {want}");
                }
                None => assert!(!(30_000.4..109_999.6).contains(&want), "{want} Pa is in range"),
            }
            let want = reference_rh(&c, deg, hum) * 10.0;
            match c.permille(t, hum) {
                Some(pm) => assert!((f64::from(pm) - want.clamp(0.0, 1000.0)).abs() <= 0.51, "{pm} for {want}"),
                None => assert!(!(-50.0..1050.0).contains(&want), "{want} is near enough"),
            }
        }
    }
    assert!(seen > 1000, "{seen} readings in range: the sample says nothing");
}

#[test]
fn h3_corrects_the_term_of_h4_and_not_the_whole_humidity() {
    // 65 C is 50 above the 15 of the formula: x = 5120 * 50 / 2^26 = 0.003814697265625
    // h3 x = 64 x = 0.244140625 and h4 x = 32 x = 0.1220703125
    // the raw value 2560 at a gain of 1024 / 2^16 is 40 %, and 40 * (1 + 0.1220703125 * 1.244140625) = 46.0749 %
    // (as two factors it would be 40 * 1.1220703125 * 1.244140625 = 55.8405 %)
    let c = Calib { p: [0; 11], h: [0, 0, 64, 32, 1024, 0] };
    let got = c.humidity_q16(65 << 16, 2560) as f64 / 65_536.0;
    assert!((got - 46.0749).abs() < 0.0002, "{got}");
    assert_eq!(c.permille(65 << 16, 2560), Some(461));
}

#[test]
fn every_calibration_value_is_read_from_the_datasheets_register() {
    let mut regs = [0u8; 256];
    for (at, r) in regs.iter_mut().enumerate() {
        *r = (at as u8).wrapping_mul(3); // 0x8E.. and 0xE1.. have their top bit both ways
    }
    struct Regs([u8; 256]);
    impl Bus for Regs {
        fn transfer(&mut self, t: &crate::i2c::Txn, rx: &mut [u8]) -> bool {
            let at = usize::from(t.write()[0]);
            rx.copy_from_slice(&self.0[at..at + rx.len()]);
            true
        }
    }
    let c = Calib::read(&mut Regs(regs)).unwrap();
    // tables 14 and 15: low byte's register, high byte's
    let two = |lo: usize, hi: usize| u16::from_le_bytes([regs[lo], regs[hi]]);
    let signed = |at: usize| i32::from(regs[at] as i8);
    assert_eq!(c.p[0], i32::from(two(0x94, 0x95)));
    assert_eq!(c.p[1], i32::from(two(0x96, 0x97)));
    assert_eq!((c.p[2], c.p[3]), (signed(0x98), signed(0x99)));
    assert_eq!(c.p[4], i32::from(two(0x8E, 0x8F) as i16));
    assert_eq!(c.p[5], i32::from(two(0x90, 0x91) as i16));
    assert_eq!((c.p[6], c.p[7]), (signed(0x92), signed(0x93)));
    assert_eq!(c.p[8], i32::from(two(0x9C, 0x9D) as i16));
    assert_eq!((c.p[9], c.p[10]), (signed(0x9E), signed(0x9F)));
    assert_eq!(c.h[0], i32::from(regs[0xE3]) * 16 + i32::from(regs[0xE2] % 16));
    assert_eq!((c.h[1], c.h[2], c.h[3]), (signed(0xE4), regs[0xE6].into(), signed(0xE5)));
    assert_eq!(c.h[4], i32::from(regs[0xE1]) * 16 + i32::from(regs[0xE2] / 16));
    assert_eq!(c.h[5], regs[0xE7].into());
}
