//! The Wi-Fi TX power ladder (#770): the station starts quiet and climbs only on
//! evidence that the air needs more. Pure policy, no driver calls and no clock reads (time is a wrapping ms count).
//!
//! Levels are the C6 driver's real steps in its 0.25 dBm unit (the `esp_wifi_set_max_tx_power` header table: a set value
//! between two steps behaves as the lower one), so one rung is one real change. Start and floor 8.5 dBm, hard cap 20 dBm
//! (the EU 2.4 GHz limit, country NL); nothing is stored across a reboot.
//!
//! The owner decided (2026-12-17): the start level, the cap, climbing only on evidence, back to the start after a full failed
//! round, nothing stored. The rest is this module's own detail, also that the level belongs to the network's name: a LEAVE and
//! a JOIN of the same network keep it (#638), another network starts quiet.
//!
//! Up, one rung at a time:
//! - a join attempt that fails with an authentication or association timeout from an access point we can hear
//!   ([`climbs_on`]); an absent network, a failed 4-way handshake, a refused passphrase, a DHCP failure or the attempt's own
//!   limit, which gives no reason, never do;
//! - a link drop while up (the driver's own beacon-timeout and missing-ack reasons are the evidence that our frames fail);
//! - frames that the access point does not acknowledge while the link stays up ([`Unheard`]). A badge can hear its access
//!   point well without being heard, and then the beacons keep the link up: at -72 dBm and 8.5 dBm a transfer stood still for
//!   ten seconds and more, 6 times in 12 minutes.
//!
//! RSSI alone never steps up.
//!
//! A full failed round (a climbing failure at the cap) starts the next round at the start level again. Down, one rung:
//! after [`CALM_MS`] with the signal at least [`SPARE_DB`] above [`USABLE_DBM`], never below the level a join needed.
//! The floor rises with every level a join needed or a drop earned and resets only for another network or after a full
//! failed round. The rungs of unheard frames are lent: they never raise the floor, so ten strong minutes give each of them back,
//! also when the link dropped in between (an access point that restarts takes every frame of its last seconds with it).
//! A [`Ladder::fixed`] ladder never moves (the bench build that runs the first join row at 20 dBm).

/// The driver's levels (0.25 dBm): 2, 5, 7, 8.5, 11, 13, 14, 15, 16.5, 18 and 20 dBm.
pub const LEVELS: [i8; 11] = [8, 20, 28, 34, 44, 52, 56, 60, 66, 72, 80];
/// The hard cap in 0.25 dBm (20 dBm).
pub const MAX_LEVEL: i8 = 80;
/// The start and floor rung: 8.5 dBm.
pub const START: usize = 3;
/// The cap rung: 20 dBm.
pub const CAP: usize = 10;
/// How long the link must have spare signal before one rung comes off.
pub const CALM_MS: u32 = 10 * 60 * 1000;
/// After a rung for unheard frames, how long until the next one: frames of the old level are still under way, and a driver whose
/// access point is gone gives up one frame after the other until it says so.
pub const SETTLE_MS: u32 = 2_000;
/// The RSSI (dBm) below which an uplink at the lowest levels is not trusted: the reference for the spare margin.
pub const USABLE_DBM: i8 = -75;
/// The spare margin (dB) over [`USABLE_DBM`] that counts as calm.
pub const SPARE_DB: i8 = 6;

/// Why the level last changed (the status line's `why`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Why {
    /// Nothing has changed since the start.
    Start,
    /// A join attempt timed out in authentication or association.
    JoinTimeout,
    /// The link dropped.
    LinkDrop,
    /// A full failed round: back to the start level.
    Round,
    /// The link was calm for [`CALM_MS`].
    Calm,
    /// The access point did not acknowledge what the station sent ([`Unheard`]).
    Unheard,
}

impl Why {
    pub const fn name(self) -> &'static str {
        match self {
            Why::Start => "start",
            Why::JoinTimeout => "join-timeout",
            Why::LinkDrop => "link-drop",
            Why::Round => "round",
            Why::Calm => "calm",
            Why::Unheard => "unheard",
        }
    }
}

/// A join failure that asks for more power: authentication expired (2) and association timeout (4, ESP-IDF reports an
/// association that timed out as "disassociated due to inactivity"). The AP's refusals (39, 203, 202), an absent network
/// (201), a failed 4-way handshake (15, 204) and a MIC failure (14) say the air is not the problem. The kernel's
/// `reason_code` maps the driver's `AuthenticationExpired` to 2 and `DisassociatedDueToInactivity` to 4.
pub const fn climbs_on(reason: u16) -> bool {
    matches!(reason, 2 | 4)
}

/// Whether the access point hears this station, from what becomes of each frame: the radio repeats it by itself, and then says
/// acknowledged or given up (a broadcast, which nobody acknowledges, counts as acknowledged). A given-up frame weighs as much
/// as eight good ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unheard(u8);

impl Unheard {
    const GIVEN_UP: u8 = 8;
    /// Two in a row, also with one good frame between them. A stalled transfer repeats its frame after 1, 3 and 7 seconds.
    const ENOUGH: u8 = 2 * Self::GIVEN_UP - 1;

    pub const fn new() -> Self {
        Unheard(0)
    }

    /// The count as a plain number, for a cell that the driver's callback can write, and back.
    pub const fn from_raw(raw: u8) -> Self {
        Unheard(raw)
    }
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// One frame is done. True: more power is needed. That is the second given up in a row and every one that follows it, or
    /// more than one in nine over a longer time.
    #[must_use]
    pub const fn frame(self, acked: bool) -> (Self, bool) {
        if acked {
            return (Unheard(self.0.saturating_sub(1)), false);
        }
        let n = self.0.saturating_add(Self::GIVEN_UP);
        if n >= Self::ENOUGH { (Unheard(Self::ENOUGH - Self::GIVEN_UP), true) } else { (Unheard(n), false) }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Ladder {
    idx: usize,
    /// The lowest rung a step down may reach: the level a join needed.
    floor: usize,
    fixed: bool,
    /// How many of the rungs came from unheard frames, and when the last of them did.
    lent: usize,
    lent_at: Option<u32>,
    /// The climbs in the current round (reset by a join or a restart round).
    climbed: bool,
    calm_since: Option<u32>,
    ups: u16,
    downs: u16,
    why: Why,
    changed: bool,
}

impl Ladder {
    pub const fn new() -> Ladder {
        Ladder {
            idx: START,
            floor: START,
            fixed: false,
            lent: 0,
            lent_at: None,
            climbed: false,
            calm_since: None,
            ups: 0,
            downs: 0,
            why: Why::Start,
            changed: false,
        }
    }

    /// A ladder that holds the cap and never moves.
    pub const fn fixed() -> Ladder {
        let mut l = Ladder::new();
        l.idx = CAP;
        l.floor = CAP;
        l.fixed = true;
        l
    }

    /// The level to set before the next join attempt or now, in 0.25 dBm.
    pub fn level(&self) -> i8 {
        LEVELS.get(self.idx).copied().unwrap_or(MAX_LEVEL)
    }

    pub fn ups(&self) -> u16 {
        self.ups
    }

    pub fn downs(&self) -> u16 {
        self.downs
    }

    pub fn why(&self) -> Why {
        self.why
    }

    /// Whether the level changed and the change is not yet taken (a peek).
    pub fn changed(&self) -> bool {
        self.changed
    }

    /// True once after any change of the level (the radio thread applies it and reports).
    pub fn take_changed(&mut self) -> bool {
        core::mem::take(&mut self.changed)
    }

    /// Another network: the next join starts from the start level.
    pub fn reset(&mut self) {
        if !self.fixed && self.idx != START {
            self.idx = START;
            self.changed = true;
        }
        self.floor = if self.fixed { CAP } else { START };
        self.lent = 0;
        self.lent_at = None;
        self.climbed = false;
        self.calm_since = None;
    }

    /// A join attempt failed with the driver's `reason` (while not up).
    pub fn join_failed(&mut self, reason: u16) {
        if self.fixed || !climbs_on(reason) {
            return;
        }
        if self.idx >= CAP {
            // a full round at every rung failed: the next round starts quiet again
            self.idx = START;
            self.floor = START;
            self.lent = 0;
            self.climbed = false;
            self.why = Why::Round;
            self.changed = true;
        } else {
            self.step_up(Why::JoinTimeout);
            self.climbed = true;
        }
    }

    /// An attempt succeeded: a level that needed climbing is the floor, without the rungs that are lent.
    pub fn joined(&mut self) {
        if self.climbed {
            self.floor = self.floor.max(self.idx.saturating_sub(self.lent));
            self.climbed = false;
        }
        // the calm clock starts with the first spare reading
        self.calm_since = None;
    }

    /// An up link dropped: more power for the next join.
    pub fn link_dropped(&mut self) {
        self.calm_since = None;
        if !self.fixed && self.idx < CAP {
            self.step_up(Why::LinkDrop);
        } else {
            // at the cap the drop keeps one of the lent rungs
            self.lent = self.lent.saturating_sub(1);
        }
        // the owner's rule: a level a drop earned is a floor for the rest of the association, like one a join needed
        self.floor = self.floor.max(self.idx.saturating_sub(self.lent));
    }

    /// The access point does not acknowledge what this station sends ([`Unheard`]): one rung, at most every [`SETTLE_MS`], and
    /// only lent.
    pub fn unheard(&mut self, now: u32) {
        self.calm_since = None;
        if self.fixed || self.idx >= CAP || self.lent_at.is_some_and(|t| now.wrapping_sub(t) < SETTLE_MS) {
            return;
        }
        self.step_up(Why::Unheard);
        self.lent = self.lent.saturating_add(1);
        self.lent_at = Some(now);
    }

    /// A signal reading while up: after [`CALM_MS`] of spare signal, one rung comes off (not below the floor).
    pub fn rssi(&mut self, rssi: i8, now: u32) {
        let spare = rssi >= USABLE_DBM.saturating_add(SPARE_DB);
        let Some(since) = self.calm_since else {
            self.calm_since = spare.then_some(now);
            return;
        };
        if !spare {
            self.calm_since = None;
        } else if now.wrapping_sub(since) >= CALM_MS {
            self.calm_since = Some(now);
            if !self.fixed && self.idx > self.floor {
                self.idx = self.idx.saturating_sub(1);
                self.lent = self.lent.saturating_sub(1);
                self.downs = self.downs.saturating_add(1);
                self.why = Why::Calm;
                self.changed = true;
            }
        }
    }

    fn step_up(&mut self, why: Why) {
        self.idx = self.idx.saturating_add(1).min(CAP);
        self.ups = self.ups.saturating_add(1);
        self.why = why;
        self.changed = true;
    }
}

impl Default for Ladder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_starts_at_8_5_dbm_and_the_table_is_the_drivers() {
        let l = Ladder::new();
        assert_eq!(l.level(), 34);
        assert_eq!(LEVELS[CAP], 80, "the cap is 20 dBm");
        assert!(LEVELS.windows(2).all(|w| w[0] < w[1]));
    }

    /// How many times `frames` (true: acknowledged) ask for more power.
    fn asks(frames: impl IntoIterator<Item = bool>) -> usize {
        let mut u = Unheard::new();
        let mut n = 0;
        for f in frames {
            let more;
            (u, more) = Unheard::from_raw(u.raw()).frame(f);
            n += usize::from(more);
        }
        n
    }

    #[test]
    fn frames_that_nobody_acknowledges_ask_for_power_and_a_lossy_hour_does_not() {
        assert_eq!(asks([false]), 0);
        assert_eq!(asks([false, false]), 1);
        assert_eq!(asks([false; 6]), 5, "each one after the first");
        // a stalled transfer: a broadcast in between does not hide it
        assert_eq!(asks([false, true, false]), 1);
        assert_eq!(asks([false, true, true, false]), 0);
        assert_eq!(asks([false, true, true, false, false]), 1);
        // one lost in twenty is an ordinary evening on 2.4 GHz, one in five is a link that does not work
        assert_eq!(asks((0..2000).map(|i| i % 20 != 0)), 0);
        assert!(asks((0..100).map(|i| i % 5 != 0)) >= 8);
        assert_eq!(asks((0..10_000).map(|_| true)), 0);
    }

    #[test]
    fn unheard_frames_climb_rung_by_rung_to_the_cap_and_calm_takes_them_back() {
        let mut l = Ladder::new();
        l.joined();
        let mut t = u32::MAX - 3_000;
        l.unheard(t);
        assert_eq!((l.level(), l.ups(), l.why(), l.take_changed()), (44, 1, Why::Unheard, true), "11 dBm");
        l.unheard(t.wrapping_add(SETTLE_MS - 1));
        assert_eq!((l.level(), l.changed()), (44, false), "the frames of the old level still come back");
        for want in [52, 56, 60, 66, 72, 80, 80] {
            t = t.wrapping_add(SETTLE_MS);
            l.unheard(t);
            assert_eq!(l.level(), want);
        }
        assert_eq!(l.ups(), 7, "at the cap nothing changes any more");
        assert!(l.take_changed() && !l.take_changed());
        // strong for ten minutes: one rung comes off, and so on down to the start
        assert_eq!(calm(&mut l, 8), [72, 66, 60, 56, 52, 44, 34, 34]);
        // the build that holds the cap never moves
        let mut f = Ladder::fixed();
        f.unheard(0);
        assert_eq!((f.level(), f.changed()), (80, false));
    }

    /// The level after each of `n` calm spells of ten minutes.
    fn calm(l: &mut Ladder, n: usize) -> std::vec::Vec<i8> {
        let mut now = 0;
        let mut spell = || {
            for _ in 0..=CALM_MS / 5_000 {
                l.rssi(USABLE_DBM + SPARE_DB, now);
                now += 5_000;
            }
            l.level()
        };
        (0..n).map(|_| spell()).collect()
    }

    /// An access point that restarts, or a badge that is carried away, in the middle of a transfer: every frame is given up,
    /// five a second, until the driver sees after `ms` that the link is gone. The next join works after `timeouts` that do not.
    fn gone_during_traffic(l: &mut Ladder, ms: u32, timeouts: usize) {
        l.joined();
        for now in (0..ms).step_by(200) {
            l.unheard(now);
        }
        l.link_dropped();
        (0..timeouts).for_each(|_| l.join_failed(4));
        l.joined();
    }

    #[test]
    fn the_frames_before_a_drop_raise_the_level_for_a_while_and_not_the_floor() {
        // a drop by itself earns one rung, which stays
        let mut l = Ladder::new();
        l.joined();
        l.link_dropped();
        l.joined();
        assert_eq!(calm(&mut l, 2), [44, 44]);
        // six seconds of frames for nothing: three rungs lent, the drop's one on top
        let mut l = Ladder::new();
        gone_during_traffic(&mut l, 6_000, 0);
        assert_eq!((l.level(), l.ups()), (60, 4));
        assert_eq!(calm(&mut l, 5), [56, 52, 44, 44, 44], "back to what the drop alone earns");
        // the same with every rung lent
        let mut l = Ladder::new();
        gone_during_traffic(&mut l, 60_000, 0);
        assert_eq!(l.level(), 80);
        assert_eq!(calm(&mut l, 8), [72, 66, 60, 56, 52, 44, 44, 44]);
        // the access point needs a moment more, and the first join of the badge times out: that rung stays, the lent ones go
        for (timeouts, levels) in [(1, [60, 56, 52, 52]), (2, [66, 60, 56, 56])] {
            let mut l = Ladder::new();
            gone_during_traffic(&mut l, 6_000, timeouts);
            assert_eq!(calm(&mut l, 4), levels, "{timeouts} timeouts");
        }
    }

    #[test]
    fn only_a_timeout_from_an_audible_ap_climbs() {
        for r in [201, 15, 204, 202, 14, 0, 1, 200, 6, 39, 203, 210] {
            let mut l = Ladder::new();
            l.join_failed(r);
            assert_eq!(l.level(), 34, "reason {r}");
        }
        for r in [2, 4] {
            let mut l = Ladder::new();
            l.join_failed(r);
            assert_eq!(l.level(), 44, "reason {r}");
            assert_eq!(l.why(), Why::JoinTimeout);
        }
    }

    #[test]
    fn exactly_two_reason_codes_climb() {
        let all: std::vec::Vec<u16> = (0..=300u16).filter(|r| climbs_on(*r)).collect();
        assert_eq!(
            all,
            [2, 4],
            "the kernel's reason_code gives 2 for AuthenticationExpired, 4 for an association timeout"
        );
    }

    #[test]
    fn a_full_failed_round_restarts_at_the_start_level() {
        let mut l = Ladder::new();
        for _ in START..CAP {
            l.join_failed(2);
        }
        assert_eq!(l.level(), 80);
        l.join_failed(2);
        assert_eq!((l.level(), l.why()), (34, Why::Round));
    }

    #[test]
    fn a_drop_climbs_one_rung_and_rssi_alone_never_does() {
        let mut l = Ladder::new();
        l.joined();
        l.rssi(-90, 1_000);
        l.rssi(-95, 700_000);
        assert_eq!(l.level(), 34);
        l.link_dropped();
        assert_eq!((l.level(), l.why(), l.ups()), (44, Why::LinkDrop, 1));
    }

    #[test]
    fn calm_steps_down_after_ten_minutes_but_never_below_the_level_a_join_needed() {
        let mut l = Ladder::new();
        l.join_failed(2);
        l.join_failed(2);
        assert_eq!(l.level(), 52);
        l.joined();
        l.rssi(-50, 0);
        l.rssi(-50, CALM_MS);
        assert_eq!((l.level(), l.downs()), (52, 0), "52 is the level the join needed");
    }

    #[test]
    fn a_level_a_drop_earned_is_the_floor_so_calm_does_not_take_it_back() {
        let mut l = Ladder::new();
        l.joined();
        l.link_dropped();
        assert_eq!(l.level(), 44);
        l.joined();
        l.rssi(-50, 0);
        l.rssi(-50, CALM_MS);
        l.rssi(-50, CALM_MS * 3);
        assert_eq!((l.level(), l.downs()), (44, 0));
        l.reset();
        assert_eq!(l.level(), 34, "a leave or a new network forgets it");
    }

    #[test]
    fn a_weak_reading_restarts_the_calm_clock() {
        let mut l = Ladder::new();
        l.joined();
        l.floor = 0;
        l.idx = 5;
        l.rssi(-50, 1);
        l.rssi(-72, CALM_MS - 1);
        l.rssi(-50, CALM_MS);
        l.rssi(-50, CALM_MS * 2 - 1);
        assert_eq!(l.level(), 52, "the clock restarted at the weak reading");
        l.rssi(-50, CALM_MS * 2);
        assert_eq!(l.level(), 44);
    }

    #[test]
    fn a_new_network_starts_quiet_and_fixed_never_moves() {
        let mut l = Ladder::new();
        l.link_dropped();
        l.reset();
        assert_eq!(l.level(), 34);
        let mut f = Ladder::fixed();
        f.join_failed(2);
        f.link_dropped();
        f.reset();
        f.rssi(-40, 0);
        f.rssi(-40, CALM_MS * 3);
        assert_eq!(f.level(), 80);
        assert_eq!((f.ups(), f.downs()), (0, 0));
    }
}
