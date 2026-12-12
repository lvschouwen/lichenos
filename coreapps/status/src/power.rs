//! The Power screen (#859, docs/ui-standard.md R1 heading, R3 an act that is hard to undo asks first, R5 the wait ends
//! in a stated final state and a refusal says why, R6 the hint is pinned and Back clears the question before it leaves,
//! R9 Restart and never Reboot, R10 every key shows something): Restart and Power off, each confirmed by a second Enter
//! within `CONFIRM_MS`. The kernel's own sequence does the work (apps stop, the card is synced, the C6 is held in reset,
//! then deep sleep); this screen only asks, through the system service's POWER op, which answers before it acts.
//!
//! The badge cannot cut its own supply: after a power-off the IP5306 drops the 5 V by itself once the load stays under
//! about 50 mA, which takes up to about 32 s, and on USB power it never does (unplug, then press the power button). The
//! final state says so instead of leaving a dark screen unexplained.
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::system::{PowerOp, System};
use lichen_sdk::{Error, Os};
use lichen_ui::{Hue, Key, Output, Rect, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const BUTTON_H: i32 = 64;
/// How long the question stays open (ui-standard conventions: confirms say they cancel by themselves).
pub const CONFIRM_MS: u32 = 5000;
pub const HINT: &str = "Up and Down: choose. Enter: ask. Enter again: do it. Back: close.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Restart,
    PowerOff,
}

impl Op {
    const fn id(self) -> u16 {
        match self {
            Op::Restart => 0,
            Op::PowerOff => 1,
        }
    }
    const fn verb(self) -> &'static str {
        match self {
            Op::Restart => "restart",
            Op::PowerOff => "power off",
        }
    }
    const fn word(self) -> &'static str {
        match self {
            Op::Restart => "Restart",
            Op::PowerOff => "Power off",
        }
    }
}

/// What the screen asks of the system.
pub trait PowerPort {
    fn restart(&mut self) -> Result<(), Error>;
    fn power_off(&mut self) -> Result<(), Error>;
}

/// The real port: the system service's POWER op (needs `cap::POWER`, which only a system app holds).
pub struct SystemPower<O: Os> {
    system: Option<System<O>>,
}

impl<O: Os> SystemPower<O> {
    pub fn connect(os: O) -> Self {
        SystemPower { system: System::connect(os).ok() }
    }
    fn send(&mut self, op: PowerOp) -> Result<(), Error> {
        self.system.as_mut().ok_or(Error::NODEV)?.power(op)
    }
}

impl<O: Os> PowerPort for SystemPower<O> {
    fn restart(&mut self) -> Result<(), Error> {
        self.send(PowerOp::Reboot)
    }
    fn power_off(&mut self) -> Result<(), Error> {
        self.send(PowerOp::PowerOff)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Choose,
    /// The question is open for `op` until the uptime `until` (ms).
    Confirm {
        op: Op,
        until: u32,
    },
    /// The kernel took it: the final state (the badge goes down next).
    Going(Op),
    Failed(Error),
}

pub struct PowerScreen<P: PowerPort> {
    port: P,
    ui: State,
    phase: Phase,
}

/// What a frame produced for the app loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub damage: Option<Rect>,
    /// Back left the screen.
    pub exit: bool,
}

/// The lines under the buttons (R5: the question, the final state with what to expect, or why it was refused).
pub fn notice(p: View) -> [Line; 3] {
    let mut o = [Line::new(); 3];
    let lines: [&str; 3] = match p {
        View::Choose => ["Restart starts the badge again.", "Power off turns it off after saving the card.", ""],
        View::Asking(op) => match op {
            Op::Restart => ["Restart the badge?", "Apps stop and the card is saved first.", ""],
            Op::PowerOff => ["Power off the badge?", "Apps stop and the card is saved first.", ""],
        },
        View::Going(Op::Restart) => ["Restarting...", "The screen goes dark for a moment.", ""],
        View::Going(Op::PowerOff) => [
            "Powering off...",
            "The badge may stay lit for up to 30 s.",
            "On USB power it stays on: unplug it, then press the power button.",
        ],
        View::Failed(e) => match e {
            Error::BUSY => ["A restart or power-off is already under way.", "", ""],
            Error::PERM => ["The Power screen is not allowed to do this.", "", ""],
            Error::NODEV => ["The system service is not available.", "Nothing was changed.", ""],
            _ => ["The badge did not accept this.", "Nothing was changed. Try again.", ""],
        },
    };
    for (l, t) in o.iter_mut().zip(lines) {
        let _ = l.write_str(t);
    }
    o
}

/// The state of the screen as the notice needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Choose,
    Asking(Op),
    Going(Op),
    Failed(Error),
}

impl<P: PowerPort> PowerScreen<P> {
    pub fn new(port: P) -> Self {
        PowerScreen { port, ui: State::new(), phase: Phase::Choose }
    }

    pub fn invalidate(&mut self) {
        self.ui.invalidate();
    }

    /// The question open for which op, if any.
    pub fn asking(&self) -> Option<Op> {
        match self.phase {
            Phase::Confirm { op, .. } => Some(op),
            _ => None,
        }
    }

    /// Whether the kernel took the request (the badge is going down).
    pub fn going(&self) -> Option<Op> {
        match self.phase {
            Phase::Going(op) => Some(op),
            _ => None,
        }
    }

    /// The question ends by itself (the app's timer calls this with the uptime in ms).
    pub fn tick(&mut self, now: u32) {
        if let Phase::Confirm { until, .. } = self.phase {
            if now.wrapping_sub(until) < u32::MAX / 2 {
                self.phase = Phase::Choose;
            }
        }
    }

    fn view(&self) -> View {
        match self.phase {
            Phase::Choose => View::Choose,
            Phase::Confirm { op, .. } => View::Asking(op),
            Phase::Going(op) => View::Going(op),
            Phase::Failed(e) => View::Failed(e),
        }
    }

    fn label(&self, op: Op, now: u32) -> Line {
        let mut l = Line::new();
        match self.phase {
            Phase::Confirm { op: asked, until } if asked == op => {
                let left = until.saturating_sub(now).div_ceil(1000);
                let _ = write!(l, "Press Enter again to {} ({left} s)", op.verb());
            }
            _ => {
                let _ = l.write_str(op.word());
            }
        }
        l
    }

    fn ask(&mut self, op: Op, now: u32) {
        self.phase = match self.phase {
            Phase::Confirm { op: asked, .. } if asked == op => {
                let r = match op {
                    Op::Restart => self.port.restart(),
                    Op::PowerOff => self.port.power_off(),
                };
                match r {
                    Ok(()) => Phase::Going(op),
                    Err(e) => Phase::Failed(e),
                }
            }
            _ => Phase::Confirm { op, until: now.saturating_add(CONFIRM_MS) },
        };
    }

    /// One frame at uptime `now` (ms). Back clears an open question or a refusal first and leaves only when there is
    /// nothing to clear (R6).
    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>, now: u32) -> Frame {
        let mut ui_key = key;
        let mut exit = false;
        if key == Some(Key::Back) && !matches!(self.phase, Phase::Choose | Phase::Going(_)) {
            self.phase = Phase::Choose;
            ui_key = None;
        } else if key == Some(Key::Back) {
            exit = true;
            ui_key = None;
        } else if matches!(key, Some(k) if k != Key::Enter) && !matches!(self.phase, Phase::Going(_)) {
            // moving away from the question cancels it; a refusal ends with the next key (R5)
            self.phase = Phase::Choose;
        }
        // once the kernel took it nothing more can be asked
        let going = matches!(self.phase, Phase::Going(_));
        if going && key == Some(Key::Enter) {
            ui_key = None;
        }
        let b = s.bounds();
        let (restart, off) = (self.label(Op::Restart, now), self.label(Op::PowerOff, now));
        let lines = notice(self.view());
        let asking = self.asking();
        let out: Output = Ui::frame(s, &mut self.ui, ui_key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), "Lichen OS", "Power");
            let w = b.w - 2 * MARGIN;
            let hue = |op| if asking == Some(op) { Hue::Coral } else { Hue::Sky };
            ui.button(Op::Restart.id(), Rect::new(MARGIN, 140, w, BUTTON_H), restart.as_str(), hue(Op::Restart));
            ui.button(
                Op::PowerOff.id(),
                Rect::new(MARGIN, 140 + BUTTON_H + 16, w, BUTTON_H),
                off.as_str(),
                hue(Op::PowerOff),
            );
            for (i, l) in lines.iter().enumerate() {
                ui.label(Rect::new(MARGIN, 330 + i as i32 * 28, w, 24), l.as_str(), TextSize::Body, i > 0);
            }
            ui.label(Rect::new(MARGIN, b.h - 60, w, 20), HINT, TextSize::Body, true);
        });
        match out.activated {
            Some(0) => self.ask(Op::Restart, now),
            Some(1) => self.ask(Op::PowerOff, now),
            _ => {}
        }
        if out.activated.is_some() {
            self.ui.invalidate();
        }
        Frame { damage: out.damage, exit }
    }
}
