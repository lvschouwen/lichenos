//! The install page (#863, #864): the packages on the card, the install's progress, and the trust question. The
//! question has no widget and no key handling here: the kernel answers it from its own key scan (an Enter press at the
//! badge trusts, any other key or 30 s of silence declines), so this page can only show it (option A, fail closed).
use crate::platform::Installer;
use crate::screen::Frame;
use crate::text;
use alloc::vec::Vec;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::pkginstall::{Phase, PkgStatus};
use lichen_sdk::Error;
use lichen_ui::{Key, Rect, Scroll, State, Surface, TextSize, Ui};

const MARGIN: i32 = 36;
const ROW_H: i32 = 48;
pub const HINT: &str = "Enter: install. Back: close.";

/// What the page shows over the list while an install runs.
#[derive(Clone, Copy)]
struct Running {
    id: Line,
    /// The last status read; None until the first read.
    status: Option<PkgStatus>,
}

pub struct InstallScreen<I: Installer> {
    inst: I,
    ui: State,
    scroll: Scroll,
    pkgs: Vec<Line>,
    run: Option<Running>,
    notice: Line,
}

impl<I: Installer> InstallScreen<I> {
    pub fn new(inst: I) -> Self {
        let mut s = InstallScreen {
            inst,
            ui: State::new(),
            scroll: Scroll::default(),
            pkgs: Vec::new(),
            run: None,
            notice: Line::new(),
        };
        s.reload();
        s.adopt();
        s
    }

    /// An install already running for this app (the page was left and opened again, or Start met EBUSY): follow it, so
    /// the question it may be asking is shown here and never goes unseen.
    fn adopt(&mut self) {
        if let Ok(st) = self.inst.status() {
            if matches!(st.phase, Phase::Reading | Phase::Asking | Phase::Writing) {
                self.run = Some(Running { id: Line::new(), status: Some(st) });
            }
        }
    }

    pub fn invalidate(&mut self) {
        self.ui.invalidate();
    }

    pub fn packages(&self) -> &[Line] {
        &self.pkgs
    }

    pub fn notice(&self) -> &str {
        self.notice.as_str()
    }

    /// Whether an install is being followed (the app reads often then).
    pub fn busy(&self) -> bool {
        self.run.is_some()
    }

    /// The question the kernel asks, while it asks.
    pub fn question(&self) -> Option<PkgStatus> {
        self.run.and_then(|r| r.status).filter(|s| s.phase == Phase::Asking)
    }

    fn say(&mut self, what: &str) {
        self.notice = Line::new();
        let _ = self.notice.write_str(what);
    }

    fn reload(&mut self) {
        match self.inst.packages() {
            Ok(p) => self.pkgs = p,
            Err(e) => {
                self.pkgs.clear();
                self.say(text::failure(e));
            }
        }
    }

    fn start(&mut self, index: usize) {
        let Some(id) = self.pkgs.get(index).copied() else { return };
        match self.inst.install(id.as_str()) {
            Ok(()) => {
                self.run = Some(Running { id, status: None });
                self.notice = Line::new();
                self.refresh();
            }
            Err(e) => {
                self.say(text::install_start(e));
                if e == Error::BUSY {
                    self.adopt();
                }
            }
        }
    }

    /// Read the install's state; an ended install is told in the notice and the list returns.
    pub fn refresh(&mut self) {
        let Some(mut run) = self.run else { return };
        let st = match self.inst.status() {
            Ok(s) => s,
            Err(e) => return self.finish(text::failure(e)),
        };
        match st.phase {
            Phase::Done => {
                let mut l = Line::new();
                let _ = if run.id.as_str().is_empty() {
                    write!(l, "Installed.")
                } else {
                    write!(l, "Installed {}.", run.id.as_str())
                };
                self.finish(l.as_str());
                self.reload();
            }
            Phase::Failed => self.finish(text::install_failure(st.reason.as_str())),
            Phase::Idle => self.finish("The install did not start. Try again."),
            _ => {
                run.status = Some(st);
                self.run = Some(run);
                self.ui.invalidate();
            }
        }
    }

    fn finish(&mut self, what: &str) {
        self.run = None;
        self.say(what);
        self.ui = State::new();
        self.ui.invalidate();
    }

    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> Frame {
        if key.is_some() && self.run.is_some() {
            // the kernel has seen this key before we did: it may have answered the question. If that ended the install,
            // the key was the kernel's and is not ours: the page shows what came of it.
            self.refresh();
            if self.run.is_none() {
                return Frame { damage: self.draw_list(s, None), exit: false };
            }
        }
        if self.run.is_some() {
            // Back leaves the page only once the install is past the question (writing): before that the kernel may still
            // ask, and a question that nobody was shown must never be answerable (the page follows it to its end).
            let writing = self.run.and_then(|r| r.status).is_some_and(|st| st.phase == Phase::Writing);
            if key == Some(Key::Back) && writing {
                self.run = None;
                self.say("The install goes on in the background.");
                self.ui = State::new();
                return Frame { damage: self.draw_list(s, None), exit: false };
            }
            return Frame { damage: self.draw_run(s), exit: false };
        }
        if key == Some(Key::Back) {
            return Frame { damage: None, exit: true };
        }
        if key.is_some() {
            self.notice = Line::new();
        }
        Frame { damage: self.draw_list(s, key), exit: false }
    }

    fn draw_list(&mut self, s: &mut Surface, key: Option<Key>) -> Option<Rect> {
        let b = s.bounds();
        let w = b.w - 2 * MARGIN;
        let area = Rect::new(MARGIN, 130, w, (b.h - 130 - 120).max(ROW_H));
        let (pkgs, scroll, notice) = (&self.pkgs, &mut self.scroll, self.notice);
        let out = Ui::frame(s, &mut self.ui, key, |ui| {
            ui.heading(Rect::new(MARGIN, MARGIN, w, 60), "Apps", "Install from the card");
            if pkgs.is_empty() {
                ui.label(Rect::new(MARGIN, 140, w, 24), "No package is on the card.", TextSize::Body, false);
                ui.label(Rect::new(MARGIN, 170, w, 24), "Copy app.pkg to /apps/<name>/ on it.", TextSize::Body, true);
            } else {
                ui.list(area, scroll, 0, pkgs.len(), ROW_H, |ui, i, r| {
                    ui.row(i as u16, r, pkgs[i].as_str(), "app.pkg");
                });
            }
            ui.label(Rect::new(MARGIN, b.h - 90, w, 20), notice.as_str(), TextSize::Body, false);
            ui.label(Rect::new(MARGIN, b.h - 60, w, 20), HINT, TextSize::Body, true);
        });
        if let Some(i) = out.activated.map(usize::from).filter(|&i| i < self.pkgs.len()) {
            self.start(i);
            self.ui.invalidate();
            return if self.run.is_some() { self.draw_run(s) } else { self.draw_list(s, None) };
        }
        out.damage
    }

    /// The install in progress, or the question: labels only, nothing that Enter could act on.
    fn draw_run(&mut self, s: &mut Surface) -> Option<Rect> {
        let b = s.bounds();
        let w = b.w - 2 * MARGIN;
        let Some(run) = self.run else { return None };
        let asking = self.question();
        let lines = asking.map(|q| text::question(&q));
        let phase = run.status.map_or(Phase::Reading, |st| st.phase);
        let out = Ui::frame(s, &mut self.ui, None, |ui| {
            let subject = if asking.is_some() {
                "Trust this publisher?"
            } else if run.id.as_str().is_empty() {
                "Install"
            } else {
                run.id.as_str()
            };
            ui.heading(Rect::new(MARGIN, MARGIN, w, 60), "Apps", subject);
            match &lines {
                Some(l) => {
                    for (i, line) in l.iter().enumerate() {
                        ui.label(
                            Rect::new(MARGIN, 140 + i as i32 * 34, w, 28),
                            line.as_str(),
                            TextSize::Body,
                            i < 4 && i > 0,
                        );
                    }
                }
                None => {
                    let what = if phase == Phase::Writing { "Installing..." } else { "Reading the package..." };
                    ui.label(Rect::new(MARGIN, 140, w, 28), what, TextSize::Body, false);
                }
            }
        });
        out.damage
    }
}
