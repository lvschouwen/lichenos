//! The install page (#863, #864): the packages on the card, the install's progress, and the trust question. The
//! question has no widget and no key handling here: the kernel answers it from its own key scan (an Enter press at the
//! badge trusts, any other key or 30 s of silence declines), so this page can only show it (option A, fail closed).
use crate::browse::{say, Browse, Detail, Items, Meta, DETAIL_LINES};
use crate::platform::Installer;
use crate::rights;
use crate::screen::Frame;
use crate::text;
use crate::view::{self, DetailSpec};
use alloc::vec::Vec;
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::pkginstall::{Phase, PkgStatus, Question};
use lichen_sdk::Error;
use lichen_ui::{Key, Rect, State, Surface};

pub const HINT: &str = "Enter: install. Back: close.";

/// What the page shows over the list while an install runs.
#[derive(Clone, Copy)]
struct Running {
    id: Line,
    /// The app was installed when the install started: it ends as an update.
    update: bool,
    /// The last status read; None until the first read.
    status: Option<PkgStatus>,
    /// The question it has put, kept past its answer: it says what a "no" left behind.
    asked: Option<Question>,
}

impl Running {
    fn read(&mut self, st: PkgStatus) {
        if st.phase == Phase::Asking {
            self.asked = Some(st.question);
        }
        self.status = Some(st);
    }
}

/// The packages on the card, as list rows that act at once (Enter starts that install).
struct Packages<I: Installer> {
    inst: I,
    pkgs: Vec<Line>,
    /// The act's outcome for the page: the id that started, or that another install already runs.
    started: Option<(Line, bool)>,
    busy: bool,
}

impl<I: Installer> Items for Packages<I> {
    fn meta(&self) -> Meta {
        Meta {
            kind: "Apps",
            subject: "Install from the card",
            detail_kind: "",
            empty: ["No package is on the card.", "Copy app.pkg to /apps/<name>/ on it."],
            aux: "",
            hint: HINT,
            detail_hint: "",
            act: "",
            confirm: "",
            direct: true,
        }
    }
    fn reload(&mut self) -> Result<(), &'static str> {
        self.pkgs = self.inst.packages().map_err(text::failure).inspect_err(|_| self.pkgs.clear())?;
        Ok(())
    }
    fn count(&self) -> usize {
        self.pkgs.len()
    }
    fn row(&self, i: usize) -> (Line, Line) {
        let mut v = Line::new();
        let _ = v.write_str("app.pkg");
        (self.pkgs[i], v)
    }
    fn detail(&self, _: usize) -> Option<Detail> {
        None
    }
    fn act(&mut self, i: usize) -> Result<Line, &'static str> {
        let id = *self.pkgs.get(i).ok_or("That did not work. Try again.")?;
        let update = self.inst.installed(id.as_str());
        match self.inst.install(id.as_str()) {
            Ok(()) => {
                self.started = Some((id, update));
                Ok(Line::new())
            }
            Err(e) => {
                self.busy = e == Error::BUSY;
                Err(text::install_start(e))
            }
        }
    }
}

pub struct InstallScreen<I: Installer> {
    page: Browse,
    items: Packages<I>,
    run_ui: State,
    run: Option<Running>,
    /// The rights question is on the glass: it does not change, so it is drawn once.
    painted: bool,
}

impl<I: Installer> InstallScreen<I> {
    pub fn new(inst: I) -> Self {
        let items = Packages { inst, pkgs: Vec::new(), started: None, busy: false };
        let mut s = InstallScreen { page: Browse::new(), items, run_ui: State::new(), run: None, painted: false };
        s.page.reload(&mut s.items);
        s.adopt();
        s
    }

    /// An install already running for this app (the page was left and opened again, or Start met EBUSY): follow it, so
    /// the question it may be asking is shown here and never goes unseen.
    fn adopt(&mut self) {
        if let Ok(st) = self.items.inst.status()
            && matches!(st.phase, Phase::Reading | Phase::Asking | Phase::Writing)
        {
            let mut run = Running { id: Line::new(), update: false, status: None, asked: None };
            run.read(st);
            self.run = Some(run);
        }
    }

    pub fn invalidate(&mut self) {
        self.page.invalidate();
        self.run_ui.invalidate();
        self.painted = false;
    }

    pub fn packages(&self) -> &[Line] {
        &self.items.pkgs
    }

    pub fn notice(&self) -> &str {
        self.page.notice.as_str()
    }

    /// Whether an install is being followed (the app reads often then).
    pub fn busy(&self) -> bool {
        self.run.is_some()
    }

    /// The question the kernel asks, while it asks.
    pub fn question(&self) -> Option<PkgStatus> {
        self.run.and_then(|r| r.status).filter(|s| s.phase == Phase::Asking)
    }

    /// Read the install's state; an ended install is told in the notice and the list returns.
    pub fn refresh(&mut self) {
        let Some(mut run) = self.run else { return };
        let st = match self.items.inst.status() {
            Ok(s) => s,
            Err(e) => return self.finish(text::failure(e)),
        };
        match st.phase {
            Phase::Done => {
                let mut l = Line::new();
                let _ = write!(l, "{} {}.", if run.update { "Updated" } else { "Installed" }, run.id.as_str());
                self.finish(l.as_str());
                self.page.reload(&mut self.items);
            }
            Phase::Failed => self.finish(text::install_failure(st.reason.as_str(), run.asked)),
            Phase::Idle => self.finish("The install did not start. Try again."),
            _ => {
                run.read(st);
                self.run = Some(run);
                self.run_ui.invalidate();
            }
        }
    }

    fn finish(&mut self, what: &str) {
        (self.run, self.painted) = (None, false);
        say(&mut self.page.notice, what);
        self.page.invalidate();
    }

    pub fn frame(&mut self, s: &mut Surface, key: Option<Key>) -> Frame {
        let mut key = key;
        if key.is_some() && self.run.is_some() {
            // the kernel has seen this key before we did: it may have answered the question. If that ended the install,
            // the key was the kernel's and is not ours: the page shows what came of it.
            self.refresh();
            key = key.filter(|_| self.run.is_some());
        }
        if let Some(run) = self.run {
            // Back leaves the page only once the install is past the question (writing): before that the kernel may still
            // ask, and a question that nobody was shown must never be answerable (the page follows it to its end).
            let writing = run.status.is_some_and(|st| st.phase == Phase::Writing);
            if key == Some(Key::Back) && writing {
                self.run = None;
                say(&mut self.page.notice, "The install goes on in the background.");
                self.page.invalidate();
                key = None;
            } else {
                return Frame { damage: self.draw_run(s), exit: false };
            }
        }
        let f = self.page.frame(&mut self.items, s, key);
        if let Some((id, update)) = self.items.started.take() {
            self.run = Some(Running { id, update, status: None, asked: None });
            self.refresh();
            return Frame { damage: self.draw_run(s), exit: false };
        }
        if core::mem::take(&mut self.items.busy) {
            self.adopt();
        }
        f
    }

    /// The install in progress, or the question: labels only, nothing that Enter could act on.
    fn draw_run(&mut self, s: &mut Surface) -> Option<Rect> {
        let run = self.run?;
        let asking = self.question();
        if let Some(st) = asking.filter(|st| st.question != Question::Publisher) {
            return (!core::mem::replace(&mut self.painted, true)).then(|| rights::draw(s, &st));
        }
        self.painted = false;
        let q = asking.map(|q| text::question(&q));
        let phase = run.status.map_or(Phase::Reading, |st| st.phase);
        let wait = if phase == Phase::Writing { "Installing..." } else { "Reading the package..." };
        let mut lines = [wait; DETAIL_LINES];
        // the details that are dim: what it calls itself and what it asks for, on one line or two
        let mut dim = 0b001110;
        if let Some(q) = &q {
            for (o, l) in lines.iter_mut().zip(q) {
                *o = l.as_str();
            }
            if !q[DETAIL_LINES - 1].as_str().is_empty() {
                dim = 0b011110;
            }
        }
        let subject = match (asking.is_some(), run.id.as_str()) {
            (true, _) => "Trust this publisher?",
            (false, "") => "Install",
            (false, id) => id,
        };
        let spec = DetailSpec {
            kind: "Apps",
            subject,
            lines: &lines[..if q.is_some() { DETAIL_LINES } else { 1 }],
            dim,
            button: None,
            notice: "",
            hint: "",
        };
        view::detail(s, &mut self.run_ui, None, &spec).damage
    }
}
