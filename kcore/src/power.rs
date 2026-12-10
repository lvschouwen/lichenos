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
/// Temperature (milli-degrees C): warning, and shutdown.
pub const TEMP_WARN_MC: i32 = 50_000;
pub const TEMP_WARN_CLEAR_MC: i32 = 47_000;
pub const TEMP_OFF_MC: i32 = 60_000;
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

/// The thermal monitor. A reading of 0 is "no reading". Shutdown is immediate and latched.
#[derive(Clone, Copy, Debug, Default)]
pub struct Thermal {
    warned: bool,
    latched: bool,
}

impl Thermal {
    pub const fn new() -> Self {
        Self { warned: false, latched: false }
    }

    pub fn update(&mut self, temp_mc: i32) -> Event {
        if temp_mc == 0 || self.latched {
            return Event::None;
        }
        if temp_mc >= TEMP_OFF_MC {
            self.latched = true;
            return Event::PowerOff;
        }
        if !self.warned && temp_mc >= TEMP_WARN_MC {
            self.warned = true;
            return Event::Warn;
        }
        if self.warned && temp_mc <= TEMP_WARN_CLEAR_MC {
            self.warned = false;
            return Event::WarnCleared;
        }
        Event::None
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
