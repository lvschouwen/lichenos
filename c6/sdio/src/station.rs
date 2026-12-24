//! The Wi-Fi station's policy (#770, #637): what the radio thread does next, from what the host wants and what the driver
//! reported. No driver calls and no clock reads in here (time comes in as a wrapping ms count); the kernel's radio thread
//! carries out each [`Do`] and reports back.
//!
//! Rules (#637's carried-over facts and main's 2026-12-11 decision):
//! - The radio transmits only while the host wants a network: nothing starts before a JOIN, and LEAVE (or a QUIESCE)
//!   stops the station.
//! - A JOIN for the network in use is a no-op; a JOIN for another network leaves the current one first, and the new one is
//!   tried after a pause ([`PAUSE_MS`]).
//! - A failed join or a lost link is retried after a backoff of 1, 4, 16, then 60 s for every later attempt; a join
//!   resets the backoff. The driver never retries on its own past one attempt (the thread asks it once per `Join`).
//! - The TX power follows [`crate::txpower`]: a failed join or a lost link may raise it, a calm link lowers it again.
//! - Every change of what [`Station::status`] reports is published once ([`Station::take_status`]), and a STATUS_REQ
//!   publishes it again.
use crate::psave::PowerSave;
use crate::txpower::Ladder;
use lichen_link::wifi::{Creds, Request, SSID_MAX, StaState, Status};

/// Backoff before attempt n+1 after n failures in a row (the last entry repeats).
pub const BACKOFF_MS: [u32; 4] = [1_000, 4_000, 16_000, 60_000];
/// The least time the radio is quiet after an attempt or an association, whatever the host asks next: JOINs of one network
/// after another cannot make it send probes without a pause.
pub const PAUSE_MS: u32 = 1_000;

/// What the radio thread does now.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Do {
    /// Nothing until the next request or `retry_at`.
    Idle,
    /// Start the station if it is not running, then try one association with these credentials; report
    /// [`Station::joined`] or [`Station::failed`].
    Join(Creds),
    /// Disconnect and stop the station (the radio goes quiet); report [`Station::left`].
    Leave,
}

pub struct Station {
    /// The network the host wants (None: none, the radio stays off).
    want: Option<Creds>,
    /// The network the driver was last given (None: the station is stopped).
    active: Option<Creds>,
    state: StaState,
    /// Failures since the last successful join: the backoff index.
    streak: usize,
    retry_at: u32,
    /// When the last attempt or association ended.
    ended_at: Option<u32>,
    status: Status,
    publish: bool,
    tx: Ladder,
    /// The name of the network the ladder stands for: a LEAVE and a JOIN of the same one keep the level its air needed.
    tx_for: Option<Name>,
    ps: PowerSave,
}

impl Default for Station {
    fn default() -> Self {
        Self::new()
    }
}

/// A network's name, without its passphrase.
type Name = ([u8; SSID_MAX], usize);

fn name(c: &Creds) -> Name {
    let mut n = [0; SSID_MAX];
    for (to, from) in n.iter_mut().zip(c.ssid()) {
        *to = *from;
    }
    (n, c.ssid().len())
}

/// `now` is at or past `t` on a wrapping ms clock (within half the range).
fn reached(now: u32, t: u32) -> bool {
    now.wrapping_sub(t) < (1 << 31)
}

impl Station {
    pub const fn new() -> Station {
        Station {
            want: None,
            active: None,
            state: StaState::Off,
            streak: 0,
            retry_at: 0,
            ended_at: None,
            status: Status::OFF,
            publish: false,
            tx: Ladder::new(),
            tx_for: None,
            ps: PowerSave::new(),
        }
    }

    /// A station that holds the TX power at the 20 dBm cap (the bench build for the first join row).
    pub const fn with_fixed_tx(mut self) -> Station {
        self.tx = Ladder::fixed();
        self
    }

    /// The radio's sleep between beacons (#991).
    pub fn ps(&mut self) -> &mut PowerSave {
        &mut self.ps
    }

    /// The TX power limit for the next attempt (0.25 dBm), and the ladder for the status line.
    pub fn tx(&self) -> &Ladder {
        &self.tx
    }

    /// A change of the TX level since the last call (the radio thread applies it to the driver at once).
    pub fn take_tx_change(&mut self) -> bool {
        self.tx.take_changed()
    }

    /// A signal reading while up, for the ladder's calm clock.
    pub fn tx_tick(&mut self, rssi: i8, now: u32) {
        self.tx.rssi(rssi, now);
        self.note_tx();
    }

    /// The access point does not acknowledge what this station sends.
    pub fn tx_unheard(&mut self, now: u32) {
        if self.state == StaState::Up {
            self.tx.unheard(now);
            self.note_tx();
        }
    }

    fn note_tx(&mut self) {
        // a level change is worth a status line (the host gets the same status again: no ABI change)
        if self.tx.changed() {
            self.publish = true;
        }
    }

    pub fn state(&self) -> StaState {
        self.state
    }

    /// What the host asked.
    pub fn request(&mut self, r: Request, now: u32) {
        match r {
            Request::StatusReq => self.publish = true,
            // a scan is the engine's and the radio thread's, not the station's policy (#871)
            Request::ScanReq => {}
            Request::Leave => self.want = None,
            Request::Join(c) => {
                let same = self.want.as_ref() == Some(&c);
                // a JOIN after a fault, or for a new network, is tried at once; the same network keeps its backoff
                let name = name(&c);
                if self.tx_for != Some(name) {
                    self.tx_for = Some(name);
                    self.tx.reset();
                }
                if !same || self.state == StaState::Fault {
                    self.streak = 0;
                    self.retry_at = now;
                    if self.state == StaState::Fault {
                        self.set(StaState::Off);
                    }
                }
                self.want = Some(c);
            }
        }
    }

    fn rested(&self, now: u32) -> bool {
        self.ended_at.is_none_or(|at| now.wrapping_sub(at) >= PAUSE_MS)
    }

    /// The next step.
    pub fn next(&self, now: u32) -> Do {
        let switching = self.active.is_some() && self.want != self.active;
        if switching {
            return Do::Leave;
        }
        match (&self.want, self.state) {
            (Some(c), StaState::Off | StaState::Retry) if reached(now, self.retry_at) && self.rested(now) => {
                Do::Join(c.clone())
            }
            _ => Do::Idle,
        }
    }

    /// `Do::Join` is under way (the driver was given `c`): Joining is reported before the attempt blocks the thread.
    pub fn joining(&mut self, c: &Creds) {
        self.active = Some(c.clone());
        self.set(StaState::Joining);
    }

    /// The attempt succeeded on `channel`.
    pub fn joined(&mut self, channel: u8, rssi: i8) {
        self.streak = 0;
        self.status.joins = self.status.joins.saturating_add(1);
        self.status.reason = 0;
        self.tx.joined();
        self.status.channel = channel;
        self.status.rssi = rssi;
        self.set(StaState::Up);
    }

    /// The attempt failed, or an up link was lost, with the driver's disconnect reason: retry after the backoff.
    pub fn failed(&mut self, reason: u16, now: u32) {
        if self.state == StaState::Up {
            self.tx.link_dropped();
        } else {
            self.tx.join_failed(reason);
        }
        self.note_tx();
        let wait = BACKOFF_MS.get(self.streak).or(BACKOFF_MS.last()).copied().unwrap_or(60_000);
        self.streak = self.streak.saturating_add(1);
        self.retry_at = now.wrapping_add(wait);
        self.ended_at = Some(now);
        self.status.fails = self.status.fails.saturating_add(1);
        self.status.reason = u8::try_from(reason).unwrap_or(u8::MAX);
        self.status.channel = 0;
        self.status.rssi = 0;
        self.set(StaState::Retry);
    }

    /// The radio could not be started: nothing more until the next JOIN.
    pub fn fault(&mut self, now: u32) {
        self.ended_at = Some(now);
        self.active = None;
        self.status.channel = 0;
        self.status.rssi = 0;
        self.set(StaState::Fault);
    }

    /// `Do::Leave` is done: the station is stopped.
    pub fn left(&mut self, now: u32) {
        self.active = None;
        self.status.channel = 0;
        self.status.rssi = 0;
        self.ended_at = Some(now);
        // switching networks: the new one is tried after the pause
        self.retry_at = now;
        self.streak = 0;
        self.set(StaState::Off);
    }

    /// The station's own address, once the driver knows it.
    pub fn set_mac(&mut self, mac: [u8; 6]) {
        if self.status.mac != mac {
            self.status.mac = mac;
            self.publish = true;
        }
    }

    /// A signal reading while up (published only when it moved by 6 dB or more, so a quiet link sends nothing).
    pub fn set_rssi(&mut self, rssi: i8) {
        if self.state == StaState::Up && rssi.abs_diff(self.status.rssi) >= 6 {
            self.status.rssi = rssi;
            self.publish = true;
        }
    }

    pub fn status(&self) -> Status {
        self.status
    }

    /// The status to send, once per change or request.
    pub fn take_status(&mut self) -> Option<Status> {
        core::mem::take(&mut self.publish).then_some(self.status)
    }

    fn set(&mut self, s: StaState) {
        if self.state != s || self.status.state != s {
            self.state = s;
            self.status.state = s;
            self.publish = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(n: &[u8]) -> Creds {
        Creds::new(n, b"passphrase").unwrap()
    }

    #[test]
    fn nothing_starts_before_a_join() {
        let s = Station::new();
        assert_eq!(s.next(0), Do::Idle);
        assert_eq!(s.state(), StaState::Off);
    }

    #[test]
    fn a_join_is_tried_at_once_and_reports_joining_then_up() {
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 100);
        assert_eq!(s.next(100), Do::Join(net(b"a")));
        s.joining(&net(b"a"));
        assert_eq!(s.take_status().map(|t| t.state), Some(StaState::Joining));
        s.joined(6, -50);
        let t = s.take_status().unwrap();
        assert_eq!((t.state, t.channel, t.rssi, t.joins), (StaState::Up, 6, -50, 1));
        assert_eq!(s.take_status(), None, "published once");
        assert_eq!(s.next(200), Do::Idle);
    }

    #[test]
    fn failures_back_off_1_4_16_60_then_stay_at_60_s() {
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 0);
        let mut now = 0u32;
        for wait in [1_000, 4_000, 16_000, 60_000, 60_000] {
            assert_eq!(s.next(now), Do::Join(net(b"a")));
            s.joining(&net(b"a"));
            s.failed(15, now);
            assert_eq!(s.next(now + wait - 1), Do::Idle);
            now += wait;
        }
        assert_eq!(s.status().fails, 5);
        assert_eq!(s.status().reason, 15);
        s.joining(&net(b"a"));
        s.joined(1, -40);
        s.failed(8, now);
        assert_eq!(s.next(now + 1_000), Do::Join(net(b"a")), "a join resets the backoff");
    }

    #[test]
    fn the_same_join_is_a_no_op_and_keeps_the_backoff() {
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 0);
        s.joining(&net(b"a"));
        s.joined(1, -40);
        let _ = s.take_status();
        s.request(Request::Join(net(b"a")), 10);
        assert_eq!(s.next(10), Do::Idle);
        assert_eq!(s.take_status(), None);
        s.failed(200, 20);
        s.request(Request::Join(net(b"a")), 30);
        assert_eq!(s.next(30), Do::Idle, "the link-up re-send does not defeat the backoff");
    }

    #[test]
    fn another_network_leaves_first_then_joins_after_the_pause() {
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 0);
        s.joining(&net(b"a"));
        s.joined(1, -40);
        s.request(Request::Join(net(b"b")), 50);
        assert_eq!(s.next(50), Do::Leave);
        s.left(60);
        assert_eq!(s.next(60 + PAUSE_MS - 1), Do::Idle);
        assert_eq!(s.next(60 + PAUSE_MS), Do::Join(net(b"b")));
    }

    #[test]
    fn leave_stops_the_station_and_nothing_restarts_it() {
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 0);
        s.joining(&net(b"a"));
        s.joined(1, -40);
        s.request(Request::Leave, 5);
        assert_eq!(s.next(5), Do::Leave);
        s.left(6);
        assert_eq!(s.state(), StaState::Off);
        assert_eq!(s.next(100_000), Do::Idle);
    }

    #[test]
    fn a_leave_while_retrying_needs_no_disconnect_after_the_station_stopped() {
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 0);
        s.joining(&net(b"a"));
        s.failed(2, 0);
        s.request(Request::Leave, 1);
        // the driver still holds the network: stop it
        assert_eq!(s.next(1), Do::Leave);
        s.left(2);
        assert_eq!(s.next(10_000), Do::Idle);
    }

    #[test]
    fn a_fault_waits_for_the_next_join() {
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 0);
        s.fault(0);
        assert_eq!(s.take_status().map(|t| t.state), Some(StaState::Fault));
        assert_eq!(s.next(1_000_000), Do::Idle);
        s.request(Request::Join(net(b"a")), 5);
        assert_eq!(s.next(PAUSE_MS - 1), Do::Idle, "the driver rests after a fault too");
        assert_eq!(s.next(PAUSE_MS), Do::Join(net(b"a")));
    }

    #[test]
    fn status_req_republishes_and_small_rssi_moves_do_not() {
        let mut s = Station::new();
        s.request(Request::StatusReq, 0);
        assert_eq!(s.take_status(), Some(Status::OFF));
        s.request(Request::Join(net(b"a")), 0);
        s.joining(&net(b"a"));
        s.joined(1, -40);
        let _ = s.take_status();
        s.set_rssi(-44);
        assert_eq!(s.take_status(), None);
        s.set_rssi(-46);
        assert_eq!(s.take_status().map(|t| t.rssi), Some(-46));
        s.set_mac([2, 0, 0, 0, 0, 1]);
        assert_eq!(s.take_status().map(|t| t.mac), Some([2, 0, 0, 0, 0, 1]));
    }

    #[test]
    fn join_timeouts_climb_the_tx_power_and_a_drop_does_too_but_a_wrong_passphrase_does_not() {
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 0);
        assert_eq!(s.tx().level(), 34);
        s.joining(&net(b"a"));
        s.failed(202, 0);
        assert_eq!(s.tx().level(), 34, "a refused authentication is not the air");
        s.joining(&net(b"a"));
        s.failed(2, 10);
        assert_eq!(s.tx().level(), 44);
        assert!(s.take_tx_change());
        s.joining(&net(b"a"));
        s.joined(6, -50);
        s.failed(200, 20_000);
        assert_eq!(s.tx().level(), 52, "a link drop while up climbs once");
        assert_eq!(s.take_status().map(|t| t.state), Some(StaState::Retry));
    }

    #[test]
    fn unheard_frames_count_only_while_the_link_is_up_and_an_attempt_without_a_reason_never_climbs() {
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 0);
        s.joining(&net(b"a"));
        s.tx_unheard(10);
        // the attempt's own limit: it may be a wrong passphrase that several access points refuse one after the other
        s.failed(0, 15_000);
        assert_eq!((s.tx().level(), s.tx().ups(), s.take_tx_change()), (34, 0, false));
        s.joining(&net(b"a"));
        s.joined(6, -72);
        let _ = s.take_status();
        s.tx_unheard(20_000);
        assert_eq!(s.tx().level(), 44);
        assert!(s.take_tx_change() && s.take_status().is_some(), "the driver and the host hear of it at once");
    }

    #[test]
    fn a_new_network_starts_the_tx_power_quiet_and_fixed_holds_the_cap() {
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 0);
        s.joining(&net(b"a"));
        s.failed(2, 0);
        assert_eq!(s.tx().level(), 44);
        s.request(Request::Join(net(b"b")), 5);
        assert_eq!(s.tx().level(), 34);
        let mut f = Station::new().with_fixed_tx();
        f.request(Request::Join(net(b"a")), 0);
        f.joining(&net(b"a"));
        f.failed(2, 0);
        assert_eq!(f.tx().level(), 80);
    }

    #[test]
    fn joins_of_two_networks_in_turn_leave_the_radio_its_pauses() {
        let mut s = Station::new();
        let mut attempts = std::vec::Vec::new();
        for now in 0..60_000u32 {
            s.request(Request::Join(net(if now % 2 == 0 { b"a" } else { b"b" })), now);
            match s.next(now) {
                Do::Join(c) => {
                    attempts.push(now);
                    s.joining(&c);
                    s.failed(2, now);
                }
                Do::Leave => s.left(now),
                Do::Idle => {}
            }
        }
        assert!(attempts.windows(2).all(|w| w[1] - w[0] >= PAUSE_MS), "{attempts:?}");
        assert!(attempts.len() > 10, "and it does try: {attempts:?}");
    }

    #[test]
    fn a_leave_and_a_join_of_the_same_network_keep_the_tx_power_its_air_needed() {
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 0);
        s.joining(&net(b"a"));
        s.failed(2, 0);
        assert_eq!(s.tx().level(), 44);
        s.request(Request::Leave, 1);
        s.left(1);
        s.request(Request::Join(net(b"a")), 2);
        assert_eq!(s.tx().level(), 44);
        // another passphrase is still the same air
        s.request(Request::Join(Creds::new(b"a", b"another one").unwrap()), 3);
        assert_eq!(s.tx().level(), 44);
        s.request(Request::Join(net(b"b")), 4);
        assert_eq!(s.tx().level(), 34);
    }

    #[test]
    fn calm_does_not_lower_a_level_a_drop_earned_through_the_station() {
        use crate::txpower::CALM_MS;
        let mut s = Station::new();
        s.request(Request::Join(net(b"a")), 0);
        s.joining(&net(b"a"));
        s.joined(1, -50);
        s.failed(200, 1);
        s.joining(&net(b"a"));
        s.joined(1, -50);
        assert_eq!(s.tx().level(), 44);
        let _ = s.take_tx_change();
        s.tx_tick(-50, 10);
        s.tx_tick(-50, 10 + CALM_MS);
        assert_eq!(s.tx().level(), 44, "the level a drop earned is the floor");
        assert!(!s.take_tx_change());
    }

    #[test]
    fn time_wraps() {
        let mut s = Station::new();
        let t0 = u32::MAX - 100;
        s.request(Request::Join(net(b"a")), t0);
        s.joining(&net(b"a"));
        s.failed(1, t0);
        assert_eq!(s.next(t0.wrapping_add(999)), Do::Idle);
        assert_eq!(s.next(t0.wrapping_add(1_000)), Do::Join(net(b"a")));
    }
}
