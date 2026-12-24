//! The P4's Wi-Fi policy (#871): what the kernel wants of the C6 station and when it gives up. The C6 retries on its own
//! with a backoff (1, 4, 16, then 60 s); the P4 owns the rest. It keeps the wanted state and resends it at every link-up
//! (a C6 that rebooted knows nothing), restarts a radio that could not be brought up on its own backoff, and stops asking
//! for a network whose passphrase keeps failing: a wrong secret is not hammered at 60 s intervals for ever, it is reported
//! as `BadPassphrase` and the radio is told to leave until someone changes the wish. A network that has joined before is not
//! given up like that (#965): its passphrase was right once, and anyone can put up an access point with its name. It is
//! asked again every `AUTH_WAIT_MS`, with the radio off in between.
//!
//! The C6's status does not name the network. After a join of another one (`switched`) an "up" counts only once "joining"
//! or "off" was reported, or the old network's last word would pass for the new one's success (#965); a station that was
//! busy then has to report "off", as its "joining" may be the old network's. The C6 sends only its newest status and
//! says nothing to a JOIN for the network it has, so an "up" that still stands `JOIN_SETTLE_MS` after the JOIN could go
//! out counts as well.
//!
//! Pure: no clock reads (time comes in as a wrapping ms count), no credentials (the kernel holds them and sends the JOIN;
//! this says only when), nothing printed that names a network.
//!
//! IDF reason codes the C6 reports (`wifi::Status::reason`, 0 none): 14 MIC failure, 15 and 204 4-way
//! handshake timeout, 23 802.1X failed, 202 authentication failed, 210 no AP with compatible security are auth-class (the secret
//! or the security mode is wrong); 201 no AP found; 200 beacon timeout, 4 inactivity, 8 left, 34 missed acks, 39 timeout are
//! losses of a link that was up; 203 association failed, 205 connection failed and 2 authentication expired are other failures (2 is a weak
//! uplink the C6's TX power ladder answers, never a reason to stop asking).

use lichen_link::wifi::{JOIN_LIMIT_MS, LEAVE_LIMIT_MS};

/// The station's state as the C6 reports it (`lichen_link::wifi::StaState`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sta {
    Off,
    Joining,
    Up,
    Retry,
    Fault,
}

/// Why the last attempt failed, in the terms a person acts on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FailKind {
    None,
    /// The passphrase or the security mode is wrong.
    Auth,
    /// The network was not heard.
    NoAp,
    /// A link that was up dropped.
    Lost,
    Other,
}

impl FailKind {
    pub const fn name(self) -> &'static str {
        match self {
            FailKind::None => "none",
            FailKind::Auth => "auth",
            FailKind::NoAp => "no_ap",
            FailKind::Lost => "lost",
            FailKind::Other => "other",
        }
    }
}

pub const fn classify(reason: u8) -> FailKind {
    match reason {
        0 => FailKind::None,
        // 2 (authentication expired) is the air, not the secret: the C6's TX power ladder climbs on it (#770), and a
        // wrong passphrase fails the 4-way handshake (15, 204), not the authentication timeout
        14 | 15 | 23 | 202 | 204 | 210 => FailKind::Auth,
        201 => FailKind::NoAp,
        4 | 8 | 34 | 39 | 200 => FailKind::Lost,
        _ => FailKind::Other,
    }
}

/// Consecutive auth-class failures after which a new network's wish is dropped, and a known one's waits.
pub const AUTH_FAILS_MAX: u8 = 5;
/// Backoff before restarting a radio that could not be brought up, per failure in a row (the last repeats).
pub const FAULT_BACKOFF_MS: [u32; 4] = [1_000, 4_000, 16_000, 60_000];

/// How long a known network whose passphrase keeps failing is left alone before the next round of tries.
pub const AUTH_WAIT_MS: u32 = 5 * 60 * 1_000;

/// How long after a JOIN an "up" that nothing contradicted is taken for the new network's: the C6 may still finish the old
/// network's join, and only then leaves it. The last second is for the status on its way.
pub const JOIN_SETTLE_MS: u32 = JOIN_LIMIT_MS + LEAVE_LIMIT_MS + 1_000;

/// What is wanted of the station.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Want {
    Nothing,
    /// A network that never joined with these credentials, as far as anyone knows.
    New,
    /// One that did: it comes from the saved list.
    Known,
}

/// What the kernel does now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Act {
    Nothing,
    /// Send the wanted JOIN.
    Join,
    /// Send LEAVE.
    Leave,
}

/// Why the policy stopped asking.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Halt {
    BadPassphrase,
}

#[derive(Clone, Copy, Debug)]
pub struct Policy {
    wanted: bool,
    /// The wanted network has joined before.
    known: bool,
    /// A known network's passphrase keeps failing: nothing is asked until `retry_at`.
    auth_wait: bool,
    /// Another network was asked for and the C6 has not yet left the old one.
    stale_up: bool,
    /// Only "off" shows that it has: the station was busy when the other network was asked for.
    needs_off: bool,
    /// From then on an "up" that stands counts; set at the first pass at which the JOIN could go out.
    settled_at: Option<u32>,
    /// The state the C6 reported last (`Off` while nothing was).
    sta: Sta,
    /// The wanted network was reported up.
    joined: bool,
    /// The owner switched Wi-Fi off (#952): the wish is kept and not asked for.
    blocked: bool,
    link: bool,
    halted: Option<Halt>,
    auth_streak: u8,
    fault_streak: u8,
    retry_at: Option<u32>,
    last_fails: u16,
    last_kind: FailKind,
}

fn reached(now: u32, t: u32) -> bool {
    now.wrapping_sub(t) < (1 << 31)
}

impl Default for Policy {
    fn default() -> Self {
        Self::new()
    }
}

impl Policy {
    pub const fn new() -> Self {
        Policy {
            wanted: false,
            known: false,
            auth_wait: false,
            stale_up: false,
            needs_off: false,
            settled_at: None,
            sta: Sta::Off,
            joined: false,
            blocked: false,
            link: false,
            halted: None,
            auth_streak: 0,
            fault_streak: 0,
            retry_at: None,
            last_fails: 0,
            last_kind: FailKind::None,
        }
    }

    pub fn halted(&self) -> Option<Halt> {
        self.halted
    }

    /// Whether a known network is left alone for a while because its passphrase keeps failing.
    pub fn auth_waiting(&self) -> bool {
        self.auth_wait
    }

    /// Whether the wanted network has been up since it was asked for.
    pub fn joined(&self) -> bool {
        self.joined
    }

    /// The wish that follows is for another network, or other credentials, than the one before. (The same JOIN again
    /// changes nothing on the C6, so it reports nothing new and there is nothing to wait for.)
    pub fn switched(&mut self) {
        self.stale_up = true;
        self.needs_off = !matches!(self.sta, Sta::Off | Sta::Fault);
        self.settled_at = None;
        self.joined = false;
    }

    /// The kind of the last failure reported (None while nothing failed since the wish changed).
    pub fn last_failure(&self) -> FailKind {
        self.last_kind
    }

    /// The wish changed (a new network, a leave, or a person asking again): every failure count starts over.
    pub fn want(&mut self, want: Want) -> Act {
        let wanted = want != Want::Nothing;
        self.wanted = wanted;
        self.known = want == Want::Known;
        self.halted = None;
        self.auth_wait = false;
        self.auth_streak = 0;
        self.fault_streak = 0;
        self.retry_at = None;
        self.last_kind = FailKind::None;
        match (self.link, wanted && !self.blocked) {
            (false, _) => Act::Nothing,
            (true, true) => Act::Join,
            (true, false) => Act::Leave,
        }
    }

    /// The owner's switch (#952), to be told at every pass: blocked leaves the network and nothing joins; unblocked joins the
    /// wish that was kept. Nothing to do while it does not change.
    pub fn block(&mut self, blocked: bool) -> Act {
        if blocked == self.blocked {
            return Act::Nothing;
        }
        self.blocked = blocked;
        self.settled_at = None;
        self.auth_wait = false;
        self.auth_streak = 0;
        self.fault_streak = 0;
        self.retry_at = None;
        self.last_kind = FailKind::None;
        match (self.link, blocked, self.wanted && self.halted.is_none()) {
            (true, true, _) => Act::Leave,
            (true, false, true) => Act::Join,
            _ => Act::Nothing,
        }
    }

    /// The link to the C6 came up: it may have rebooted, or hold an earlier network, so the wish is sent again whatever was
    /// sent before; a halted wish is a LEAVE.
    pub fn link_up(&mut self) -> Act {
        self.link = true;
        self.auth_wait = false;
        self.last_fails = 0;
        self.fault_streak = 0;
        self.retry_at = None;
        match (self.wanted && !self.blocked, self.halted) {
            (true, None) => Act::Join,
            _ => Act::Leave,
        }
    }

    pub fn link_down(&mut self) {
        self.link = false;
        self.sta = Sta::Off;
        self.settled_at = None;
        self.auth_wait = false;
        self.retry_at = None;
        self.last_fails = 0;
    }

    /// A STATUS from the C6.
    pub fn status(&mut self, state: Sta, reason: u8, fails: u16, now: u32) -> Act {
        let new_failure = fails != self.last_fails && fails != 0;
        self.last_fails = fails;
        self.sta = state;
        if state == Sta::Off || (state == Sta::Joining && !self.needs_off) {
            self.stale_up = false;
        }
        if self.blocked {
            // a station still on a network lost the LEAVE: say it again
            return match state {
                Sta::Joining | Sta::Up | Sta::Retry => Act::Leave,
                Sta::Off | Sta::Fault => Act::Nothing,
            };
        }
        if state == Sta::Up && self.stale_up {
            return Act::Nothing;
        }
        if self.auth_wait {
            return match state {
                // the LEAVE was lost, or is still on its way
                Sta::Joining | Sta::Retry => Act::Leave,
                // it got through after all, with the LEAVE behind it
                Sta::Up => {
                    self.up();
                    Act::Join
                }
                Sta::Off | Sta::Fault => Act::Nothing,
            };
        }
        let kind = classify(reason);
        match state {
            Sta::Up => {
                self.up();
                Act::Nothing
            }
            Sta::Fault if self.wanted && self.halted.is_none() => {
                let wait = FAULT_BACKOFF_MS
                    .get(usize::from(self.fault_streak))
                    .or(FAULT_BACKOFF_MS.last())
                    .copied()
                    .unwrap_or(60_000);
                self.fault_streak = self.fault_streak.saturating_add(1);
                self.retry_at = Some(now.wrapping_add(wait));
                self.last_kind = FailKind::Other;
                Act::Nothing
            }
            Sta::Retry | Sta::Off if new_failure && self.wanted && self.halted.is_none() => {
                self.last_kind = kind;
                if kind == FailKind::Auth {
                    self.auth_streak = self.auth_streak.saturating_add(1);
                    if self.auth_streak >= AUTH_FAILS_MAX && self.known {
                        self.auth_streak = 0;
                        self.auth_wait = true;
                        self.retry_at = Some(now.wrapping_add(AUTH_WAIT_MS));
                        return Act::Leave;
                    }
                    if self.auth_streak >= AUTH_FAILS_MAX {
                        self.halted = Some(Halt::BadPassphrase);
                        self.wanted = false;
                        return Act::Leave;
                    }
                } else {
                    self.auth_streak = 0;
                }
                Act::Nothing
            }
            _ => Act::Nothing,
        }
    }

    fn up(&mut self) {
        self.known = true;
        self.joined = true;
        self.auth_wait = false;
        self.auth_streak = 0;
        self.fault_streak = 0;
        self.retry_at = None;
        self.last_kind = FailKind::None;
    }

    /// Takes a standing "up" for the new network's once the JOIN has had its time.
    fn settle(&mut self, now: u32) {
        if !(self.stale_up && self.link && self.wanted && !self.blocked) {
            return;
        }
        let at = *self.settled_at.get_or_insert(now.wrapping_add(JOIN_SETTLE_MS));
        if self.sta == Sta::Up && reached(now, at) {
            self.stale_up = false;
            self.up();
        }
    }

    /// Called every pass: a radio that could not start, or a known network left alone, is asked again when its time comes.
    pub fn tick(&mut self, now: u32) -> Act {
        self.settle(now);
        match self.retry_at {
            Some(t) if self.link && self.wanted && !self.blocked && reached(now, t) => {
                self.retry_at = None;
                self.auth_wait = false;
                Act::Join
            }
            _ => Act::Nothing,
        }
    }
}

#[cfg(test)]
mod tests;
