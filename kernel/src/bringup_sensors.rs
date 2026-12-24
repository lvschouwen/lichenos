//! The sensors on the keyboard's bus (#771, check-a, after the keyboard's rows, with its service stopped):
//! - `air.calib` (INFO): the BME690's calibration bytes as they are, for the values whose sign the datasheet leaves open;
//! - `air.time`: how long one measurement takes, with the temperature alone and with pressure and humidity, against the
//!   bound the driver's documentation gives (39 ms);
//! - `air.read`: the driver's own values, ten times, with the raw ones beside them.
//! - `motion.bare` (INFO): what the BMI270 gives without the 8 KB program that its datasheet wants after every start. The
//!   program ships only if nothing comes without it (owner, #771).
use crate::bringup::{begin, record};
use crate::input;
use crate::timebase::now_us;
use lichen_kcore::bme690::{Air, Bme690, Bus, ADDR, HUMIDITY, MEASURE, MEASURE_TEMP, MEASURING};
use lichen_kcore::check::Tally;
use lichen_kcore::i2c::Txn;

const CTRL_HUM: u8 = 0x72;
const CTRL_MEAS: u8 = 0x74;
const FIELD: u8 = 0x1D;
/// Seven conversions of at most 5.5 ms.
const BOUND_US: u64 = 39_000;
/// Longer than any measurement: the row gives up.
const GIVE_UP_US: u64 = 500_000;
const READS: usize = 10;

struct I2c0;
impl Bus for I2c0 {
    fn transfer(&mut self, t: &Txn, rx: &mut [u8]) -> bool {
        input::transact(t, rx).is_ok()
    }
}

fn read<const N: usize>(reg: u8) -> Option<[u8; N]> {
    read_at(ADDR, reg)
}

fn write(reg: u8, v: u8) -> Option<()> {
    write_at(ADDR, reg, v)
}

fn read_at<const N: usize>(addr: u8, reg: u8) -> Option<[u8; N]> {
    let mut b = [0u8; N];
    input::transact(&Txn::new(addr, &[reg], N)?, &mut b).ok()?;
    Some(b)
}

fn write_at(addr: u8, reg: u8, v: u8) -> Option<()> {
    input::transact(&Txn::new(addr, &[reg, v], 0)?, &mut []).ok()
}

fn wait_us(us: u64) {
    let t0 = now_us();
    while now_us() - t0 < us {}
}

pub fn run(t: &mut Tally) {
    begin("sensors");
    calib(t);
    let times = (measure_us(0, MEASURE_TEMP), measure_us(HUMIDITY, MEASURE));
    let ok = matches!(times, (Some(_), Some(all)) if all <= BOUND_US);
    record(t, "air.time", Some(ok), format_args!("us: temperature alone, all three = {times:?}; bound {BOUND_US}"));
    air(t);
    motion(t);
}

fn calib(t: &mut Tally) {
    let (a, p, q, h, g) = (read::<3>(0x8A), read::<12>(0x8E), read::<4>(0x9C), read::<7>(0xE1), read::<2>(0xE9));
    record(t, "air.calib", None, format_args!("8a {a:02x?} 8e {p:02x?} 9c {q:02x?} e1 {h:02x?} e9 {g:02x?}"));
}

/// Starts one measurement and waits for the chip to say it is done. None when it does not start or end.
fn measure_us(hum: u8, meas: u8) -> Option<u64> {
    write(CTRL_HUM, hum)?;
    write(CTRL_MEAS, meas)?;
    let (t0, mut started) = (now_us(), false);
    while now_us() - t0 < GIVE_UP_US {
        let on = read::<1>(FIELD)?[0] & MEASURING != 0;
        if started && !on {
            return Some(now_us() - t0);
        }
        started |= on;
    }
    None
}

fn air(t: &mut Tally) {
    let mut s = Bme690::new();
    s.poll(&mut I2c0);
    let mut good = 0;
    for i in 0..READS {
        wait_us(2 * BOUND_US);
        let mc = s.poll(&mut I2c0);
        let air = s.air(&mut I2c0).unwrap_or_default();
        good += usize::from(mc != 0 && matches!(air, Air { pressure_pa: Some(_), humidity_pm: Some(1..=999) }));
        // the driver started the next measurement: the registers keep this one until that is done
        let raw = read::<10>(FIELD);
        crate::kprintln!("sensors: air {i}: {mc} mC {air:?} raw {raw:02x?}");
    }
    record(t, "air.read", Some(good == READS), format_args!("{good} of {READS} with all three values in range"));
}

/// The BMI270, its registers and values as its datasheet names them (BST-BMI270-DS000-08, 5.2).
mod bmi270 {
    pub const ADDR: u8 = 0x69;
    pub const CHIP_ID: u8 = 0x00;
    /// Bit 7 a new acceleration, bit 6 a new rate of turn.
    pub const STATUS: u8 = 0x03;
    /// Acceleration x, y, z, then rate of turn x, y, z, each 16 bits, low byte first.
    pub const DATA_8: u8 = 0x0C;
    /// 24 bits, 39 us each; it runs once the sensor does.
    pub const SENSORTIME: u8 = 0x18;
    /// Then the temperature's two bytes (0x8000: none).
    pub const INTERNAL_STATUS: u8 = 0x21;
    pub const PWR_CONF: u8 = 0x7C;
    pub const PWR_CTRL: u8 = 0x7D;
    pub const CMD: u8 = 0x7E;
    pub const SOFT_RESET: u8 = 0xB6;
    /// Temperature, acceleration and rate of turn on.
    pub const ALL_ON: u8 = 0b1110;
}

/// Everything on, without the program, and then ten looks at the values. Ends with a reset, so nothing stays on.
fn motion(t: &mut Tally) {
    use bmi270::*;
    let started = write_at(bmi270::ADDR, CMD, SOFT_RESET).and_then(|()| {
        wait_us(5_000);
        write_at(bmi270::ADDR, PWR_CONF, 0)?;
        wait_us(1_000);
        write_at(bmi270::ADDR, PWR_CTRL, ALL_ON)?;
        read_at::<1>(bmi270::ADDR, PWR_CTRL)
    });
    let id = read_at::<1>(bmi270::ADDR, CHIP_ID);
    let (mut acc, mut turn) = (0, 0);
    for i in 0..READS {
        wait_us(50_000);
        let status = read_at::<1>(bmi270::ADDR, STATUS);
        let (data, time) = (read_at::<12>(bmi270::ADDR, DATA_8), read_at::<3>(bmi270::ADDR, SENSORTIME));
        let inner = read_at::<3>(bmi270::ADDR, INTERNAL_STATUS);
        let Some(d) = data else { continue };
        let v: [i16; 6] = core::array::from_fn(|k| i16::from_le_bytes([d[2 * k], d[2 * k + 1]]));
        acc += usize::from(v[..3].iter().any(|x| *x != 0));
        turn += usize::from(v[3..].iter().any(|x| *x != 0));
        crate::kprintln!("sensors: motion {i}: {v:?} status {status:02x?} time {time:02x?} inner {inner:02x?}");
    }
    let _ = write_at(bmi270::ADDR, CMD, SOFT_RESET);
    record(
        t,
        "motion.bare",
        None,
        format_args!(
            "id {id:02x?} on {started:02x?}; not all zero: acceleration {acc}, rate of turn {turn} of {READS}"
        ),
    );
}
