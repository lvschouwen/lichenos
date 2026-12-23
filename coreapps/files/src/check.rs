//! The card check (#960): what Files knows of it and its words. The fs service runs it and writes only when nothing is
//! wrong; this asks for it, follows it and says how it ended.
use crate::model::FilesError;
use core::fmt::Write;
use lichen_sdk::fs::{InspectState, Inspection};
use lichen_ui::Hue;

/// What the check page shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing was started: what the check does, and the offer.
    Offer,
    /// It runs, so many thousandths done; `stopping` once a stop was asked for.
    Running { permille: u16, stopping: bool },
    /// It ended, or could not be followed any further.
    Over(Outcome),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing is wrong; `closed` when the card was marked "not closed" before.
    Clean {
        closed: bool,
    },
    /// This much is damaged, the first of it with this code.
    Found {
        findings: u32,
        first: u16,
    },
    /// Nothing is wrong, but the mark is still there.
    Kept,
    Stopped,
    Failed,
    /// It never started, or the card or the service went away.
    Refused(FilesError),
}

/// One check, from the offer to its end.
#[derive(Clone, Copy, Debug)]
pub struct Check {
    pub step: Step,
    /// The card was marked "not closed" when the check began.
    unclosed: bool,
}

impl Check {
    pub const fn new() -> Self {
        Check { step: Step::Offer, unclosed: false }
    }
    pub fn running(&self) -> bool {
        matches!(self.step, Step::Running { .. })
    }

    /// The service's answer to a start, a look or a stop.
    pub fn answer(&mut self, r: Result<Inspection, FilesError>, stop: bool) {
        let was = matches!(self.step, Step::Running { stopping: true, .. });
        self.step = match r {
            Err(e) => Step::Over(Outcome::Refused(e)),
            Ok(i) if i.state == InspectState::Running => {
                self.unclosed |= i.unclosed;
                Step::Running { permille: i.permille, stopping: stop || was }
            }
            Ok(i) => Step::Over(self.outcome(&i)),
        };
    }

    fn outcome(&self, i: &Inspection) -> Outcome {
        match i.state {
            // still marked: another write was cut since, so nothing is promised
            InspectState::Clean if i.unclosed => Outcome::Kept,
            InspectState::Clean => Outcome::Clean { closed: self.unclosed },
            InspectState::Found => Outcome::Found { findings: i.findings, first: i.first },
            InspectState::Kept => Outcome::Kept,
            InspectState::Stopped => Outcome::Stopped,
            InspectState::Failed => Outcome::Failed,
            // the service knows of no check on this card: it is another one, or the service began again
            InspectState::None | InspectState::Running => Outcome::Refused(FilesError::Unavailable),
        }
    }
}

impl Default for Check {
    fn default() -> Self {
        Self::new()
    }
}

/// The card's text: a title, up to two lines, and the stripe's colour (blue good, yellow undecided, red damaged; the
/// title says the same, ui-standard 8).
pub struct Words {
    pub hue: Hue,
    pub title: &'static str,
    pub text: Line2,
}

/// Two lines' worth of text.
pub struct Line2 {
    buf: [u8; 128],
    len: usize,
}

impl Line2 {
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl Write for Line2 {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let s = lichen_sdk::system::clip(s, self.buf.len() - self.len);
        self.buf[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
        Ok(())
    }
}

fn say(hue: Hue, title: &'static str, text: &str) -> Words {
    let mut l = Line2 { buf: [0; 128], len: 0 };
    let _ = l.write_str(text);
    Words { hue, title, text: l }
}

/// What a finding's code means (hadris-fat's `Detail`, docs/abi.md), after "The first: ".
pub fn finding(code: u16) -> &'static str {
    match code {
        1..=4 => "the card's description of itself",
        6 => "the two file tables differ",
        7..=9 => "a file's data cannot be followed",
        10 => "a file's size does not match its data",
        11 => "two files share the same data",
        12 => "space that belongs to no file",
        13..=16 | 19 | 20 => "a folder or a name in it",
        18 => "a bad spot on the card",
        _ => "something this version has no name for",
    }
}

/// The words for `step`.
pub fn words(step: Step) -> Words {
    match step {
        Step::Offer => say(
            Hue::Sky,
            "Look for damage",
            "Reads the card's folders and file tables. Your files are not changed. Large cards take a while.",
        ),
        Step::Running { stopping: true, .. } => say(Hue::Sun, "Stopping...", "The check ends after this read."),
        Step::Running { .. } => {
            say(Hue::Sky, "Checking the card", "Leave the card in the badge. Other apps cannot use it until this ends.")
        }
        Step::Over(o) => over(o),
    }
}

fn over(o: Outcome) -> Words {
    match o {
        Outcome::Clean { closed: true } => {
            say(Hue::Sky, "No damage found", "The card is marked as properly closed again.")
        }
        Outcome::Clean { closed: false } => say(Hue::Sky, "No damage found", "The card is in order."),
        Outcome::Found { findings, first } => {
            let mut w = say(Hue::Coral, "Damage found", "");
            let s = if findings == 1 { "" } else { "s" };
            let _ = write!(
                w.text,
                "{findings} problem{s}, first: {}. Copy your files, then repair on a computer.",
                finding(first)
            );
            w
        }
        Outcome::Kept => say(
            Hue::Sun,
            "No damage found",
            "But the card could not be marked as closed. Is it write-protected? Then unlock it and try again.",
        ),
        Outcome::Stopped => say(Hue::Sun, "Stopped", "The check did not finish, so it says nothing about the card."),
        Outcome::Failed => say(
            Hue::Coral,
            "Check not finished",
            "The card was not read to the end, or memory ran out. Close other apps, put the card in again, retry.",
        ),
        Outcome::Refused(e) => say(Hue::Coral, "Check not finished", refused(e)),
    }
}

fn refused(e: FilesError) -> &'static str {
    match e {
        FilesError::Unavailable => "The card was taken out or does not answer. Put it in and try again.",
        FilesError::Busy => "Another app has a file open on the card. Close that app and try again.",
        FilesError::Unsupported => "This card has no part that can be checked here.",
        FilesError::Denied => "The system does not allow it.",
        _ => "The storage service gave no usable answer. Try again.",
    }
}
