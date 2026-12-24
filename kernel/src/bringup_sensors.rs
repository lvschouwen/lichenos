//! The sensors on the keyboard's bus (#771, check-a, after the keyboard's rows, with its service stopped):
//! - `air.calib` (INFO): the BME690's calibration bytes as they are, for the values whose sign the datasheet leaves open;
//! - `air.time`: how long one measurement takes, with the temperature alone and with pressure and humidity, against the
//!   bound the driver's documentation gives (39 ms);
//! - `air.read`: the driver's own values, ten times, with the raw ones beside them.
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
    let mut b = [0u8; N];
    input::transact(&Txn::new(ADDR, &[reg], N)?, &mut b).ok()?;
    Some(b)
}

fn write(reg: u8, v: u8) -> Option<()> {
    input::transact(&Txn::new(ADDR, &[reg, v], 0)?, &mut []).ok()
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
