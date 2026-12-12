//! The Updater screen (docs/ui-standard.md R1 heading, R3 values always visible and a destructive cancel asks first,
//! R5 progress that ends in a final state and a failure with its reason, R6 hint pinned, R9 Restart, R11 empty states
//! explain): a heading, the status rows, two notice lines, one action button and a hint. Up and Down move, Enter acts,
//! Back closes (`Output::back`) and never cancels a running update.
use crate::platform::Platform;
use crate::text;
use lichen_home::home::Line;
use lichen_sdk::updater::{Phase, UpdaterStatus};
use lichen_ui::{Hue, Key, Output, Rect, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const ROW_H: i32 = 44;
const TOP: i32 = 130;
/// The widget id of the action button; the rows are 0..ROWS.
const ACTION: u16 = 20;
/// The button that opens the installed apps page (`lichen_appmgr`, hosted by this app).
const APPS: u16 = 21;
const ROWS: usize = 6;
const LABELS: [&str; ROWS] = ["Running", "This start", "Other slot", "Next start", "C6 software", "Update"];
pub const HINT: &str = "Up and Down: choose. Enter: do it. Back: close.";

/// What the action button does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Install,
    Cancel,
    Restart,
}

impl Action {
    pub fn label(self, confirming: bool) -> &'static str {
        match (self, confirming) {
            (Action::Install, _) => "Install update from the SD card",
            (Action::Cancel, false) => "Cancel the update",
            (Action::Cancel, true) => "Press Enter again to cancel",
            (Action::Restart, _) => "Restart now",
        }
    }
}

/// The action for a status (None: the service did not answer).
pub fn action_for(st: &UpdaterStatus) -> Action {
    match st.phase {
        Phase::Idle | Phase::Failed => Action::Install,
        Phase::Staged => Action::Restart,
        Phase::Manifest | Phase::Writing | Phase::Verifying | Phase::Pairing => Action::Cancel,
    }
}

pub struct Updater<P: Platform> {
    platform: P,
    ui: State,
    status: Option<UpdaterStatus>,
    /// A refusal of the last thing asked (it ends with the next key, R5).
    refusal: Option<[Line; 2]>,
    /// Cancel was pressed once: the next Enter confirms (R3).
    confirming: bool,
    /// Enter was pressed on Installed apps (`take_apps`).
    apps: bool,
}

impl<P: Platform> Updater<P> {
    pub fn new(mut platform: P) -> Self {
        let status = platform.status();
        Updater { platform, ui: State::new(), status, refusal: None, confirming: false, apps: false }
    }

    /// Reads the update again (the caller's timer).
    pub fn refresh(&mut self) {
        self.status = self.platform.status();
        if self.status.is_some_and(|s| action_for(&s) != Action::Cancel) {
            self.confirming = false;
        }
    }

    /// The surface was drawn over by someone else.
    pub fn invalidate(&mut self) {
        self.ui.invalidate();
    }

    pub fn status(&self) -> Option<&UpdaterStatus> {
        self.status.as_ref()
    }

    /// Whether Installed apps was opened since the last call (once; the app shows the page, Back returns here).
    pub fn take_apps(&mut self) -> bool {
        core::mem::take(&mut self.apps)
    }

    /// Whether the update is running, so the caller reads it often (a second, not a minute).
    pub fn busy(&self) -> bool {
        self.status.is_some_and(|s| action_for(&s) == Action::Cancel)
    }

    /// The action button's act. Returns the refusal lines when the badge did not take it.
    fn act(&mut self) {
        let Some(st) = self.status else { return };
        let r = match action_for(&st) {
            Action::Install => self.platform.install(),
            Action::Restart => self.platform.restart(),
            Action::Cancel if !self.confirming => {
                self.confirming = true;
                return;
            }
            Action::Cancel => {
                self.confirming = false;
                self.platform.abort()
            }
        };
        self.refusal = r.err().map(text::refusal);
        self.status = self.platform.status();
    }

    fn rows(st: Option<&UpdaterStatus>) -> [Line; ROWS] {
        let mut v = [Line::new(); ROWS];
        let na = |l: &mut Line| {
            let _ = core::fmt::Write::write_str(l, "unavailable");
        };
        match st {
            None => v.iter_mut().for_each(na),
            Some(s) => {
                v[0] = text::running(s);
                let _ = core::fmt::Write::write_str(&mut v[1], text::state_name(s.running));
                let _ = core::fmt::Write::write_str(&mut v[2], text::state_name(s.other));
                v[3] = text::next_start(s);
                v[4] = text::c6_pair(s);
                v[5] = text::update(s);
            }
        }
        v
    }

    fn notice(&self) -> [Line; 2] {
        if let Some(r) = self.refusal {
            return r;
        }
        match &self.status {
            Some(s) => text::notice(s),
            None => {
                let mut o = [Line::new(); 2];
                let _ = core::fmt::Write::write_str(&mut o[0], "The update service is not available.");
                let _ = core::fmt::Write::write_str(&mut o[1], "Nothing here can be changed right now.");
                o
            }
        }
    }

    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> Output {
        // a refusal and a pending cancel end with the next key that is not the one that made them (R5, R3)
        if let Some(k) = key {
            if k != Key::Enter {
                self.refusal = None;
                self.confirming = false;
            }
        }
        let b = s.bounds();
        let rows = Self::rows(self.status.as_ref());
        let notice = self.notice();
        let action = self.status.as_ref().map(|st| action_for(st).label(self.confirming));
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, b.w - 2 * MARGIN, 60), "Lichen OS", "Updater");
            for (i, l) in LABELS.iter().enumerate() {
                let r = Rect::new(MARGIN, TOP + i as i32 * ROW_H, b.w - 2 * MARGIN, ROW_H - 4);
                ui.row(i as u16, r, l, rows[i].as_str());
            }
            let y = TOP + ROWS as i32 * ROW_H + 8;
            ui.label(Rect::new(MARGIN, y, b.w - 2 * MARGIN, 24), notice[0].as_str(), TextSize::Body, false);
            ui.label(Rect::new(MARGIN, y + 26, b.w - 2 * MARGIN, 24), notice[1].as_str(), TextSize::Body, true);
            if let Some(label) = action {
                let hue = if label.starts_with("Cancel") || label.starts_with("Press") { Hue::Coral } else { Hue::Sky };
                ui.button(ACTION, Rect::new(MARGIN, y + 64, b.w - 2 * MARGIN, 56), label, hue);
            }
            ui.button(APPS, Rect::new(MARGIN, y + 136, b.w - 2 * MARGIN, 56), "Installed apps", Hue::Sky);
            ui.label(Rect::new(MARGIN, b.h - 60, b.w - 2 * MARGIN, 20), HINT, TextSize::Body, true);
        });
        self.apps |= out.activated == Some(APPS);
        if out.activated == Some(ACTION) {
            self.act();
            self.ui.invalidate();
        }
        out
    }
}
