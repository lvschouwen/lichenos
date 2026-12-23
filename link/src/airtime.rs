//! The C6's airtime meter (#637, #638): how much of the air the LoRa radio may use, enforced on the device whatever the host
//! asks. Pure and host-tested; the C6 firmware feeds it the clock and the frame lengths.
//!
//! **Windows, not bursts.** Duty cycle is a law per hour, so the meter keeps a sliding one-hour ledger (one-minute
//! slots, each gone when the last millisecond of its minute is an hour old) instead of a refilling bucket that would allow a
//! burst on top of a full hour's share. Three ledgers:
//!
//! - **total**: everything sent in the window, at most the region's cap (`region_cap_pm`, 100 = 10 % for the 869.4 to
//!   869.65 MHz sub-band the mesh uses). Nothing below this can raise it: the cap is clamped into every policy.
//! - **class 0** (ordinary mesh traffic): at most `duty_pm` of the window (default 10 = 1 %).
//! - **class 1** (bulk, an OTA transfer): at most `bulk_pm` (default 0: off, refused `Policy`), and never more than what is
//!   left of the cap after class 0's whole share is set aside.
//!
//! **Class 0 is never starved by class 1.** Class 1 may use at most `cap - duty` of the window, class 0 at most `duty`, so
//! the total ledger can only refuse a class 0 frame once class 0 has already used its own share. The tests run a bulk sender
//! that never stops next to a mesh sender and check exactly that.
// Sums and products here are bounded: costs are u32 microseconds, ledgers u64 (an hour is 3.6e9 us), shares at most 1000 per
// mille; the ledger index is a remainder by the slot count. The tests run the extremes and a six-hour mix.
#![allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]

use crate::lora::{AirtimeStatus, Class, ClassAirtime, RadioState};

/// The window the law counts over.
pub const WINDOW_S: u16 = 3600;
const SLOT_MS: u64 = 60_000;
/// One more than the window has minutes: the running minute is not over, so the sixty before it do not cover an hour.
const SLOTS: usize = WINDOW_S as usize / 60 + 1;
const WINDOW_US: u64 = WINDOW_S as u64 * 1_000_000;

/// The mesh's cap: 10 % in the 869.4 to 869.65 MHz sub-band (869.618 MHz is inside it).
pub const REGION_CAP_PM: u16 = 100;
/// Ordinary mesh traffic's default share: 1 %.
pub const DEFAULT_DUTY_PM: u16 = 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Policy {
    region_cap_pm: u16,
    duty_pm: u16,
    bulk_pm: u16,
}

impl Policy {
    /// Shares in permille of the window, clamped: the region cap to at most 100 %, class 0 to the cap, class 1 to what the
    /// cap leaves after class 0.
    pub const fn new(region_cap_pm: u16, duty_pm: u16, bulk_pm: u16) -> Policy {
        let cap = if region_cap_pm > 1000 { 1000 } else { region_cap_pm };
        let duty = if duty_pm > cap { cap } else { duty_pm };
        let room = cap - duty;
        Policy { region_cap_pm: cap, duty_pm: duty, bulk_pm: if bulk_pm > room { room } else { bulk_pm } }
    }
    pub const fn region_cap_pm(&self) -> u16 {
        self.region_cap_pm
    }
    pub const fn duty_pm(&self) -> u16 {
        self.duty_pm
    }
    pub const fn bulk_pm(&self) -> u16 {
        self.bulk_pm
    }
    const fn limit_us(pm: u16) -> u64 {
        WINDOW_US / 1000 * pm as u64
    }
}

impl Default for Policy {
    fn default() -> Self {
        Policy::new(REGION_CAP_PM, DEFAULT_DUTY_PM, 0)
    }
}

/// Why the meter said no.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refuse {
    /// The class is off (bulk with no share).
    Policy,
    /// The frame does not fit what is left in the window.
    Airtime,
}

/// Airtime used per one-minute slot over the last hour: never less than what the hour holds, and at most what a minute more
/// holds. All zero is an empty one. The P4 keeps one per app with the same window (#974).
#[derive(Clone, Copy)]
pub struct Ledger {
    slots: [u32; SLOTS],
    total_us: u64,
    /// The minute (since the clock's zero) the newest slot stands for.
    minute: u64,
}

impl Ledger {
    pub const fn new() -> Ledger {
        Ledger { slots: [0; SLOTS], total_us: 0, minute: 0 }
    }
    /// The whole window's `limit_us` as already used, spread evenly over the hour before the clock's zero: a sixtieth ages
    /// out at every minute from the first on.
    const fn used_up(limit_us: u64) -> Ledger {
        let share = limit_us / (SLOTS as u64 - 1);
        let mut slots = [share as u32; SLOTS];
        // the running minute has used nothing itself
        slots[0] = 0;
        Ledger { slots, total_us: share * (SLOTS as u64 - 1), minute: 0 }
    }
    /// Microseconds in the window.
    pub fn used_us(&self) -> u64 {
        self.total_us
    }
    /// The minute the window is at, as `sub_in` takes it.
    pub fn minute(&self) -> u64 {
        self.minute
    }
    /// What leaves the window at the `k`th slot change from now (1..=61: the running minute's own).
    pub fn leaving_us(&self, k: u64) -> u64 {
        let i = (self.minute.wrapping_add(k) % SLOTS as u64) as usize;
        u64::from(self.slots.get(i).copied().unwrap_or(0))
    }
    pub fn advance(&mut self, now_ms: u64) {
        let m = now_ms / SLOT_MS;
        if m <= self.minute {
            return;
        }
        // the whole window passed: everything has aged out
        if m - self.minute >= SLOTS as u64 {
            self.slots = [0; SLOTS];
            self.total_us = 0;
        } else {
            for k in self.minute + 1..=m {
                let i = (k % SLOTS as u64) as usize;
                self.total_us = self.total_us.saturating_sub(u64::from(self.slots.get(i).copied().unwrap_or(0)));
                if let Some(s) = self.slots.get_mut(i) {
                    *s = 0;
                }
            }
        }
        self.minute = m;
    }
    pub fn add(&mut self, us: u32) {
        let i = (self.minute % SLOTS as u64) as usize;
        if let Some(s) = self.slots.get_mut(i) {
            *s = s.saturating_add(us);
        }
        self.total_us = self.total_us.saturating_add(u64::from(us));
    }
    /// Gives back airtime that was added in the current minute; older minutes keep what they have.
    pub fn sub(&mut self, us: u32) {
        self.sub_in(self.minute, us);
    }
    /// Gives back airtime that was added in `minute`, if that is still in the window.
    pub fn sub_in(&mut self, minute: u64, us: u32) {
        if self.minute.saturating_sub(minute) >= SLOTS as u64 {
            return;
        }
        let i = (minute % SLOTS as u64) as usize;
        if let Some(s) = self.slots.get_mut(i) {
            let take = (*s).min(us);
            *s -= take;
            self.total_us = self.total_us.saturating_sub(u64::from(take));
        }
    }
}

impl Default for Ledger {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Meter {
    policy: Policy,
    total: Ledger,
    mesh: Ledger,
    bulk: Ledger,
}

impl Meter {
    pub const fn new(policy: Policy) -> Meter {
        Meter { policy, total: Ledger::new(), mesh: Ledger::new(), bulk: Ledger::new() }
    }

    /// The meter after a reset of the device, which cannot know what was sent before it: the hour's share of every class
    /// counts as used and comes back one sixtieth per minute of uptime (`duty_pm` 10: 0.6 s of air per minute). So resets
    /// gain nothing, whoever causes them: what a boot can send is what its own uptime earned, and an hour holds at most one
    /// share earned before it plus one earned in it (2 % at the default share, under the region's cap). The device's clock
    /// starts at 0 with it.
    pub const fn after_reset(policy: Policy) -> Meter {
        let (mesh, bulk) = (Policy::limit_us(policy.duty_pm), Policy::limit_us(policy.bulk_pm));
        Meter { policy, total: Ledger::used_up(mesh + bulk), mesh: Ledger::used_up(mesh), bulk: Ledger::used_up(bulk) }
    }

    pub fn policy(&self) -> Policy {
        self.policy
    }

    /// A new policy (a region change, an owner-approved bulk share): the ledgers keep what was used.
    pub fn set_policy(&mut self, p: Policy) {
        self.policy = p;
    }

    fn advance(&mut self, now_ms: u64) {
        self.total.advance(now_ms);
        self.mesh.advance(now_ms);
        self.bulk.advance(now_ms);
    }

    /// Charges `cost_us` of airtime to `class` at `now_ms` (the device's monotonic clock), or says why not. Nothing is
    /// charged on a refusal.
    pub fn try_spend(&mut self, class: Class, cost_us: u32, now_ms: u64) -> Result<(), Refuse> {
        self.advance(now_ms);
        let p = self.policy;
        let cost = u64::from(cost_us);
        let (own, limit) = match class {
            Class::Mesh => (&mut self.mesh, Policy::limit_us(p.duty_pm)),
            Class::Bulk if p.bulk_pm == 0 => return Err(Refuse::Policy),
            Class::Bulk => (&mut self.bulk, Policy::limit_us(p.bulk_pm)),
        };
        if own.total_us + cost > limit || self.total.total_us + cost > Policy::limit_us(p.region_cap_pm) {
            return Err(Refuse::Airtime);
        }
        own.add(cost_us);
        self.total.add(cost_us);
        Ok(())
    }

    /// A frame that was charged but never went on air (the radio refused it): the charge is given back.
    pub fn refund(&mut self, class: Class, cost_us: u32, now_ms: u64) {
        self.advance(now_ms);
        match class {
            Class::Mesh => self.mesh.sub(cost_us),
            Class::Bulk => self.bulk.sub(cost_us),
        }
        self.total.sub(cost_us);
    }

    /// The report for AIRTIME_STATUS.
    pub fn status(&mut self, state: RadioState, now_ms: u64) -> AirtimeStatus {
        self.advance(now_ms);
        let p = self.policy;
        let ms = |us: u64| u32::try_from(us / 1000).unwrap_or(u32::MAX);
        let class = |ledger: &Ledger, limit: u64, total: &Ledger| {
            let room = Policy::limit_us(p.region_cap_pm).saturating_sub(total.total_us);
            ClassAirtime { used_ms: ms(ledger.total_us), left_ms: ms(limit.saturating_sub(ledger.total_us).min(room)) }
        };
        AirtimeStatus {
            state,
            region_cap_pm: p.region_cap_pm,
            window_s: WINDOW_S,
            mesh: class(&self.mesh, Policy::limit_us(p.duty_pm), &self.total),
            bulk: if p.bulk_pm == 0 {
                ClassAirtime::default()
            } else {
                class(&self.bulk, Policy::limit_us(p.bulk_pm), &self.total)
            },
        }
    }
}

/// The LoRa settings of a frame's airtime.
#[derive(Clone, Copy, Debug)]
pub struct LoraParams {
    pub sf: u8,
    pub bw_hz: u32,
    /// Coding rate denominator minus 4 (1 = 4/5).
    pub cr: u8,
    pub preamble: u8,
}

/// Preamble symbols of the mesh, whatever the preset.
pub const PREAMBLE: u8 = 16;

/// The mesh: 62.5 kHz, SF7, CR 4/5, 16 preamble symbols (869.618 MHz).
pub const MESH_PARAMS: LoraParams = LoraParams { sf: 7, bw_hz: 62_500, cr: 1, preamble: PREAMBLE };

/// Whether the symbol time (2^SF / BW) is over 16 ms, where the SX1262 needs its low data rate optimisation (Semtech AN1200.13,
/// and RadioLib's automatic rule). The airtime formula and the chip's modulation word both use this one answer, so what the
/// meter charges is what the chip sends: SF10 at 62.5 kHz (16.4 ms) and SF12 at 250 kHz are in, SF11 at 250 kHz (8.2 ms) is out.
pub const fn low_data_rate(sf: u8, bw_hz: u32) -> bool {
    (1u64 << sf) * 1000 > 16 * bw_hz as u64
}

/// Time on air in microseconds of a `len` byte frame (explicit header, CRC on, low data rate optimisation by
/// [`low_data_rate`]), by the Semtech formula.
pub fn frame_airtime_us(len: usize, p: &LoraParams) -> u32 {
    let sf = i64::from(p.sf);
    let de = i64::from(low_data_rate(p.sf, p.bw_hz));
    let num = 8 * len as i64 - 4 * sf + 28 + 16;
    let den = 4 * (sf - 2 * de).max(1);
    let blocks = if num <= 0 { 0 } else { (num + den - 1) / den };
    let payload_syms = 8 + blocks * (i64::from(p.cr) + 4);
    // symbol time x100 in microseconds keeps the quarter symbol of the preamble exact
    let t_sym_x100 = (1i64 << sf) * 100_000_000 / i64::from(p.bw_hz.max(1));
    let syms_x4 = i64::from(p.preamble) * 4 + 17 + payload_syms * 4;
    u32::try_from(syms_x4 * t_sym_x100 / 400).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests;
