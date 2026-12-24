//! The install page (#863, #864): the packages on the card, the install's progress, and the trust question. The
//! question has no widget and no key handling here: the kernel answers it from its own key scan (an Enter press at the
//! badge trusts, any other key or 30 s of silence declines), so this page can only show it (option A, fail closed).
use crate::browse::{say, Browse, Detail, Items, Meta};
use crate::packages::{Package, Packages as Found};
use crate::platform::{line, Installer, UNPREPARED};
use crate::rights;
use crate::screen::Frame;
use crate::text;
use crate::view::{self, DetailSpec};
use core::fmt::Write;
use lichen_home::home::Line;
use lichen_sdk::pkginstall::{Phase, PkgStatus, Question};
use lichen_sdk::Error;
use lichen_ui::{Key, Rect, State, Surface};

pub const HINT: &str = "Enter: install. Back: close.";
/// The words under a list that is longer than the page, or a folder with more in it than was looked at.
const MORE: &str = "There are too many files: not every package is shown.";
const EMPTY: [&str; 2] = ["No package is on the card.", "Put <name>.pkg in a folder named packages on the card."];
/// A file that a browser or a person named otherwise ("calc (1).pkg").
const BAD_NAME: &str = "The file needs its app's own name, like calc.pkg. Rename it.";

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
    /// The last read failed: the page goes on following, and Back may leave it.
    lost: bool,
    /// A Back came while the state could not be read, so a question may be open that nobody was shown.
    back: bool,
}

impl Running {
    fn new(id: Line, update: bool) -> Self {
        Running { id, update, status: None, asked: None, lost: false, back: false }
    }

    fn read(&mut self, st: PkgStatus) {
        if st.phase == Phase::Asking {
            self.asked = Some(st.question);
        }
        (self.status, self.lost, self.back) = (Some(st), false, false);
    }
}

/// The packages on the card, as list rows that act at once (Enter starts that install).
struct Packages<I: Installer> {
    inst: I,
    found: Found,
    /// The card has no place for apps (`UNPREPARED`).
    plain: bool,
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
            empty: if self.plain { text::NOT_PREPARED } else { EMPTY },
            aux: if self.found.more { MORE } else { "" },
            hint: HINT,
            detail_hint: "",
            act: "",
            confirm: "",
            direct: true,
        }
    }
    fn reload(&mut self) -> Result<(), &'static str> {
        self.found = Found::default(); // its block goes back before the new list is made
        let read = self.inst.packages();
        self.plain = matches!(read, Err(UNPREPARED));
        match read {
            // the page itself says it, for as long as that card is in
            Err(UNPREPARED) => Ok(()),
            r => r.map(|p| self.found = p).map_err(text::failure),
        }
    }
    fn count(&self) -> usize {
        self.found.list.len()
    }
    fn row(&self, i: usize) -> (Line, Line) {
        let p = &self.found.list[i];
        (line(p.name.as_str()), line(if p.named { "package" } else { "wrong name" }))
    }
    fn detail(&self, _: usize) -> Option<Detail> {
        None
    }
    fn act(&mut self, i: usize) -> Result<Line, &'static str> {
        let p = self.found.list.get(i).ok_or("That did not work. Try again.")?;
        if !p.named {
            return Err(BAD_NAME);
        }
        let id = line(p.name.as_str());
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
        let items = Packages { inst, found: Found::default(), plain: false, started: None, busy: false };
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
            let mut run = Running::new(Line::new(), false);
            run.read(st);
            self.run = Some(run);
        }
    }

    pub fn invalidate(&mut self) {
        self.page.invalidate();
        self.run_ui.invalidate();
        self.painted = false;
    }

    pub fn packages(&self) -> &[Package] {
        &self.items.found.list
    }

    /// What the page says while its list is empty.
    pub fn empty(&self) -> [&'static str; 2] {
        self.items.meta().empty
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
        // a read that fails ends nothing: the kernel's question stays open, and an Enter on the list would answer it
        let Ok(st) = self.items.inst.status() else {
            run.lost = true;
            self.run = Some(run);
            return;
        };
        match st.phase {
            Phase::Done => {
                if st.reason.as_str().is_empty() {
                    let mut l = Line::new();
                    let _ = write!(l, "{} {}.", if run.update { "Updated" } else { "Installed" }, run.id.as_str());
                    self.finish(l.as_str());
                } else {
                    self.finish(text::installed_but(run.update));
                }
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
            // the press that refuses at the kernel's question never comes here (`pkginstall::on_key`), but the install may
            // have ended since the last look: then this key was meant for the page that is on the screen, not the list.
            self.refresh();
            key = key.filter(|_| self.run.is_some());
        }
        if let Some(run) = self.run {
            // Back leaves the page only once the install is past the question (writing): before that the kernel may still
            // ask, and a question that nobody was shown must never be answerable (the page follows it to its end).
            let writing = run.status.is_some_and(|st| st.phase == Phase::Writing);
            // With the status lost too, once no question can be open any more. The press of a Back at an open question is
            // the kernel's (it says no) and never comes here, so a Back that comes was pressed with none open; but the
            // key comes when it is let go, and a question may have come up in between. The second Back is past that.
            if key == Some(Key::Back) && run.lost && !writing && !run.back {
                self.run = Some(Running { back: true, ..run });
                return Frame { damage: self.draw_run(s), exit: false };
            }
            if key == Some(Key::Back) && (writing || run.lost) {
                self.run = None;
                // of a lost one nothing is known: that Back may have been the "no" to its question
                let said = if run.lost {
                    "The install could not be followed."
                } else {
                    "The install goes on in the background."
                };
                say(&mut self.page.notice, said);
                self.page.invalidate();
                key = None;
            } else {
                return Frame { damage: self.draw_run(s), exit: false };
            }
        }
        let f = self.page.frame(&mut self.items, s, key);
        if let Some((id, update)) = self.items.started.take() {
            self.run = Some(Running::new(id, update));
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
        if let Some(st) = self.question() {
            return (!core::mem::replace(&mut self.painted, true)).then(|| rights::draw(s, &st, run.id.as_str()));
        }
        self.painted = false;
        let phase = run.status.map_or(Phase::Reading, |st| st.phase);
        let wait = if phase == Phase::Writing { "Installing..." } else { "Reading the package..." };
        let subject = match run.id.as_str() {
            "" => "Install",
            id => id,
        };
        let spec = DetailSpec { kind: "Apps", subject, lines: &[wait], dim: 0, button: None, notice: "", hint: "" };
        view::detail(s, &mut self.run_ui, None, &spec).damage
    }
}
