//! The sensor service (sensor, service 15, #771): typed environment and motion readings. The kernel owns the bus; an app
//! gets values it can use, with a timestamp and validity, and an errno that says why there is none (`NODEV` no such chip,
//! `ACCES` switched off, `AGAIN` no sample yet, `IO` the chip failed). Readings are rate limited by the service: asking
//! faster returns the same `seq`.
//!
//! The gas value has a trend (`GasTrend`), never an air-quality figure. Motion events are opt-in: `arm_motion(true)` turns
//! the event engine on for the system while any app wants it, and the arming ends with this connection. Nothing waits or
//! subscribes: poll at the sensor's own rate (`Info::min_interval_ms`).
//!
//! `Env::celsius` and friends are the only floating-point-free conveniences: values stay integers in the units of the wire.
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::id;
use crate::abi::svc::sensor::{Reply, Request, EVENTS_MAX, HISTORY_MAX};
use crate::client::Client;
use crate::os::{Error, Os, Result, Sys};

pub use crate::abi::svc::sensor::{
    valid, EnvReading, Event, EventKind, GasTrend, MotionReading, SensorInfo, State, OFFSET_MAX_MC,
};

/// What both sensors say about themselves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub env: SensorInfo,
    pub motion: SensorInfo,
    pub armed: bool,
    pub offset_mc: i32,
}

/// Motion events since a sequence number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Events {
    /// Events that were dropped before the first one here (the queue was full).
    pub lost: u32,
    list: [Option<Event>; EVENTS_MAX],
}

impl Events {
    pub fn iter(&self) -> impl Iterator<Item = Event> + '_ {
        self.list.iter().flatten().copied()
    }
    /// The sequence number to pass next time (the last event's, or `after` when there were none).
    pub fn last_seq(&self, after: u32) -> u32 {
        self.iter().last().map_or(after, |e| e.seq)
    }
}

/// Environment samples after a sequence number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct History {
    list: [Option<EnvReading>; HISTORY_MAX],
}

impl History {
    pub fn iter(&self) -> impl Iterator<Item = EnvReading> + '_ {
        self.list.iter().flatten().copied()
    }
}

#[derive(Debug)]
pub struct Sensors<O: Os = Sys> {
    c: Client<O>,
}

impl<O: Os> Sensors<O> {
    pub fn connect(os: O) -> Result<Self> {
        Ok(Sensors { c: Client::connect(os, id::SENSOR, None)? })
    }

    fn call(&mut self, req: &Request) -> Result<Reply> {
        self.c.call_plain::<_, Reply>(req, &mut [0; MSG_MAX])
    }

    pub fn info(&mut self) -> Result<Info> {
        match self.call(&Request::Info)? {
            Reply::Info { env, motion, armed, offset_mc } => Ok(Info { env, motion, armed, offset_mc }),
            _ => Err(Error::PROTO),
        }
    }

    /// The latest environment sample.
    pub fn read_env(&mut self) -> Result<EnvReading> {
        match self.call(&Request::ReadEnv)? {
            Reply::Env(e) => Ok(e),
            _ => Err(Error::PROTO),
        }
    }

    /// The latest acceleration and rotation sample (no arming needed).
    pub fn read_motion(&mut self) -> Result<MotionReading> {
        match self.call(&Request::ReadMotion)? {
            Reply::Motion(m) => Ok(m),
            _ => Err(Error::PROTO),
        }
    }

    /// The history's samples with `seq` above `after`, oldest first (at most `HISTORY_MAX`; call again from the last): one
    /// every 5 minutes for three hours, so their `seq` have gaps. The latest sample is `read_env`'s.
    pub fn history(&mut self, after: u32) -> Result<History> {
        match self.call(&Request::History { after })? {
            Reply::History { samples, .. } => Ok(History { list: samples }),
            _ => Err(Error::PROTO),
        }
    }

    /// Turns the motion event engine on (or releases this connection's claim on it).
    pub fn arm_motion(&mut self, on: bool) -> Result<()> {
        match self.call(&Request::MotionArm { on })? {
            Reply::Armed => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    /// Motion events after `after`.
    pub fn poll_motion(&mut self, after: u32) -> Result<Events> {
        match self.call(&Request::MotionPoll { after })? {
            Reply::Events { lost, events, .. } => Ok(Events { lost, list: events }),
            _ => Err(Error::PROTO),
        }
    }

    /// Sets the temperature offset; needs `SETTINGS_WRITE` (EPERM otherwise).
    pub fn calibrate(&mut self, offset_mc: i32) -> Result<()> {
        match self.call(&Request::Calibrate { offset_mc })? {
            Reply::Calibrated => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;
    use core::cell::RefCell;
    use std::rc::Rc;
    use std::vec::Vec;

    fn env(seq: u32) -> EnvReading {
        EnvReading {
            seq,
            mono_us: 5,
            valid: valid::TEMP | valid::GAS,
            temp_mc: 21_500,
            pressure_pa: 0,
            humidity_pm: 0,
            gas_ohm: 90_000,
            gas_trend: GasTrend::Rising,
        }
    }

    #[test]
    fn readings_come_typed_and_validity_is_explicit() {
        let os = MockOs::new();
        os.serve(id::SENSOR, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::ReadEnv => reply(&h, &Reply::Env(env(3)), None),
                Request::ReadMotion => error(&h, crate::abi::err::EAGAIN),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut s = Sensors::connect(&os).unwrap();
        let e = s.read_env().unwrap();
        assert_eq!((e.temp_mc_valid(), e.gas_ohm_valid(), e.humidity_pm_valid()), (Some(21_500), Some(90_000), None));
        assert_eq!(e.gas_trend, GasTrend::Rising);
        assert_eq!(s.read_motion(), Err(Error::AGAIN));
    }

    #[test]
    fn history_and_motion_events_page_by_sequence() {
        let os = MockOs::new();
        let asked: Rc<RefCell<Vec<u32>>> = Rc::default();
        let a2 = asked.clone();
        os.serve(id::SENSOR, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::History { after } => {
                    a2.borrow_mut().push(after);
                    let mut samples = [None; HISTORY_MAX];
                    samples[0] = Some(env(after + 1));
                    samples[1] = Some(env(after + 2));
                    reply(&h, &Reply::History { n: 2, samples }, None)
                }
                Request::MotionPoll { after } => {
                    let mut events = [None; EVENTS_MAX];
                    events[0] = Some(Event { seq: after + 4, mono_us: 1, kind: EventKind::Tap, arg: 1 });
                    reply(&h, &Reply::Events { lost: 3, n: 1, events }, None)
                }
                Request::MotionArm { .. } => reply(&h, &Reply::Armed, None),
                _ => error(&h, crate::abi::err::ENOSYS),
            }
        });
        let mut s = Sensors::connect(&os).unwrap();
        let h = s.history(10).unwrap();
        assert_eq!(h.iter().map(|e| e.seq).collect::<Vec<_>>(), [11, 12]);
        s.arm_motion(true).unwrap();
        let ev = s.poll_motion(10).unwrap();
        assert_eq!((ev.lost, ev.last_seq(10)), (3, 14));
        assert_eq!(s.poll_motion(10).unwrap().iter().count(), 1);
        assert_eq!(*asked.borrow(), [10]);
    }

    #[test]
    fn refusals_are_the_errnos_the_service_gave() {
        let os = MockOs::new();
        os.serve(id::SENSOR, |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Calibrate { .. } => error(&h, crate::abi::err::EPERM),
                Request::ReadEnv => error(&h, crate::abi::err::ENODEV),
                _ => error(&h, crate::abi::err::EACCES),
            }
        });
        let mut s = Sensors::connect(&os).unwrap();
        assert_eq!(s.calibrate(500), Err(Error::PERM));
        assert_eq!(s.read_env(), Err(Error::NODEV));
        assert_eq!(s.info(), Err(Error::ACCES));
    }

    #[test]
    fn the_manifest_may_name_the_service() {
        assert_eq!(crate::manifest::services(&[id::SENSOR]), 1 << id::SENSOR);
    }
}
