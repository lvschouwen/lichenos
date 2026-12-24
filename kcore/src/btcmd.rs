//! The Bluetooth bench words (#873; a `sys-dev` image with the feature `dev-bt`) and what they do to the C6's controller, in order.
//!
//! - `bt start`: ask the C6 for its controller, then reset it and read its version and buffer sizes; the result is a `c6 bt:` line;
//! - `bt info`: the state, what the controller said of itself, the packets that crossed;
//! - `bt stop`: switch the controller off.
//!
//! Nothing here advertises or scans, and the C6 refuses the commands that would.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bt {
    Start,
    Info,
    Stop,
}

pub fn is_bt(line: &str) -> bool {
    matches!(line.split(' ').next(), Some("bt"))
}

/// One line that `is_bt`; the error is the reply's `reason=`.
pub fn parse(line: &str) -> Result<Bt, &'static str> {
    match line {
        "bt start" => Ok(Bt::Start),
        "bt info" => Ok(Bt::Info),
        "bt stop" => Ok(Bt::Stop),
        _ => Err("bad_bt_cmd"),
    }
}

/// How long the C6 may take to answer the switch: its radio thread finishes a join or a scan first.
pub const SWITCH_MS: u32 = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Off,
    /// The C6 was asked for its controller.
    Asked,
    /// The controller is on; reset, version and buffer sizes are under way.
    Starting,
    On,
    /// The C6 was asked to switch it off.
    Stopping,
}

/// What the caller does next. Every one but `None` and `Begin` also ends the talk with the controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    None,
    SwitchOn,
    /// Start talking to the controller.
    Begin,
    SwitchOff,
    /// It is off already.
    End,
}

/// What the C6 says of its controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Said {
    On,
    Off,
    Refused,
}

/// The order of things. After any failure the controller is switched off, so a start always begins with a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Life {
    phase: Phase,
    /// When the phase was entered, in ms (wrapping).
    since: u32,
}

impl Life {
    pub const fn new() -> Life {
        Life { phase: Phase::Off, since: 0 }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    fn go(&mut self, phase: Phase, now: u32, act: Act) -> Act {
        *self = Life { phase, since: now };
        act
    }

    pub fn start(&mut self, now: u32) -> Result<Act, &'static str> {
        match self.phase {
            Phase::Off => Ok(self.go(Phase::Asked, now, Act::SwitchOn)),
            _ => Err("not_off"),
        }
    }

    pub fn stop(&mut self, now: u32) -> Result<Act, &'static str> {
        match self.phase {
            Phase::Off => Err("off"),
            Phase::Stopping => Err("busy"),
            _ => Ok(self.go(Phase::Stopping, now, Act::SwitchOff)),
        }
    }

    pub fn said(&mut self, s: Said, now: u32) -> Act {
        match (self.phase, s) {
            (Phase::Asked, Said::On) => self.go(Phase::Starting, now, Act::Begin),
            // the end of the one before, which the C6 finished first
            (Phase::Asked, Said::Off) => Act::None,
            // an `On` that crossed the switch, or says nothing new
            (_, Said::On) | (Phase::Off, _) => Act::None,
            _ => self.go(Phase::Off, now, Act::End),
        }
    }

    /// The controller has said what it is.
    pub fn started(&mut self, now: u32) {
        if self.phase == Phase::Starting {
            self.go(Phase::On, now, Act::None);
        }
    }

    /// The talk with the controller ended with an error, or nobody may use the radio any more.
    pub fn failed(&mut self, now: u32) -> Act {
        self.stop(now).unwrap_or(Act::None)
    }

    /// The link is gone, and the C6's controller with it.
    pub fn link_down(&mut self, now: u32) -> Act {
        if self.phase == Phase::Off {
            Act::None
        } else {
            self.go(Phase::Off, now, Act::End)
        }
    }

    /// A switch the C6 did not answer.
    pub fn tick(&mut self, now: u32) -> Act {
        if now.wrapping_sub(self.since) < SWITCH_MS {
            return Act::None;
        }
        match self.phase {
            Phase::Asked => self.go(Phase::Stopping, now, Act::SwitchOff),
            Phase::Stopping => self.go(Phase::Off, now, Act::End),
            _ => Act::None,
        }
    }
}

impl Default for Life {
    fn default() -> Self {
        Life::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_words_and_no_arguments() {
        assert_eq!(parse("bt start"), Ok(Bt::Start));
        assert_eq!(parse("bt info"), Ok(Bt::Info));
        assert_eq!(parse("bt stop"), Ok(Bt::Stop));
        for bad in ["bt", "bt ", "bt  start", "bt start now", "bt adv", "bt scan", "btx"] {
            assert_eq!(parse(bad), Err("bad_bt_cmd"), "{bad}");
        }
        assert!(is_bt("bt nonsense") && !is_bt("btx start") && !is_bt("wifi scan"));
    }

    fn on() -> Life {
        let mut l = Life::new();
        assert_eq!(l.start(0), Ok(Act::SwitchOn));
        assert_eq!(l.said(Said::On, 1), Act::Begin);
        l.started(2);
        assert_eq!(l.phase(), Phase::On);
        l
    }

    #[test]
    fn start_and_stop_ten_times() {
        let mut l = Life::new();
        for _ in 0..10 {
            assert_eq!(l.start(0), Ok(Act::SwitchOn));
            assert_eq!(l.start(0), Err("not_off"));
            assert_eq!(l.said(Said::On, 0), Act::Begin);
            l.started(0);
            assert_eq!((l.start(0), l.said(Said::On, 0)), (Err("not_off"), Act::None));
            assert_eq!(l.stop(0), Ok(Act::SwitchOff));
            assert_eq!((l.stop(0), l.start(0)), (Err("busy"), Err("not_off")));
            assert_eq!(l.said(Said::On, 0), Act::None, "said before the switch arrived");
            assert_eq!(l.said(Said::Off, 0), Act::End);
            assert_eq!(l.stop(0), Err("off"));
        }
    }

    #[test]
    fn a_failed_start_switches_the_controller_off_again() {
        let mut l = Life::new();
        l.start(0).unwrap();
        l.said(Said::On, 0);
        assert_eq!(l.failed(0), Act::SwitchOff);
        l.started(0);
        assert_eq!(l.phase(), Phase::Stopping, "a late success changes nothing");
        assert_eq!(l.failed(0), Act::None);
        assert_eq!(on().failed(0), Act::SwitchOff);
        assert_eq!(Life::new().failed(0), Act::None);
    }

    #[test]
    fn a_refusal_and_a_lost_link_end_it() {
        let mut l = Life::new();
        l.start(0).unwrap();
        assert_eq!(l.said(Said::Off, 0), Act::None, "of the controller before");
        assert_eq!(l.said(Said::Refused, 0), Act::End);
        assert_eq!((l.phase(), l.link_down(0)), (Phase::Off, Act::None));
        let mut l = on();
        assert_eq!((l.link_down(0), l.phase()), (Act::End, Phase::Off));
        let mut l = on();
        assert_eq!((l.said(Said::Off, 0), l.phase()), (Act::End, Phase::Off), "the C6 stopped it by itself");
    }

    #[test]
    fn a_c6_that_does_not_answer_is_switched_off_and_then_given_up() {
        let t0 = u32::MAX - 5;
        let mut l = Life::new();
        l.start(t0).unwrap();
        assert_eq!(l.tick(t0.wrapping_add(SWITCH_MS - 1)), Act::None);
        let t1 = t0.wrapping_add(SWITCH_MS);
        assert_eq!((l.tick(t1), l.phase()), (Act::SwitchOff, Phase::Stopping));
        assert_eq!(l.tick(t1.wrapping_add(1)), Act::None);
        assert_eq!((l.tick(t1.wrapping_add(SWITCH_MS)), l.phase()), (Act::End, Phase::Off));
        assert_eq!(on().tick(SWITCH_MS * 3), Act::None);
    }
}
