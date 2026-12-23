//! The P4's Wi-Fi policy (#871): what the kernel wants of the C6 station and when it gives up. The C6 retries on its own
//! with a backoff (1, 4, 16, then 60 s); the P4 owns the rest. It keeps the wanted state and resends it at every link-up
//! (a C6 that rebooted knows nothing), restarts a radio that could not be brought up on its own backoff, and stops asking
//! for a network whose passphrase keeps failing: a wrong secret is not hammered at 60 s intervals for ever, it is reported
//! as `BadPassphrase` and the radio is told to leave until someone changes the wish.
//!
//! Pure: no clock reads (time comes in as a wrapping ms count), no credentials (the kernel holds them and sends the JOIN;
//! this says only when), nothing printed that names a network.
//!
//! IDF reason codes the C6 reports (`wifi::Status::reason`, 0 none): 14 MIC failure, 15 and 204 4-way
//! handshake timeout, 23 802.1X failed, 202 authentication failed, 210 no AP with compatible security are auth-class (the secret
//! or the security mode is wrong); 201 no AP found; 200 beacon timeout, 4 inactivity, 8 left, 34 missed acks, 39 timeout are
//! losses of a link that was up; 203 association failed, 205 connection failed and 2 authentication expired are other failures (2 is a weak
//! uplink the C6's TX power ladder answers, never a reason to stop asking).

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

/// Consecutive auth-class failures after which the wish is dropped.
pub const AUTH_FAILS_MAX: u8 = 5;
/// Backoff before restarting a radio that could not be brought up, per failure in a row (the last repeats).
pub const FAULT_BACKOFF_MS: [u32; 4] = [1_000, 4_000, 16_000, 60_000];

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

    /// The kind of the last failure reported (None while nothing failed since the wish changed).
    pub fn last_failure(&self) -> FailKind {
        self.last_kind
    }

    /// The wish changed (a new network, a leave, or a person asking again): every failure count starts over.
    pub fn want(&mut self, wanted: bool) -> Act {
        self.wanted = wanted;
        self.halted = None;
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
        self.retry_at = None;
        self.last_fails = 0;
    }

    /// A STATUS from the C6.
    pub fn status(&mut self, state: Sta, reason: u8, fails: u16, now: u32) -> Act {
        let new_failure = fails != self.last_fails && fails != 0;
        self.last_fails = fails;
        if self.blocked {
            // a station still on a network lost the LEAVE: say it again
            return match state {
                Sta::Joining | Sta::Up | Sta::Retry => Act::Leave,
                Sta::Off | Sta::Fault => Act::Nothing,
            };
        }
        let kind = classify(reason);
        match state {
            Sta::Up => {
                self.auth_streak = 0;
                self.fault_streak = 0;
                self.retry_at = None;
                self.last_kind = FailKind::None;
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

    /// Called every pass: a radio that could not start is asked again when its backoff is over.
    pub fn tick(&mut self, now: u32) -> Act {
        match self.retry_at {
            Some(t) if self.link && self.wanted && !self.blocked && reached(now, t) => {
                self.retry_at = None;
                Act::Join
            }
            _ => Act::Nothing,
        }
    }
}

#[cfg(test)]
mod tests;
