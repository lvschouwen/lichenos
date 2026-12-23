//! The C6's LoRa channel (channel 3, #637): what the device does with the host's TX and AIRTIME_REQ, and what it sends back.
//! Pure state, host-tested; the radio thread (the SX1262 driver) takes accepted frames with [`LoraPath::next_job`] and reports
//! with [`LoraPath::job_done`], [`LoraPath::put_rx`] and [`LoraPath::set_state`].
//!
//! **This is where the policy is enforced**, against a hostile host: a TX is accepted only when the radio is `Ready`, the
//! queue has room, the class and priority are known (the decoder checks), and the airtime meter has the frame's time on air in
//! the window ([`lichen_link::airtime`]: region cap, class 0's share, bulk off by default). Nothing here sends on air; a frame
//! the radio thread never takes is never sent, and a radio that is not `Ready` takes nothing (the default is `Off`).
//!
//! **After a reset** the meter counts the hour as spent and earns it back by the minute ([`Meter::after_reset`]), so a reset,
//! whoever causes it, gains no airtime.
//!
//! **Every accepted frame ends in a report:** TX_DONE when it went on air, else a second TX_ACK with `Off` or `Failed`.
//!
//! **One request per credit.** The host has one credit on this channel: the answer to a TX (TX_ACK) is queued before the
//! credit goes back (when the ack is built), so one slot holds it and no queue can overflow. Frames heard, TX_DONE and the
//! meter's status are separate bounded queues; a heard frame is dropped (counted) when the queue is full.
use crate::fifo::Fifo;
use lichen_link::airtime::{DEFAULT_DUTY_PM, Meter, Policy, REGION_CAP_PM, Refuse, frame_airtime_us};
use lichen_link::lora::{
    BODY_MAX, Bad, Class, Event, FRAME_MAX, L_RADIO, L_TX, ParamsRefusal, RadioMode, RadioParams, RadioState, Request,
    SWEEP_EVERY_MS, SWEEP_STEPS_MAX, SweepEnd, SweepPlan, SweepRefusal, TxRefusal,
};

/// Accepted frames waiting for the radio thread.
pub const JOBS: usize = 2;
/// Heard frames waiting for the host.
pub const HEARD: usize = 2;
/// TX_DONE events waiting (the waiting jobs and the one on air).
const DONES: usize = JOBS + 1;
/// Dropped frames waiting to be reported (the same bound).
const FAILS: usize = JOBS + 1;

/// A frame the radio thread is to send.
#[derive(Clone, Copy)]
pub struct Job {
    pub seq: u16,
    pub class: Class,
    /// What the meter charged: the frame's time on air by the Semtech formula.
    pub cost_us: u32,
    len: u8,
    data: [u8; FRAME_MAX],
}

impl Job {
    pub fn frame(&self) -> &[u8] {
        self.data.get(..usize::from(self.len)).unwrap_or(&[])
    }
}

#[derive(Clone, Copy)]
struct Heard {
    rssi_dbm: i16,
    snr_q4: i8,
    len: u8,
    data: [u8; FRAME_MAX],
}

/// The next body to send, chosen by [`LoraPath::peek`]; [`LoraPath::sent`] consumes it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pick {
    Ack,
    Failed,
    Done,
    Heard,
    Params,
    Sweep,
    Airtime,
}

/// Where a band sweep (#954) stands between the host's request and the radio thread.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SweepSt {
    Idle,
    /// Accepted; the radio thread has not started it.
    Asked,
    Running,
}

struct Sweep {
    st: SweepSt,
    /// The last sweep accepted.
    plan: SweepPlan,
    levels: [u8; SWEEP_STEPS_MAX],
    end: SweepEnd,
    took_ms: u16,
    /// SWEEP_STATUS is owed to the host.
    owed: bool,
    /// When the last one was accepted, on the path's clock; 0 is the device's start, so a reset buys no sweep. A new
    /// session leaves it alone.
    last_ms: u64,
}

pub struct LoraPath {
    /// What the radio thread says of the hardware.
    state: RadioState,
    /// What the host asked for in this session.
    mode: RadioMode,
    /// TX requests refused because the radio was off (the host's mode or the hardware).
    pub refused_off: u32,
    meter: Meter,
    ack: Option<(u16, Result<(), TxRefusal>)>,
    jobs: Fifo<Job, JOBS>,
    inflight: Option<Job>,
    /// The in-flight job belongs to a session that has ended: the radio still finishes it, nobody is told.
    stale: bool,
    done: Fifo<(u16, u32), DONES>,
    failed: Fifo<(u16, TxRefusal), FAILS>,
    heard: Fifo<Heard, HEARD>,
    airtime_owed: bool,
    /// The radio parameters in force (#936): what every later frame is charged at and what the chip is to run. Every session
    /// starts with the default; a host's PARAMS replaces them once the band plan and the allowed sets agree.
    params: RadioParams,
    /// The chip still runs other parameters: the radio thread reconfigures it (`params_change`), and until it has, no frame
    /// is handed out (`next_job`), so a frame is never sent with the parameters it was not charged for.
    params_dirty: bool,
    /// PARAMS_STATUS is owed to the host, and how the last PARAMS ended.
    params_owed: bool,
    params_status: Result<(), ParamsRefusal>,
    sweep: Sweep,
    /// The device's monotonic clock as of the last `tick`: the meter's ledgers are minutes of it.
    now_ms: u64,
    /// The clock at the first `tick`: the meter's zero.
    base_ms: Option<u64>,
    /// Heard frames dropped for want of room, and bodies that did not parse.
    pub dropped: u32,
    pub bad: u32,
}

impl Default for LoraPath {
    fn default() -> Self {
        LoraPath::new()
    }
}

fn refusal(r: Refuse) -> TxRefusal {
    match r {
        Refuse::Policy => TxRefusal::Policy,
        Refuse::Airtime => TxRefusal::Airtime,
    }
}

impl LoraPath {
    pub const fn new() -> LoraPath {
        LoraPath {
            state: RadioState::Off,
            mode: RadioMode::Off,
            refused_off: 0,
            meter: Meter::after_reset(Policy::new(REGION_CAP_PM, DEFAULT_DUTY_PM, 0)),
            ack: None,
            jobs: Fifo::new(),
            inflight: None,
            stale: false,
            done: Fifo::new(),
            failed: Fifo::new(),
            heard: Fifo::new(),
            airtime_owed: false,
            params: RadioParams::DEFAULT,
            params_dirty: false,
            // the session's first body: tells the host that this device knows PARAMS
            params_owed: true,
            params_status: Ok(()),
            sweep: Sweep {
                st: SweepSt::Idle,
                plan: SweepPlan { start_khz: 0, step_khz: 0, count: 0 },
                levels: [0; SWEEP_STEPS_MAX],
                end: SweepEnd::Idle,
                took_ms: 0,
                // as for PARAMS: tells the host that this device knows sweeps
                owed: true,
                last_ms: 0,
            },
            base_ms: None,
            now_ms: 0,
            dropped: 0,
            bad: 0,
        }
    }

    /// The clock, once per pass (`Engine::poll`). The meter counts from the first tick, not from the clock's own zero: a
    /// reset kind that leaves the timer running must not look like an hour already waited out. It never goes backwards.
    pub fn tick(&mut self, now_ms: u64) {
        let base = *self.base_ms.get_or_insert(now_ms);
        self.now_ms = self.now_ms.max(now_ms.saturating_sub(base));
    }

    pub fn state(&self) -> RadioState {
        self.state
    }

    // ---- the host's side ----

    /// One body from the host True: the credit goes back now; false: it goes back
    /// when the TX_ACK is built.
    pub fn from_host(&mut self, body: &[u8]) -> bool {
        match Request::decode(body) {
            Ok(Request::AirtimeReq) => {
                self.airtime_owed = true;
                true
            }
            Ok(Request::Radio { mode }) => {
                self.set_mode(mode);
                true
            }
            Ok(Request::Params(p)) => {
                self.set_params(p);
                true
            }
            Ok(Request::Sweep(p)) => {
                self.ask_sweep(p);
                true
            }
            Ok(Request::Tx { seq, class, frame, .. }) => {
                let status = self.admit(seq, class, frame);
                self.ack = Some((seq, status));
                false
            }
            Err(e) => {
                self.bad = self.bad.saturating_add(1);
                // a RADIO body this end cannot read (a mode a later host appended) means off, never "as before"
                if body.first() == Some(&L_RADIO) {
                    self.set_mode(RadioMode::Off);
                }
                // a TX whose class or priority is outside the set is refused by name; anything else is dropped
                match (e, body) {
                    (Bad::Value, [k, s0, s1, ..]) if *k == L_TX => {
                        self.ack = Some((u16::from_le_bytes([*s0, *s1]), Err(TxRefusal::Policy)));
                        false
                    }
                    _ => true,
                }
            }
        }
    }

    fn admit(&mut self, seq: u16, class: Class, frame: &[u8]) -> Result<(), TxRefusal> {
        if !self.on_air_allowed() {
            self.refused_off = self.refused_off.saturating_add(1);
            return Err(TxRefusal::Off);
        }
        if frame.is_empty() || frame.len() > FRAME_MAX {
            return Err(TxRefusal::TooLong);
        }
        if self.jobs.is_full() {
            return Err(TxRefusal::Busy);
        }
        let cost_us = frame_airtime_us(frame.len(), &self.params.airtime());
        self.meter.try_spend(class, cost_us, self.now_ms).map_err(refusal)?;
        let mut job = Job { seq, class, cost_us, len: frame.len() as u8, data: [0; FRAME_MAX] };
        if let Some(d) = job.data.get_mut(..frame.len()) {
            d.copy_from_slice(frame);
        }
        // room was checked above: a failed push would be a bug, and the charge goes back rather than leak
        if self.jobs.push(job).is_err() {
            self.meter.refund(class, cost_us, self.now_ms);
            return Err(TxRefusal::Busy);
        }
        Ok(())
    }

    /// A host's PARAMS (#936): checked here whatever the host checked. Refused while a frame is queued or on air (its cost
    /// was charged at the old parameters); otherwise taken, and the answer says what is in force either way. The meter is
    /// not touched: a change buys no airtime.
    fn set_params(&mut self, p: RadioParams) {
        self.params_owed = true;
        self.params_status = if !self.jobs.is_empty() || self.inflight.is_some() {
            Err(ParamsRefusal::Busy)
        } else {
            p.check().map(|()| {
                if p != self.params {
                    self.params = p;
                    self.params_dirty = true;
                    // what was heard at the old parameters says nothing now
                    self.heard.clear();
                }
            })
        };
    }

    /// A host's SWEEP (#954): what it may measure, when and how often is decided here, whatever the host checked.
    fn ask_sweep(&mut self, plan: SweepPlan) {
        let idle = self.jobs.is_empty() && self.inflight.is_none() && self.sweep.st == SweepSt::Idle;
        let refused = match self.reported() {
            RadioState::Off => Some(SweepRefusal::Off),
            RadioState::Fault => Some(SweepRefusal::Fault),
            RadioState::Ready if !idle => Some(SweepRefusal::Busy),
            RadioState::Ready => plan.check().err().or((self.sweep_wait_ms() != 0).then_some(SweepRefusal::TooSoon)),
        };
        if let Some(why) = refused {
            // a sweep that runs goes on, and its own answer follows
            self.sweep.end = SweepEnd::Refused(why);
            self.sweep.took_ms = 0;
            self.sweep.owed = true;
            return;
        }
        self.sweep.plan = plan;
        self.sweep.last_ms = self.now_ms;
        self.sweep.st = SweepSt::Asked;
    }

    /// How long until the next sweep may be asked.
    fn sweep_wait_ms(&self) -> u16 {
        let since = self.now_ms.saturating_sub(self.sweep.last_ms);
        SWEEP_EVERY_MS.saturating_sub(u16::try_from(since).unwrap_or(u16::MAX))
    }

    /// The parameters in force.
    pub fn params(&self) -> RadioParams {
        self.params
    }

    /// For the radio thread: the parameters the chip must be set to, when it is not set to them yet.
    pub fn params_change(&self) -> Option<RadioParams> {
        self.params_dirty.then_some(self.params)
    }

    /// The radio thread set the chip to `applied` (a bring-up does as well). The chip is in step only when those are still the
    /// parameters in force: a PARAMS that arrived while the thread was busy with the previous ones (the host's request
    /// runs beside the radio thread) leaves the flag set, and the next pass applies the newer ones.
    pub fn params_applied(&mut self, applied: RadioParams) {
        if applied == self.params {
            self.params_dirty = false;
        }
    }

    /// The host is gone or a new session began: nothing it asked for is still wanted. What was charged and never sent goes back.
    pub fn session_reset(&mut self) {
        self.ack = None;
        self.done.clear();
        self.heard.clear();
        // every session starts with the radio off: the host says again what it wants
        self.mode = RadioMode::Off;
        // the new session has not seen the radio's state: it is owed (a radio that was `Ready` before the link came up)
        self.airtime_owed = true;
        // and every session starts at the default parameters: the host asks again for what it wants (a chip that runs
        // others is brought back by the radio thread before the next frame)
        self.params_owed = true;
        self.params_status = Ok(());
        if self.params != RadioParams::DEFAULT {
            self.params = RadioParams::DEFAULT;
            self.params_dirty = true;
        }
        // a sweep the old session asked for stops (the radio thread sees it); the time of the last one stays
        self.sweep.st = SweepSt::Idle;
        self.sweep.end = SweepEnd::Idle;
        self.sweep.took_ms = 0;
        self.sweep.owed = true;
        // nobody is left to tell
        self.refund_jobs();
        self.failed.clear();
        // the frame on the radio stays in flight (one at a time) but its outcome is the old session's
        self.stale = self.inflight.is_some();
    }

    fn refund_jobs(&mut self) {
        while let Some(j) = self.jobs.pop() {
            self.meter.refund(j.class, j.cost_us, self.now_ms);
        }
    }

    /// Frames accepted and not yet taken by the radio: refunded and reported `why`.
    fn drop_jobs(&mut self, why: TxRefusal) {
        while let Some(j) = self.jobs.pop() {
            self.meter.refund(j.class, j.cost_us, self.now_ms);
            self.report_failed(j.seq, why);
        }
    }

    fn report_failed(&mut self, seq: u16, why: TxRefusal) {
        if self.failed.push((seq, why)).is_err() {
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    fn set_mode(&mut self, mode: RadioMode) {
        self.mode = mode;
        // answered with the status whether or not anything changed: the host is told where the radio stands
        self.airtime_owed = true;
        if mode == RadioMode::Off {
            self.drop_jobs(TxRefusal::Off);
            self.sweep_end(Err(SweepRefusal::Off), 0);
            self.heard.clear();
        }
    }

    /// The host stops the radios (QUIESCE): the same as its RADIO off.
    pub fn switch_off(&mut self) {
        self.set_mode(RadioMode::Off);
    }

    /// The radio thread has put the chip to sleep (or never woke it, or lost it) and holds no frame.
    pub fn is_quiet(&self) -> bool {
        self.state != RadioState::Ready && self.inflight.is_none()
    }

    /// The host's mode, for the radio thread: `Off` means the radio sleeps, whatever it is able to do.
    pub fn mode(&self) -> RadioMode {
        self.mode
    }

    fn on_air_allowed(&self) -> bool {
        self.mode == RadioMode::Rx && self.state == RadioState::Ready
    }

    /// What the host is told: a fault as it is, else `Off` until both the host and the hardware say otherwise.
    fn reported(&self) -> RadioState {
        match (self.state, self.mode) {
            (RadioState::Fault, _) => RadioState::Fault,
            (_, RadioMode::Off) => RadioState::Off,
            (s, RadioMode::Rx) => s,
        }
    }

    // ---- the radio thread's side ----

    /// The radio came up, went off (airplane mode, switched off) or failed. Anything not `Ready` empties the queue: a frame
    /// accepted while the radio was on is not sent after it went off.
    pub fn set_state(&mut self, s: RadioState) {
        if s != self.state {
            self.state = s;
            self.airtime_owed = true;
        }
        match s {
            RadioState::Ready => {}
            RadioState::Off => {
                self.drop_jobs(TxRefusal::Off);
                self.sweep_end(Err(SweepRefusal::Off), 0);
            }
            RadioState::Fault => {
                self.drop_jobs(TxRefusal::Failed);
                self.sweep_end(Err(SweepRefusal::Fault), 0);
            }
        }
    }

    /// The sweep to start now, if one was accepted.
    pub fn sweep_start(&mut self) -> Option<SweepPlan> {
        if self.sweep.st != SweepSt::Asked || !self.on_air_allowed() {
            return None;
        }
        self.sweep.st = SweepSt::Running;
        Some(self.sweep.plan)
    }

    /// Whether the sweep the radio thread started is still wanted: not after the mode went off or the session ended.
    /// Another cannot have taken its place, they are `SWEEP_EVERY_MS` apart.
    pub fn sweep_wanted(&self) -> bool {
        self.sweep.st == SweepSt::Running
    }

    /// Bench build `sweep-trace`: the echoed plan's step says which receiver set-up the levels are of.
    #[cfg(feature = "sweep-trace")]
    pub(crate) fn sweep_traced(&mut self, set_up: u16) {
        self.sweep.plan.step_khz = set_up;
    }

    /// The level of step `i`, as the chip gives it (`-v / 2` dBm).
    pub fn sweep_level(&mut self, i: u8, v: u8) {
        if let Some(l) = self.sweep.levels.get_mut(usize::from(i)) {
            *l = v;
        }
    }

    /// The sweep is over and the radio is where it belongs. Without one asked or running this does nothing.
    pub fn sweep_end(&mut self, end: Result<(), SweepRefusal>, took_ms: u16) {
        if core::mem::replace(&mut self.sweep.st, SweepSt::Idle) == SweepSt::Idle {
            return;
        }
        self.sweep.end = end.map_or_else(SweepEnd::Refused, |()| SweepEnd::Done);
        self.sweep.took_ms = took_ms;
        self.sweep.owed = true;
    }

    /// The next frame to send, if the radio is `Ready` and idle. One at a time: it stays in flight until `job_done`. A frame
    /// accepted after a sweep was goes out when the sweep is over.
    pub fn next_job(&mut self) -> Option<Job> {
        if !self.on_air_allowed() || self.inflight.is_some() || self.params_dirty || self.sweep.st != SweepSt::Idle {
            return None;
        }
        let j = self.jobs.pop()?;
        self.inflight = Some(j);
        Some(j)
    }

    /// The radio finished the frame `next_job` gave: `sent` says whether it went on air. A frame that never started goes back
    /// to the meter and is reported `Failed`.
    pub fn job_done(&mut self, sent: bool) {
        let Some(j) = self.inflight.take() else { return };
        if core::mem::take(&mut self.stale) {
            if !sent {
                self.meter.refund(j.class, j.cost_us, self.now_ms);
            }
            return;
        }
        if sent {
            if self.done.push((j.seq, j.cost_us)).is_err() {
                self.dropped = self.dropped.saturating_add(1);
            }
            self.airtime_owed = true;
        } else {
            self.meter.refund(j.class, j.cost_us, self.now_ms);
            self.report_failed(j.seq, TxRefusal::Failed);
        }
    }

    /// The frame in flight was cut off after the radio started on it (a fault, a timeout, switched off mid-frame): part of it
    /// may have been on air, so the charge stays.
    pub fn job_lost(&mut self) {
        if let Some(j) = self.inflight.take() {
            if !core::mem::take(&mut self.stale) {
                self.report_failed(j.seq, TxRefusal::Failed);
            }
            self.airtime_owed = true;
        }
    }

    /// A frame the radio heard. False: dropped (radio not ready, bad length, or the queue is full).
    pub fn put_rx(&mut self, rssi_dbm: i16, snr_q4: i8, frame: &[u8]) -> bool {
        if !self.on_air_allowed() || frame.is_empty() || frame.len() > FRAME_MAX {
            return false;
        }
        let mut h = Heard { rssi_dbm, snr_q4, len: frame.len() as u8, data: [0; FRAME_MAX] };
        if let Some(d) = h.data.get_mut(..frame.len()) {
            d.copy_from_slice(frame);
        }
        let ok = self.heard.push(h).is_ok();
        if !ok {
            self.dropped = self.dropped.saturating_add(1);
        }
        ok
    }

    // ---- toward the host ----

    pub fn has_output(&self) -> bool {
        self.ack.is_some()
            || !self.failed.is_empty()
            || !self.done.is_empty()
            || !self.heard.is_empty()
            || self.params_owed
            || self.sweep.owed
            || self.airtime_owed
    }

    /// Encode the next body into `out` without consuming it: the answer to a TX first, then what went on air, what was heard,
    /// and the meter. `None`: nothing to say.
    pub fn peek(&mut self, out: &mut [u8; BODY_MAX]) -> Option<(Pick, usize)> {
        if let Some((seq, status)) = self.ack {
            return Event::TxAck { seq, status }.encode(out).map(|n| (Pick::Ack, n));
        }
        if let Some((seq, why)) = self.failed.peek() {
            return Event::TxAck { seq, status: Err(why) }.encode(out).map(|n| (Pick::Failed, n));
        }
        if let Some((seq, airtime_us)) = self.done.peek() {
            return Event::TxDone { seq, airtime_us }.encode(out).map(|n| (Pick::Done, n));
        }
        if let Some(h) = self.heard.peek() {
            let frame = h.data.get(..usize::from(h.len))?;
            return Event::Rx { rssi_dbm: h.rssi_dbm, snr_q4: h.snr_q4, frame }.encode(out).map(|n| (Pick::Heard, n));
        }
        if self.params_owed {
            let (status, params) = (self.params_status, self.params);
            return Event::Params { status, params }.encode(out).map(|n| (Pick::Params, n));
        }
        if self.sweep.owed {
            let s = &self.sweep;
            let levels = match s.end {
                SweepEnd::Done => s.levels.get(..usize::from(s.plan.count))?,
                _ => &[],
            };
            let (end, took_ms, plan) = (s.end, s.took_ms, s.plan);
            let wait_ms = self.sweep_wait_ms();
            return Event::Sweep { end, wait_ms, took_ms, plan, levels }.encode(out).map(|n| (Pick::Sweep, n));
        }
        if self.airtime_owed {
            let st = self.meter.status(self.reported(), self.now_ms);
            return Event::Airtime(st).encode(out).map(|n| (Pick::Airtime, n));
        }
        None
    }

    /// The body `peek` showed is on its way. True when it was a TX_ACK: the host's credit goes back now.
    pub fn sent(&mut self, p: Pick) -> bool {
        match p {
            Pick::Ack => return self.ack.take().is_some(),
            Pick::Failed => {
                self.failed.pop();
            }
            Pick::Done => {
                self.done.pop();
            }
            Pick::Heard => {
                self.heard.pop();
            }
            Pick::Params => self.params_owed = false,
            Pick::Sweep => self.sweep.owed = false,
            Pick::Airtime => self.airtime_owed = false,
        }
        false
    }
}

#[cfg(test)]
mod tests;
