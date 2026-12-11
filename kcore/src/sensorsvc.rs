//! The sensor service's logic (#771, `svc::sensor`): what the kernel keeps between the bus and the apps. Pure state; the
//! kernel's sensor task feeds it samples (`push_env`, `push_motion`, `push_event`, `set_state`) and the router calls
//! `handle` for each request. It never touches a bus, so an app can never reach one through it (#629).
//!
//! - **Rate limited by construction:** a sample closer than the sensor's minimum interval to the last one is refused
//!   (`push_*` returns false), and a read returns the latest sample, so a fast caller sees the same `seq` again.
//! - **Explicit states:** a read of an absent, disabled, starting or faulted sensor is an errno, never an old value
//!   (a sample taken before a fault is dropped from reads when the sensor leaves `Ready`).
//! - **History:** the last `HIST` environment samples (raw temperature; the offset is applied when served, so changing it
//!   corrects the whole window) and the gas *trend* over the newest samples: a direction, not an air-quality claim.
//! - **Motion events** are queued only while some connection has armed them; the queue is bounded and the loss is reported.
use lichen_abi::err;
use lichen_abi::manifest::permits;
use lichen_abi::svc::sensor::{
    op, valid, EnvReading, Event, EventKind, GasTrend, MotionReading, Reply, Request, SensorInfo, State, EVENTS_MAX,
    HISTORY_MAX, OFFSET_MAX_MC,
};

/// Environment samples kept.
pub const HIST: usize = 32;
/// Motion events kept.
pub const EVENTQ: usize = 16;
/// Connections that may arm the motion engine at once.
pub const ARMERS: usize = 8;
pub const ENV_MIN_MS: u16 = 1000;
pub const MOTION_MIN_MS: u16 = 20;
/// Gas samples the trend looks at (the older half against the newer half).
const TREND_N: usize = 8;
/// Relative change that counts as a trend (percent).
const TREND_PCT: u64 = 5;

/// What the bus task read from the BME690; `None` for what it could not (or did not) measure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RawEnv {
    pub temp_mc: Option<i32>,
    pub pressure_pa: Option<u32>,
    pub humidity_pm: Option<u16>,
    pub gas_ohm: Option<u32>,
}

#[derive(Clone, Copy)]
struct SensorState {
    state: State,
    error: u16,
}

pub struct SensorSvc {
    env: SensorState,
    motion: SensorState,
    hist: [EnvReading; HIST],
    env_count: usize,
    env_seq: u32,
    last_env_us: Option<u64>,
    motion_last: Option<MotionReading>,
    motion_seq: u32,
    last_motion_us: Option<u64>,
    events: [Event; EVENTQ],
    ev_count: usize,
    ev_head: usize,
    ev_seq: u32,
    armers: [Option<u32>; ARMERS],
    offset_mc: i32,
}

const BLANK_ENV: EnvReading = EnvReading {
    seq: 0,
    mono_us: 0,
    valid: 0,
    temp_mc: 0,
    pressure_pa: 0,
    humidity_pm: 0,
    gas_ohm: 0,
    gas_trend: GasTrend::Unknown,
};
const BLANK_EVENT: Event = Event { seq: 0, mono_us: 0, kind: EventKind::AnyMotion, arg: 0 };
const ABSENT: SensorState = SensorState { state: State::Absent, error: 0 };

impl Default for SensorSvc {
    fn default() -> Self {
        SensorSvc::new()
    }
}

impl SensorSvc {
    pub const fn new() -> Self {
        SensorSvc {
            env: ABSENT,
            motion: ABSENT,
            hist: [BLANK_ENV; HIST],
            env_count: 0,
            env_seq: 0,
            last_env_us: None,
            motion_last: None,
            motion_seq: 0,
            last_motion_us: None,
            events: [BLANK_EVENT; EVENTQ],
            ev_count: 0,
            ev_head: 0,
            ev_seq: 0,
            armers: [None; ARMERS],
            offset_mc: 0,
        }
    }

    /// The bus task's verdict on a sensor. Leaving `Ready` drops what that sensor last read, so a stale value is never
    /// served after a fault; `error` is the errno magnitude of a `Fault`.
    pub fn set_state(&mut self, motion: bool, state: State, error: u16) {
        let error = if state == State::Fault { error.max(1) } else { 0 };
        if motion {
            self.motion = SensorState { state, error };
            if state != State::Ready {
                self.motion_last = None;
            }
        } else {
            self.env = SensorState { state, error };
            if state != State::Ready {
                self.env_count = 0;
                self.last_env_us = None;
            }
        }
    }

    /// The saved temperature offset, at boot.
    pub fn restore_offset(&mut self, offset_mc: i32) {
        self.offset_mc = offset_mc.clamp(-OFFSET_MAX_MC, OFFSET_MAX_MC);
    }

    pub fn offset_mc(&self) -> i32 {
        self.offset_mc
    }

    /// Whether the motion engine should run: some connection armed it.
    pub fn armed(&self) -> bool {
        self.armers.iter().any(Option::is_some)
    }

    /// A connection ended: its arming ends with it.
    pub fn release(&mut self, pid: u32) {
        for a in self.armers.iter_mut().filter(|a| **a == Some(pid)) {
            *a = None;
        }
    }

    /// A BME690 sample at `now_us`. Refused (false) while the sensor is not ready or when it comes sooner than the
    /// minimum interval after the last.
    pub fn push_env(&mut self, now_us: u64, raw: RawEnv) -> bool {
        if self.env.state != State::Ready || too_soon(self.last_env_us, now_us, ENV_MIN_MS) {
            return false;
        }
        self.last_env_us = Some(now_us);
        self.env_seq = self.env_seq.wrapping_add(1);
        let mut v = 0;
        let mut r = EnvReading { seq: self.env_seq, mono_us: now_us, ..BLANK_ENV };
        if let Some(t) = raw.temp_mc {
            v |= valid::TEMP;
            r.temp_mc = t;
        }
        if let Some(p) = raw.pressure_pa {
            v |= valid::PRESSURE;
            r.pressure_pa = p;
        }
        if let Some(h) = raw.humidity_pm.filter(|h| *h <= 1000) {
            v |= valid::HUMIDITY;
            r.humidity_pm = h;
        }
        if let Some(g) = raw.gas_ohm {
            v |= valid::GAS;
            r.gas_ohm = g;
        }
        r.valid = v;
        if self.env_count == HIST {
            self.hist.copy_within(1.., 0);
            self.hist[HIST - 1] = r;
        } else {
            self.hist[self.env_count] = r;
            self.env_count += 1;
        }
        let newest = self.env_count - 1;
        self.hist[newest].gas_trend = self.trend();
        true
    }

    /// The window's `TREND_N` newest samples that have gas, as a trend.
    fn trend(&self) -> GasTrend {
        let mut g = [0u64; TREND_N];
        let mut n = 0;
        for r in self.hist[..self.env_count].iter().rev() {
            if r.valid & valid::GAS != 0 {
                g[n] = u64::from(r.gas_ohm);
                n += 1;
                if n == TREND_N {
                    break;
                }
            }
        }
        if n < TREND_N {
            return GasTrend::Unknown;
        }
        // g[0..4] are the newest four, g[4..8] the older four
        let new: u64 = g[..TREND_N / 2].iter().sum();
        let old: u64 = g[TREND_N / 2..].iter().sum();
        if new * 100 > old * (100 + TREND_PCT) {
            GasTrend::Rising
        } else if new * 100 < old * (100 - TREND_PCT) {
            GasTrend::Falling
        } else {
            GasTrend::Steady
        }
    }

    pub fn push_motion(&mut self, now_us: u64, accel_mg: [i16; 3], gyro_dps10: [i16; 3]) -> bool {
        if self.motion.state != State::Ready || too_soon(self.last_motion_us, now_us, MOTION_MIN_MS) {
            return false;
        }
        self.last_motion_us = Some(now_us);
        self.motion_seq = self.motion_seq.wrapping_add(1);
        self.motion_last = Some(MotionReading { seq: self.motion_seq, mono_us: now_us, accel_mg, gyro_dps10 });
        true
    }

    /// A motion event from the engine: kept only while armed, and the oldest goes when the queue is full.
    pub fn push_event(&mut self, now_us: u64, kind: EventKind, arg: u16) -> bool {
        if !self.armed() || self.motion.state != State::Ready {
            return false;
        }
        self.ev_seq = self.ev_seq.wrapping_add(1);
        let e = Event { seq: self.ev_seq, mono_us: now_us, kind, arg };
        if self.ev_count == EVENTQ {
            self.ev_head = (self.ev_head + 1) % EVENTQ;
            self.ev_count -= 1;
        }
        self.events[(self.ev_head + self.ev_count) % EVENTQ] = e;
        self.ev_count += 1;
        true
    }

    fn info(&self, s: &SensorState, min_ms: u16) -> SensorInfo {
        SensorInfo { state: s.state, min_interval_ms: min_ms, error: s.error }
    }

    fn ready(s: &SensorState) -> Result<(), isize> {
        match s.state {
            State::Ready => Ok(()),
            State::Absent => Err(err::ENODEV),
            State::Disabled => Err(err::EACCES),
            State::Starting => Err(err::EAGAIN),
            State::Fault => Err(err::EIO),
        }
    }

    fn served(&self, r: &EnvReading) -> EnvReading {
        let mut r = *r;
        if r.valid & valid::TEMP != 0 {
            r.temp_mc = r.temp_mc.saturating_add(self.offset_mc);
        }
        r
    }

    /// One request from connection `pid` with the kernel-attested `out_caps`. `Err` is the errno of the reply.
    pub fn handle(&mut self, pid: u32, out_caps: u32, req: &Request) -> Result<Reply, isize> {
        let o = match req {
            Request::Info => op::INFO,
            Request::ReadEnv => op::READ_ENV,
            Request::ReadMotion => op::READ_MOTION,
            Request::History { .. } => op::HISTORY,
            Request::MotionArm { .. } => op::MOTION_ARM,
            Request::MotionPoll { .. } => op::MOTION_POLL,
            Request::Calibrate { .. } => op::CALIBRATE,
        };
        permits(out_caps, lichen_abi::svc::id::SENSOR, o, None)?;
        match *req {
            Request::Info => Ok(Reply::Info {
                env: self.info(&self.env, ENV_MIN_MS),
                motion: self.info(&self.motion, MOTION_MIN_MS),
                armed: self.armed(),
                offset_mc: self.offset_mc,
            }),
            Request::ReadEnv => {
                Self::ready(&self.env)?;
                let last = self.env_count.checked_sub(1).ok_or(err::EAGAIN)?;
                Ok(Reply::Env(self.served(&self.hist[last])))
            }
            Request::ReadMotion => {
                Self::ready(&self.motion)?;
                self.motion_last.map(Reply::Motion).ok_or(err::EAGAIN)
            }
            Request::History { after } => {
                Self::ready(&self.env)?;
                Ok(self.history(after))
            }
            Request::MotionArm { on } => self.arm(pid, on),
            Request::MotionPoll { after } => {
                Self::ready(&self.motion)?;
                Ok(self.poll(after))
            }
            Request::Calibrate { offset_mc } => {
                self.offset_mc = offset_mc.clamp(-OFFSET_MAX_MC, OFFSET_MAX_MC);
                Ok(Reply::Calibrated)
            }
        }
    }

    fn history(&self, after: u32) -> Reply {
        let mut samples = [None; HISTORY_MAX];
        let mut n = 0;
        for r in self.hist[..self.env_count].iter().filter(|r| r.seq.wrapping_sub(after).wrapping_sub(1) < u32::MAX / 2)
        {
            if n == HISTORY_MAX {
                break;
            }
            samples[n] = Some(self.served(r));
            n += 1;
        }
        Reply::History { n: n as u8, samples }
    }

    fn arm(&mut self, pid: u32, on: bool) -> Result<Reply, isize> {
        if !on {
            self.release(pid);
            return Ok(Reply::Armed);
        }
        Self::ready(&self.motion)?;
        if !self.armers.contains(&Some(pid)) {
            let slot = self.armers.iter_mut().find(|a| a.is_none()).ok_or(err::ENOMEM)?;
            *slot = Some(pid);
        }
        Ok(Reply::Armed)
    }

    fn poll(&self, after: u32) -> Reply {
        let mut events = [None; EVENTS_MAX];
        let mut n = 0;
        let mut lost = 0;
        for i in 0..self.ev_count {
            let e = self.events[(self.ev_head + i) % EVENTQ];
            if e.seq.wrapping_sub(after).wrapping_sub(1) >= u32::MAX / 2 {
                continue; // at or before `after`
            }
            if n == 0 {
                lost = e.seq.wrapping_sub(after).wrapping_sub(1);
            }
            if n < EVENTS_MAX {
                events[n] = Some(e);
                n += 1;
            }
        }
        Reply::Events { lost, n: n as u8, events }
    }
}

fn too_soon(last: Option<u64>, now_us: u64, min_ms: u16) -> bool {
    last.is_some_and(|l| now_us.saturating_sub(l) < u64::from(min_ms) * 1000)
}

#[cfg(test)]
mod tests;
