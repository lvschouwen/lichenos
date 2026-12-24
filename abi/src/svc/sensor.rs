//! The sensor service (#771, `id::SENSOR`): typed, rate-limited readings of the board's environment sensor (BME690) and
//! motion sensor (BMI270), with timestamps, validity and an explicit state. The kernel serves it and keeps the I2C bus
//! (#629): no app ever gets a raw bus capability, and a reading is a value the service already judged, never a register.
//!
//! **Rate limiting by design.** The service samples at its own pace (`SensorInfo::min_interval_ms`; the environment sensor
//! is the thermal watch's, which measures every 5 s); `READ_*` returns the
//! latest sample, so a faster caller gets the same `seq` again, never a new bus transaction. Nothing here waits: no sample
//! yet is `EAGAIN`, an absent chip `ENODEV`, a disabled one `EACCES` (the owner switched it off), a faulted one `EIO`.
//!
//! **Validity.** Every environment field has a valid bit; a field that is not valid is zero on the wire (one encoding per
//! value). Temperature carries the owner's calibration offset already applied (`offset_mc` says how much). The gas value is
//! a raw resistance with a *trend* (rising, steady, falling over the service's history window): never an absolute
//! air-quality claim. Timestamps are the monotonic clock (`TIME_MONO`) of the sample; UTC is the app's business
//! (`system::time`).
//!
//! **Motion events are opt-in.** `MOTION_ARM` turns the BMI270's event engine on (any-motion, no-motion, tap, steps) for
//! the whole system while any connection asked for it; `MOTION_POLL` returns the events after a sequence number (bounded
//! queue, the loss is counted). Readings of acceleration and rotation need no arming. No op blocks or subscribes: the
//! caller polls, at the service's rate.
//!
//! **Capabilities** (`manifest::op_needs`): reading and polling need none; `CALIBRATE` (the temperature offset) needs
//! `cap::SETTINGS_WRITE`, because it persists as a setting.
use super::{id, payload};
use crate::msg::Kind;
use crate::wire::{wire_enum, Reader, WireEnum, WireError, WireResult, Writer};

pub const VERSION: u8 = 1;
pub const VERSION_MIN: u8 = 1;

/// Environment samples one `HISTORY` reply carries.
pub const HISTORY_MAX: usize = 6;
/// Motion events one `MOTION_POLL` reply carries.
pub const EVENTS_MAX: usize = 8;
/// The calibration offset the service accepts (milli-degrees C): the sensor's own self-heating, not a different range.
pub const OFFSET_MAX_MC: i32 = 10_000;

pub mod op {
    pub const INFO: u16 = 1;
    pub const READ_ENV: u16 = 2;
    pub const READ_MOTION: u16 = 3;
    pub const HISTORY: u16 = 4;
    pub const MOTION_ARM: u16 = 5;
    pub const MOTION_POLL: u16 = 6;
    pub const CALIBRATE: u16 = 7;
    pub const LAST: u16 = 7;
}

/// Valid bits of an environment reading.
pub mod valid {
    pub const TEMP: u32 = 1;
    pub const PRESSURE: u32 = 2;
    pub const HUMIDITY: u32 = 4;
    pub const GAS: u32 = 8;
    pub const ALL: u32 = 15;
}

wire_enum! {
    /// Where a sensor stands.
    pub enum State {
        /// No such chip on this board, or it does not answer.
        Absent = 0,
        /// Switched off by the owner.
        Disabled = 1,
        /// Powering up or waiting for its first sample.
        Starting = 2,
        Ready = 3,
        /// It answered before and no longer does (or answers nonsense).
        Fault = 4,
    }
}

wire_enum! {
    /// The direction of the gas resistance over the history window (a trend, not air quality).
    pub enum GasTrend {
        Unknown = 0,
        Falling = 1,
        Steady = 2,
        Rising = 3,
    }
}

wire_enum! {
    pub enum EventKind {
        /// Acceleration above the threshold; `arg` is 0.
        AnyMotion = 1,
        /// Still for the configured time; `arg` is 0.
        NoMotion = 2,
        /// A tap; `arg` is 1 (single) or 2 (double).
        Tap = 3,
        /// Steps counted since the engine was armed (`arg`, wrapping at 65535).
        Steps = 4,
    }
}

/// What the service says about one sensor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SensorInfo {
    pub state: State,
    /// The time between samples, as a rule; a faster reader sees the same sample.
    pub min_interval_ms: u16,
    /// The errno magnitude of a `Fault`, else 0.
    pub error: u16,
}

/// One environment sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnvReading {
    /// Counts samples since boot; a repeated `seq` is a repeated sample.
    pub seq: u32,
    /// `TIME_MONO` of the start of the measurement.
    pub mono_us: u64,
    /// `valid::*` bits; a field whose bit is clear is zero.
    pub valid: u32,
    /// Milli-degrees C, offset applied.
    pub temp_mc: i32,
    pub pressure_pa: u32,
    /// Relative humidity in tenths of a percent (0..=1000), at the sensor's own temperature (without the offset).
    pub humidity_pm: u16,
    /// Raw gas resistance in ohms.
    pub gas_ohm: u32,
    /// `Unknown` unless the gas value is valid.
    pub gas_trend: GasTrend,
}

impl EnvReading {
    pub fn has(&self, bit: u32) -> bool {
        self.valid & bit != 0
    }
    /// The temperature when it is valid.
    pub fn temp_mc_valid(&self) -> Option<i32> {
        self.has(valid::TEMP).then_some(self.temp_mc)
    }
    pub fn pressure_pa_valid(&self) -> Option<u32> {
        self.has(valid::PRESSURE).then_some(self.pressure_pa)
    }
    pub fn humidity_pm_valid(&self) -> Option<u16> {
        self.has(valid::HUMIDITY).then_some(self.humidity_pm)
    }
    pub fn gas_ohm_valid(&self) -> Option<u32> {
        self.has(valid::GAS).then_some(self.gas_ohm)
    }

    fn put(&self, w: &mut Writer) -> WireResult<()> {
        w.u32(self.seq)?;
        w.u64(self.mono_us)?;
        w.flags(self.valid, valid::ALL)?;
        w.i32(self.temp_mc)?;
        w.u32(self.pressure_pa)?;
        w.u16(self.humidity_pm)?;
        w.u32(self.gas_ohm)?;
        self.gas_trend.put(w)
    }

    fn get(r: &mut Reader) -> WireResult<Self> {
        let seq = r.u32()?;
        let mono_us = r.u64()?;
        let v = r.flags(valid::ALL)?;
        let temp_mc = r.i32()?;
        let pressure_pa = r.u32()?;
        let humidity_pm = r.u16()?;
        let gas_ohm = r.u32()?;
        let gas_trend = GasTrend::get(r)?;
        // one encoding per value: what is not valid is zero, a trend needs a gas value, humidity is a percentage
        let ok = (v & valid::TEMP != 0 || temp_mc == 0)
            && (v & valid::PRESSURE != 0 || pressure_pa == 0)
            && (v & valid::HUMIDITY != 0 || humidity_pm == 0)
            && (v & valid::GAS != 0 || (gas_ohm == 0 && gas_trend == GasTrend::Unknown))
            && humidity_pm <= 1000;
        if !ok {
            return Err(WireError::BadValue);
        }
        Ok(EnvReading { seq, mono_us, valid: v, temp_mc, pressure_pa, humidity_pm, gas_ohm, gas_trend })
    }
}

/// One motion sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionReading {
    pub seq: u32,
    pub mono_us: u64,
    /// Milli-g per axis.
    pub accel_mg: [i16; 3],
    /// Tenths of a degree per second per axis.
    pub gyro_dps10: [i16; 3],
}

impl MotionReading {
    fn put(&self, w: &mut Writer) -> WireResult<()> {
        w.u32(self.seq)?;
        w.u64(self.mono_us)?;
        for v in self.accel_mg.iter().chain(&self.gyro_dps10) {
            w.u16(*v as u16)?;
        }
        Ok(())
    }

    fn get(r: &mut Reader) -> WireResult<Self> {
        let seq = r.u32()?;
        let mono_us = r.u64()?;
        let mut a = [0i16; 3];
        let mut g = [0i16; 3];
        for v in a.iter_mut().chain(g.iter_mut()) {
            *v = r.u16()? as i16;
        }
        Ok(MotionReading { seq, mono_us, accel_mg: a, gyro_dps10: g })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub seq: u32,
    pub mono_us: u64,
    pub kind: EventKind,
    pub arg: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Info,
    ReadEnv,
    ReadMotion,
    /// Environment samples with `seq` above `after`, oldest first, at most `HISTORY_MAX`. The service keeps one of every so
    /// many (`kcore::sensorsvc`: one every 5 minutes, three hours of them), so their `seq` have gaps.
    History {
        after: u32,
    },
    MotionArm {
        on: bool,
    },
    /// Motion events with `seq` above `after`, oldest first, at most `EVENTS_MAX`.
    MotionPoll {
        after: u32,
    },
    /// Sets the temperature offset (milli-degrees C, within `OFFSET_MAX_MC`).
    Calibrate {
        offset_mc: i32,
    },
}

impl Request {
    fn op_of(&self) -> u16 {
        match self {
            Request::Info => op::INFO,
            Request::ReadEnv => op::READ_ENV,
            Request::ReadMotion => op::READ_MOTION,
            Request::History { .. } => op::HISTORY,
            Request::MotionArm { .. } => op::MOTION_ARM,
            Request::MotionPoll { .. } => op::MOTION_POLL,
            Request::Calibrate { .. } => op::CALIBRATE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Request::Info | Request::ReadEnv | Request::ReadMotion => Ok(()),
            Request::History { after } | Request::MotionPoll { after } => w.u32(after),
            Request::MotionArm { on } => w.bool(on),
            Request::Calibrate { offset_mc } => w.i32(offset_ok(offset_mc)?),
        }
    }
    fn get_body(o: u16, r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(match o {
            op::INFO => Request::Info,
            op::READ_ENV => Request::ReadEnv,
            op::READ_MOTION => Request::ReadMotion,
            op::HISTORY => Request::History { after: r.u32()? },
            op::MOTION_ARM => Request::MotionArm { on: r.bool()? },
            op::MOTION_POLL => Request::MotionPoll { after: r.u32()? },
            op::CALIBRATE => Request::Calibrate { offset_mc: offset_ok(r.i32()?)? },
            _ => return Err(WireError::UnknownOp),
        })
    }
}

fn offset_ok(v: i32) -> WireResult<i32> {
    if (-OFFSET_MAX_MC..=OFFSET_MAX_MC).contains(&v) {
        Ok(v)
    } else {
        Err(WireError::BadValue)
    }
}
payload!(Request, id::SENSOR, VERSION_MIN, VERSION, Kind::Request);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Info {
        env: SensorInfo,
        motion: SensorInfo,
        /// Whether the motion event engine is on.
        armed: bool,
        /// The temperature offset in force.
        offset_mc: i32,
    },
    Env(EnvReading),
    Motion(MotionReading),
    History {
        n: u8,
        samples: [Option<EnvReading>; HISTORY_MAX],
    },
    Armed,
    Events {
        /// Events dropped before `events[0]` (the queue was full), since the caller's `after`.
        lost: u32,
        n: u8,
        events: [Option<Event>; EVENTS_MAX],
    },
    Calibrated,
}

fn put_info(w: &mut Writer, i: &SensorInfo) -> WireResult<()> {
    i.state.put(w)?;
    w.u16(i.min_interval_ms)?;
    w.u16(i.error)
}

fn get_info(r: &mut Reader) -> WireResult<SensorInfo> {
    let state = State::get(r)?;
    let min_interval_ms = r.u16()?;
    let error = r.u16()?;
    if (error != 0) != (state == State::Fault) {
        return Err(WireError::BadValue);
    }
    Ok(SensorInfo { state, min_interval_ms, error })
}

impl Reply {
    fn op_of(&self) -> u16 {
        match self {
            Reply::Info { .. } => op::INFO,
            Reply::Env(_) => op::READ_ENV,
            Reply::Motion(_) => op::READ_MOTION,
            Reply::History { .. } => op::HISTORY,
            Reply::Armed => op::MOTION_ARM,
            Reply::Events { .. } => op::MOTION_POLL,
            Reply::Calibrated => op::CALIBRATE,
        }
    }
    fn put_body(&self, w: &mut Writer) -> WireResult<()> {
        match *self {
            Reply::Info { ref env, ref motion, armed, offset_mc } => {
                put_info(w, env)?;
                put_info(w, motion)?;
                w.bool(armed)?;
                w.i32(offset_ok(offset_mc)?)
            }
            Reply::Env(ref e) => e.put(w),
            Reply::Motion(ref m) => m.put(w),
            Reply::History { n, ref samples } => {
                packed_ok(n, samples)?;
                w.u8(n)?;
                samples.iter().flatten().try_for_each(|s| s.put(w))
            }
            Reply::Armed | Reply::Calibrated => Ok(()),
            Reply::Events { lost, n, ref events } => {
                packed_ok(n, events)?;
                w.u32(lost)?;
                w.u8(n)?;
                events.iter().flatten().try_for_each(|e| {
                    w.u32(e.seq)?;
                    w.u64(e.mono_us)?;
                    e.kind.put(w)?;
                    w.u16(e.arg)
                })
            }
        }
    }
}

/// A list is its first `n` slots, with no holes (one encoding per value).
fn packed_ok<T>(n: u8, l: &[Option<T>]) -> WireResult<()> {
    let n = usize::from(n);
    if n <= l.len() && l.iter().take(n).all(Option::is_some) && l.iter().skip(n).all(Option::is_none) {
        Ok(())
    } else {
        Err(WireError::BadValue)
    }
}

impl Reply {
    fn get_body(o: u16, r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(match o {
            op::INFO => Reply::Info {
                env: get_info(r)?,
                motion: get_info(r)?,
                armed: r.bool()?,
                offset_mc: offset_ok(r.i32()?)?,
            },
            op::READ_ENV => Reply::Env(EnvReading::get(r)?),
            op::READ_MOTION => Reply::Motion(MotionReading::get(r)?),
            op::HISTORY => {
                let n = r.u8()?;
                if usize::from(n) > HISTORY_MAX {
                    return Err(WireError::BadValue);
                }
                let mut samples = [None; HISTORY_MAX];
                let mut last = None;
                for s in samples.iter_mut().take(usize::from(n)) {
                    let e = EnvReading::get(r)?;
                    // oldest first, strictly increasing
                    if last.is_some_and(|l| e.seq <= l) {
                        return Err(WireError::BadValue);
                    }
                    last = Some(e.seq);
                    *s = Some(e);
                }
                Reply::History { n, samples }
            }
            op::MOTION_ARM => Reply::Armed,
            op::MOTION_POLL => {
                let lost = r.u32()?;
                let n = r.u8()?;
                if usize::from(n) > EVENTS_MAX {
                    return Err(WireError::BadValue);
                }
                let mut events = [None; EVENTS_MAX];
                let mut last = None;
                for s in events.iter_mut().take(usize::from(n)) {
                    let e = Event { seq: r.u32()?, mono_us: r.u64()?, kind: EventKind::get(r)?, arg: r.u16()? };
                    if last.is_some_and(|l| e.seq <= l) {
                        return Err(WireError::BadValue);
                    }
                    last = Some(e.seq);
                    *s = Some(e);
                }
                Reply::Events { lost, n, events }
            }
            op::CALIBRATE => Reply::Calibrated,
            _ => return Err(WireError::UnknownOp),
        })
    }
}
payload!(Reply, id::SENSOR, VERSION_MIN, VERSION, Kind::Reply);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::check_payload;

    fn env(seq: u32) -> EnvReading {
        EnvReading {
            seq,
            mono_us: 1_000_000 * u64::from(seq),
            valid: valid::ALL,
            temp_mc: 23_450,
            pressure_pa: 101_325,
            humidity_pm: 455,
            gas_ohm: 120_000,
            gas_trend: GasTrend::Falling,
        }
    }

    const RDY: SensorInfo = SensorInfo { state: State::Ready, min_interval_ms: 1000, error: 0 };

    #[test]
    fn fuzz_requests() {
        let ops = check_payload!(
            Request,
            &[
                Request::Info,
                Request::ReadEnv,
                Request::ReadMotion,
                Request::History { after: 0 },
                Request::History { after: u32::MAX },
                Request::MotionArm { on: true },
                Request::MotionArm { on: false },
                Request::MotionPoll { after: 7 },
                Request::Calibrate { offset_mc: -1500 },
                Request::Calibrate { offset_mc: OFFSET_MAX_MC },
            ]
        );
        assert!((op::INFO..=op::LAST).all(|o| ops[o as usize]), "every op has a sample");
    }

    #[test]
    fn fuzz_replies() {
        let mut hist = [None; HISTORY_MAX];
        for (i, h) in hist.iter_mut().enumerate() {
            *h = Some(env(10 + i as u32));
        }
        let mut few = [None; HISTORY_MAX];
        few[0] = Some(env(3));
        let mut ev = [None; EVENTS_MAX];
        ev[0] = Some(Event { seq: 5, mono_us: 9, kind: EventKind::Tap, arg: 2 });
        ev[1] = Some(Event { seq: 6, mono_us: 10, kind: EventKind::Steps, arg: 4000 });
        let partial = EnvReading {
            valid: valid::TEMP | valid::HUMIDITY,
            pressure_pa: 0,
            gas_ohm: 0,
            gas_trend: GasTrend::Unknown,
            ..env(1)
        };
        let ops = check_payload!(
            Reply,
            &[
                Reply::Info {
                    env: RDY,
                    motion: SensorInfo { state: State::Fault, min_interval_ms: 20, error: 5 },
                    armed: true,
                    offset_mc: -800
                },
                Reply::Info {
                    env: SensorInfo { state: State::Absent, min_interval_ms: 0, error: 0 },
                    motion: RDY,
                    armed: false,
                    offset_mc: 0
                },
                Reply::Env(env(1)),
                Reply::Env(partial),
                Reply::Motion(MotionReading {
                    seq: 9,
                    mono_us: 5,
                    accel_mg: [10, -20, 1000],
                    gyro_dps10: [-1, 0, 32767]
                }),
                Reply::History { n: 0, samples: [None; HISTORY_MAX] },
                Reply::History { n: 1, samples: few },
                Reply::History { n: HISTORY_MAX as u8, samples: hist },
                Reply::Armed,
                Reply::Events { lost: 0, n: 0, events: [None; EVENTS_MAX] },
                Reply::Events { lost: 3, n: 2, events: ev },
                Reply::Calibrated,
            ]
        );
        assert!((op::INFO..=op::LAST).all(|o| ops[o as usize]), "every op has a sample");
    }

    #[test]
    fn a_field_that_is_not_valid_is_zero_or_the_reading_is_refused() {
        let mut buf = [0u8; 64];
        let bad = [
            EnvReading { valid: valid::TEMP, pressure_pa: 5, ..env(1) },
            EnvReading { valid: valid::ALL & !valid::GAS, ..env(1) },
            EnvReading { humidity_pm: 1001, ..env(1) },
            EnvReading {
                valid: 0,
                temp_mc: 1,
                pressure_pa: 0,
                humidity_pm: 0,
                gas_ohm: 0,
                gas_trend: GasTrend::Unknown,
                ..env(1)
            },
        ];
        for e in bad {
            let n = {
                let mut w = Writer::new(&mut buf);
                e.put(&mut w).unwrap();
                w.len()
            };
            assert_eq!(EnvReading::get(&mut Reader::new(&buf[..n])), Err(WireError::BadValue), "{e:?}");
        }
    }

    #[test]
    fn lists_are_packed_increasing_and_bounded() {
        let mut holey = [None; HISTORY_MAX];
        holey[1] = Some(env(2));
        let mut buf = [0u8; 256];
        assert_eq!(
            Reply::History { n: 1, samples: holey }.put_body(&mut Writer::new(&mut buf)),
            Err(WireError::BadValue)
        );
        // a decoded history whose seq does not increase is refused
        let mut b = [0u8; 256];
        let n = {
            let mut w = Writer::new(&mut b);
            w.u8(2).unwrap();
            env(5).put(&mut w).unwrap();
            env(5).put(&mut w).unwrap();
            w.len()
        };
        assert_eq!(Reply::get_body(op::HISTORY, &mut Reader::new(&b[..n])), Err(WireError::BadValue));
    }

    #[test]
    fn the_offset_is_bounded_on_both_sides_and_a_fault_has_its_error() {
        let mut buf = [0u8; 16];
        for v in [OFFSET_MAX_MC + 1, -OFFSET_MAX_MC - 1, i32::MIN] {
            assert_eq!(
                Request::Calibrate { offset_mc: v }.put_body(&mut Writer::new(&mut buf)),
                Err(WireError::BadValue)
            );
        }
        // Fault without an error, and an error without a Fault, are refused
        for (state, error) in [(State::Fault, 0u16), (State::Ready, 5)] {
            let mut w = Writer::new(&mut buf);
            w.u8(state as u8).unwrap();
            w.u16(1000).unwrap();
            w.u16(error).unwrap();
            let n = w.len();
            assert_eq!(get_info(&mut Reader::new(&buf[..n])), Err(WireError::BadValue));
        }
    }

    #[test]
    fn the_capabilities_a_sensor_op_needs() {
        use crate::manifest::{cap, op_needs};
        for o in [op::INFO, op::READ_ENV, op::READ_MOTION, op::HISTORY, op::MOTION_ARM, op::MOTION_POLL] {
            assert_eq!(op_needs(id::SENSOR, o), 0, "op {o}");
        }
        assert_eq!(op_needs(id::SENSOR, op::CALIBRATE), cap::SETTINGS_WRITE);
    }
}
