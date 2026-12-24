//! Power policy (#631), pure logic: battery thresholds, thermal thresholds, the headless power-off sequence and the
//! rule for which booked power op wins. Nothing here touches hardware or reads a clock: the kernel feeds readings and
//! the uptime in, and acts on what comes back. Power-off and thermal shutdown never depend on the display or any app
//! (v2 #281, #292): the sequencer takes no UI step it could wait on, and every step has a deadline.
//!
//! The thresholds are v2's and were never measured on v3 hardware; the voltage curve is the typical published rest
//! voltage of a Li-ion cell, not a calibration of the badge's meter.

use lichen_abi::svc::system::PowerOp;
use lichen_abi::{err, Errno};

/// Battery warning at this cell voltage, cleared again above `BATT_WARN_CLEAR_MV` (hysteresis).
pub const BATT_WARN_MV: u16 = 3_400;
pub const BATT_WARN_CLEAR_MV: u16 = 3_500;
/// Power off below this, once it has held for `BATT_OFF_DWELL_MS`, and never while charging.
pub const BATT_OFF_MV: u16 = 3_300;
pub const BATT_OFF_DWELL_MS: u32 = 10_000;
/// What a monitor saw since the start (the console's `clk`, #860): the newest reading, the highest one, and the steepest
/// rise that `Limits::rise` was compared with, so only at readings from `rise_floor` up. In milli-degrees; all 0 before the
/// first reading.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seen {
    pub now_mc: i32,
    pub peak_mc: i32,
    pub rise_mc: i32,
}

/// One sensor's limits in milli-degrees C (v2 `thermal_rules.c`). A rise of `rise` inside the window also shuts down,
/// from `rise_floor` up only: a cold badge warming in a pocket must not trip it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub warn: i32,
    pub clear: i32,
    pub off: i32,
    pub rise: i32,
    pub rise_floor: i32,
}

/// The P4 die. It runs 15-25 K above the board, so these only guard the chip.
pub const DIE: Limits = Limits { warn: 75_000, clear: 70_000, off: 90_000, rise: 20_000, rise_floor: 60_000 };
/// The BME690 beside the cells: the only warning the badge has of a hot cell (the IP5306 has no data line).
pub const BOARD: Limits = Limits { warn: 50_000, clear: 45_000, off: 60_000, rise: 10_000, rise_floor: 40_000 };
/// Readings in a row without a value after which the sensor is reported lost (60 s). Losing it never powers off.
const BLIND: u8 = 12;
/// The monitor is fed once per this long.
pub const THERMAL_POLL_MS: u32 = 5_000;
/// A due reading waits this long for the shared I2C bus before it goes on without the board sensor.
pub const BUS_GRACE_MS: u32 = 1_000;

/// The thermal watch's schedule: whether a reading is due at `now_ms` (due since `next_ms`, both wrapping) and what it
/// covers. `Some((board, next))`: read the die now, the board sensor only with `board`, and again at `next`. The die
/// needs no bus: a bus that never frees only blinds the board monitor (review-631 M1).
pub fn watch_due(now_ms: u32, next_ms: u32, bus_free: bool) -> Option<(bool, u32)> {
    let late = now_ms.wrapping_sub(next_ms) as i32;
    if late < 0 || (!bus_free && (late as u32) < BUS_GRACE_MS) {
        return None;
    }
    let from = if (late as u32) < THERMAL_POLL_MS { next_ms } else { now_ms };
    Some((bus_free, from.wrapping_add(THERMAL_POLL_MS)))
}
/// Readings in a row that warn, clear or shut down: one glitch changes nothing.
const CONFIRM: u8 = 2;
/// The newest reading and the 60 s before it at `THERMAL_POLL_MS`.
const WINDOW: usize = 13;
/// A thermal shutdown skips every step that has not finished this long after it began.
pub const THERMAL_BACKSTOP_MS: u32 = 30_000;

/// Rest voltage (mV) at 0, 5, ..., 100 % of one cell, clamped to the 3.30..4.20 V window v2 used.
pub const CURVE_MV: [u16; 21] = [
    3_300, 3_500, 3_590, 3_640, 3_670, 3_690, 3_710, 3_730, 3_750, 3_770, 3_790, 3_810, 3_840, 3_870, 3_910, 3_950,
    3_990, 4_030, 4_070, 4_120, 4_200,
];

/// Charge percentage for a cell voltage, linear between the curve's points.
pub fn percent(mv: u16) -> u8 {
    if mv <= CURVE_MV[0] {
        return 0;
    }
    for (i, w) in CURVE_MV.windows(2).enumerate() {
        if mv < w[1] {
            let frac = u32::from(mv - w[0]) * 5 / u32::from(w[1] - w[0]);
            return (i as u32 * 5 + frac) as u8;
        }
    }
    100
}

/// What a monitor wants done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    None,
    /// Crossed into the warning band: tell the user (once).
    Warn,
    /// Left the warning band.
    WarnCleared,
    /// Power off now (latched: it is reported once).
    PowerOff,
    /// The sensor stopped giving readings: this protection is blind.
    Lost,
    /// A reading again after `Lost`.
    Found,
}

/// The battery monitor. A reading of 0 mV is "no reading" (the protocol's value) and changes nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct Battery {
    warned: bool,
    low_since: Option<u32>,
    latched: bool,
}

impl Battery {
    pub const fn new() -> Self {
        Self { warned: false, low_since: None, latched: false }
    }

    /// One reading at uptime `now_ms`. Charging resets the dwell: a cell sagging under load on a charger is not empty.
    pub fn update(&mut self, now_ms: u32, mv: u16, charging: bool) -> Event {
        if mv == 0 || self.latched {
            return Event::None;
        }
        if mv <= BATT_OFF_MV && !charging {
            let since = *self.low_since.get_or_insert(now_ms);
            if now_ms.wrapping_sub(since) >= BATT_OFF_DWELL_MS {
                self.latched = true;
                return Event::PowerOff;
            }
        } else {
            self.low_since = None;
        }
        if !self.warned && mv <= BATT_WARN_MV {
            self.warned = true;
            return Event::Warn;
        }
        if self.warned && mv >= BATT_WARN_CLEAR_MV {
            self.warned = false;
            return Event::WarnCleared;
        }
        Event::None
    }
}

/// A thermal monitor for one sensor, fed once per `THERMAL_POLL_MS`. A reading of 0 or outside any plausible span is
/// "no reading": it restarts the rise window and the counts. Shutdown is latched.
/// The limits are an argument of `update`, so a monitor at rest is all zeros (no bytes in the loaded image).
#[derive(Clone, Copy, Debug, Default)]
pub struct Thermal {
    /// The latest readings, newest at `head - 1`; `len` of them are live.
    hist: [i32; WINDOW],
    head: u8,
    len: u8,
    hot: u8,
    crit: u8,
    cool: u8,
    missing: u8,
    warned: bool,
    latched: bool,
    seen: Seen,
}

/// `count + 1` while `hold`, otherwise 0.
fn streak(count: u8, hold: bool) -> u8 {
    if hold {
        count.saturating_add(1)
    } else {
        0
    }
}

impl Thermal {
    pub const fn new() -> Self {
        let hist = [0; WINDOW];
        let seen = Seen { now_mc: 0, peak_mc: 0, rise_mc: 0 };
        Self { hist, head: 0, len: 0, hot: 0, crit: 0, cool: 0, missing: 0, warned: false, latched: false, seen }
    }

    pub const fn seen(&self) -> Seen {
        self.seen
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn update(&mut self, l: &Limits, temp_mc: i32) -> Event {
        if self.latched {
            return Event::None;
        }
        if temp_mc == 0 || !(-40_000..=125_000).contains(&temp_mc) {
            (self.len, self.hot, self.crit, self.cool) = (0, 0, 0, 0);
            self.seen.now_mc = 0;
            self.missing = self.missing.saturating_add(1);
            return if self.missing == BLIND { Event::Lost } else { Event::None };
        }
        let found = core::mem::take(&mut self.missing) >= BLIND;
        match self.judge(l, temp_mc) {
            Event::None if found => Event::Found,
            e => e,
        }
    }

    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn judge(&mut self, l: &Limits, temp_mc: i32) -> Event {
        let rise = temp_mc - self.push(temp_mc);
        let peak_mc = if self.seen.peak_mc == 0 { temp_mc } else { self.seen.peak_mc.max(temp_mc) };
        // a cold badge that warms up is no near miss
        let rise = if temp_mc >= l.rise_floor { rise } else { 0 };
        self.seen = Seen { now_mc: temp_mc, peak_mc, rise_mc: self.seen.rise_mc.max(rise) };
        let crit = temp_mc >= l.off || rise >= l.rise;
        self.crit = streak(self.crit, crit);
        self.hot = streak(self.hot, temp_mc >= l.warn);
        self.cool = streak(self.cool, temp_mc < l.clear);
        if self.crit >= CONFIRM {
            self.latched = true;
            Event::PowerOff
        } else if !self.warned && self.hot >= CONFIRM {
            self.warned = true;
            Event::Warn
        } else if self.warned && self.cool >= CONFIRM {
            self.warned = false;
            Event::WarnCleared
        } else {
            Event::None
        }
    }

    /// Records the reading and returns the lowest one in the window, itself included.
    fn push(&mut self, temp_mc: i32) -> i32 {
        self.hist[usize::from(self.head)] = temp_mc;
        self.head = (self.head + 1) % WINDOW as u8;
        self.len = (self.len + 1).min(WINDOW as u8);
        let (head, len) = (usize::from(self.head), usize::from(self.len));
        (1..=len).map(|i| self.hist[(head + WINDOW - i) % WINDOW]).fold(temp_mc, i32::min)
    }
}

/// The steps of a power-off, in order. The last two cannot be skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Stop the apps (they may save).
    StopApps,
    /// Save what the system keeps (settings, notifications).
    Notify,
    /// Flush and unmount storage.
    SyncStorage,
    BacklightOff,
    /// Hold the C6 in reset (the radio draws the current the IP5306 would see).
    HoldC6,
    /// Enter deep sleep: the load drops under about 50 mA and the IP5306 cuts 5 V after about 32 s.
    DeepSleep,
}

/// Steps in order with their deadlines in ms: a step that has not reported done by then is skipped, not waited for.
pub const STEPS: [(Step, u32); 6] = [
    (Step::StopApps, 2_000),
    (Step::Notify, 500),
    (Step::SyncStorage, 3_000),
    (Step::BacklightOff, 200),
    (Step::HoldC6, 100),
    (Step::DeepSleep, 0),
];
/// Index of the first step the backstop cannot skip.
const TAIL: usize = 4;

/// Where the sequence is: not started, running, or finished (deep sleep entered by the caller).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Running,
}

/// The power-off sequencer. `poll` hands out each step once; the caller does it and calls `done(step)` (or lets the
/// deadline pass). It never blocks, and never asks the display, the shell or an app anything it must wait for.
#[derive(Clone, Copy, Debug)]
pub struct Sequencer {
    phase: Phase,
    thermal: bool,
    began: u32,
    index: usize,
    issued: bool,
    issued_at: u32,
    /// Bit per step index: it ran out of time (or the backstop passed it) instead of finishing.
    skipped: u8,
}

impl Sequencer {
    pub const fn new() -> Self {
        Self { phase: Phase::Idle, thermal: false, began: 0, index: 0, issued: false, issued_at: 0, skipped: 0 }
    }

    pub fn running(&self) -> bool {
        self.phase == Phase::Running
    }

    /// Steps that did not finish in time, as a bit per step index.
    pub fn skipped(&self) -> u8 {
        self.skipped
    }

    /// Starts the sequence at `now_ms`. A second call changes nothing. `thermal` arms the backstop.
    pub fn begin(&mut self, now_ms: u32, thermal: bool) {
        if self.phase == Phase::Idle {
            *self = Self { phase: Phase::Running, thermal, began: now_ms, ..Self::new() };
        }
    }

    /// The step to start now, once; `None` while one is running, while idle, or after the last was handed out.
    pub fn poll(&mut self, now_ms: u32) -> Option<Step> {
        if self.phase != Phase::Running {
            return None;
        }
        if self.thermal && self.index < TAIL && now_ms.wrapping_sub(self.began) >= THERMAL_BACKSTOP_MS {
            for i in self.index..TAIL {
                self.skipped |= 1 << i;
            }
            self.index = TAIL;
            self.issued = false;
        }
        if self.issued {
            let (_, limit) = STEPS[self.index];
            if self.index < TAIL && now_ms.wrapping_sub(self.issued_at) >= limit {
                self.skipped |= 1 << self.index;
                self.advance();
            } else {
                return None;
            }
        }
        let (step, _) = *STEPS.get(self.index)?;
        self.issued = true;
        self.issued_at = now_ms;
        Some(step)
    }

    /// The caller finished `step`. Ignored unless it is the step handed out last and still running: a late answer for
    /// a step that was skipped at its deadline must not complete the one that replaced it.
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    pub fn done(&mut self, step: Step) {
        if self.phase == Phase::Running && self.issued && self.index + 1 < STEPS.len() && STEPS[self.index].0 == step {
            self.advance();
        }
    }

    fn advance(&mut self) {
        self.index += 1;
        self.issued = false;
    }
}

impl Default for Sequencer {
    fn default() -> Self {
        Self::new()
    }
}

/// How a power-off ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Deep sleep: the sleep state and the wake are written.
    Sleep,
    /// Core 0 parked, no sleep requested.
    Park,
}

/// What one pass of the cold sequence leads to: `Some(true)` it handed out the last step and wrote the sleep state,
/// `Some(false)` it goes on next pass, `None` its code could not be called. A sleep requested then would have no
/// configuration and no wake (bench row C on 47b343a2: dark until a reset), so the badge parks instead.
pub fn end_of(pass: Option<bool>) -> Option<End> {
    match pass {
        Some(true) => Some(End::Sleep),
        Some(false) => None,
        None => Some(End::Park),
    }
}

/// How long a booked op waits for a card that programs: twice what the card may take (`blksvc::BUSY_MS`).
pub const CARD_GRACE_MS: u32 = 1_000;
const _: () = assert!(CARD_GRACE_MS as u64 == 2 * crate::blksvc::BUSY_MS);

/// Whether a booked op that is `late_ms` past its time waits another pass, because the card still programs what it was sent
/// (#830): a reset or a power cut now could cost more than the write. Bounded by itself: nobody looks at the card any more once
/// the file service's connection is gone, and its last word would hold the op for good.
pub const fn card_holds(programming: bool, late_ms: u32) -> bool {
    programming && late_ms < CARD_GRACE_MS
}

/// The booked power op: at most one, and the stronger wins. Power-off beats reboot beats sleep, so a power-off asked
/// after a reboot replaces it, and a reboot asked after a power-off stays off (v2 #292).
#[derive(Clone, Copy, Debug, Default)]
pub struct Book {
    op: Option<PowerOp>,
}

fn rank(op: PowerOp) -> u8 {
    match op {
        PowerOp::Sleep => 1,
        PowerOp::Reboot => 2,
        PowerOp::PowerOff => 3,
    }
}

impl Book {
    pub const fn new() -> Self {
        Self { op: None }
    }

    pub fn booked(&self) -> Option<PowerOp> {
        self.op
    }

    /// Books `op`: Ok when it is now the booked op, EBUSY when an equal or stronger one already is.
    pub fn request(&mut self, op: PowerOp) -> Result<(), Errno> {
        match self.op {
            Some(have) if rank(have) >= rank(op) => Err(err::EBUSY),
            _ => {
                self.op = Some(op);
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests;
