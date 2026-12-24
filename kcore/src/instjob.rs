//! The install job of a production badge (#863, #864): app `<id>`'s package read from the card, judged, the owner asked
//! when its publisher is unknown, then written. Pure logic over `apppkg`, `appinstall` and `pubtrust`; the kernel
//! feeds it the staged bytes and its own input events and does the card writes (`appinstall::Flow`).
//!
//! Order, which is the safety argument: the signature, then every refusal that does not depend on trust (name, ABI,
//! ELF admission, version floor, publisher rule), then the question, and only a press at the badge answers it: whether
//! to trust an unknown publisher, or (#968) whether an app of a trusted one may be installed or get more than it has.
//! What was asked about is what is installed: the package's SHA-256 and the record are taken at the question, the held
//! bytes are compared at the confirm, and both are read again before the first write.
use crate::appinstall::{self, Place, PlanError, Unapproved};
use crate::apppkg::{self, Signed, ID_LEN, TITLE_MAX};
use crate::pubtrust::{Judge, Key, Origin, Outcome, TrustGate};
use crate::sha::sha256_parts;
use crate::sigdomain::PublisherKey;
use lichen_abi::apprec::{AppRecord, MAX_LEN};
use lichen_abi::manifest::VERSION_MAX;
use lichen_abi::svc::blk::JOB_PATH_MAX;
use lichen_abi::svc::pkginstall::Question;
use lichen_abi::svc::proc::NAME_MAX;
use lichen_abi::words::{glyph, Glyph};
use lichen_abi::{err, Errno};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    /// The package is being read from the card into staging.
    Reading,
    /// The owner is asked (`Question`).
    Asking,
    /// The package is judged and trusted: the kernel writes it.
    Writing,
    Done,
    Failed,
}

/// What the owner is shown in the question: who, what and which rights. The title is the publisher's own claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    pub publisher: [u8; ID_LEN],
    title: [u8; TITLE_MAX],
    title_len: u8,
    version: [u8; VERSION_MAX],
    version_len: u8,
    pub question: Question,
    /// What is asked about (`Unapproved`; a publisher question has all the app gets).
    pub caps: u32,
    pub heap: u32,
    pub shm: u32,
    pub services: u32,
}

impl Ask {
    pub fn title(&self) -> &str {
        core::str::from_utf8(&self.title[..usize::from(self.title_len)]).unwrap_or("")
    }
    pub fn version(&self) -> &str {
        core::str::from_utf8(&self.version[..usize::from(self.version_len)]).unwrap_or("")
    }
}

/// What the kernel does after a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do until the next event.
    Wait,
    /// The owner said yes: release the held package, read the record and the package again and give them to
    /// `arrived_with` (#968: nothing may have changed while the question was read).
    Reread,
    /// The publisher is trusted and nothing needs asking (or all was found as it was asked about): run `appinstall::plan` over the staged bytes with
    /// `InstallJob::store` and begin the writes.
    Write,
    /// The job ended; `reason` says why.
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Revoke {
    NotTrusted,
    SaveFailed,
}

/// What the install writes, decided once with the package (`arrived_with`): the ELF's place in it, the two records,
/// the signer, the ELF's hash and whether it keeps secrets. The writes start from this and never judge the package again:
/// the signature check is the deepest call in the kernel and sits on the stack of whatever calls it.
#[derive(Clone, Copy)]
pub struct Prepared {
    pub span: apppkg::Install,
    pub first: [u8; MAX_LEN],
    pub na: u8,
    pub second: [u8; MAX_LEN],
    pub nb: u8,
    pub publisher: [u8; ID_LEN],
    pub sha: [u8; 32],
    pub secrets: bool,
}

impl Prepared {
    pub const fn empty() -> Self {
        Prepared {
            span: apppkg::Install { elf_offset: 0, elf_len: 0, publisher: [0; ID_LEN] },
            first: [0; MAX_LEN],
            na: 0,
            second: [0; MAX_LEN],
            nb: 0,
            publisher: [0; ID_LEN],
            sha: [0; 32],
            secrets: false,
        }
    }
}

/// An Enter that goes down sooner than this after the asker read the question does not count (it may have been aimed at
/// the screen before it).
pub const DWELL_MS: u64 = 400;

pub struct InstallJob {
    gate: TrustGate,
    phase: Phase,
    id: [u8; NAME_MAX],
    id_len: u8,
    /// Where the package is read from: both reads of one install, so what is installed is what was asked about.
    place: Place,
    reason: &'static str,
    ask: Option<Ask>,
    judged: [u8; 32],
    /// The length of the bytes judged: a confirm that finds another length says the hold is gone (`staging_lost`), not
    /// that bytes changed under it (`staging_changed`), so a bench log tells the two apart.
    judged_len: usize,
    /// The kernel has told the question once (`announce_ask`): a pass that finds it still open says nothing more.
    announced: bool,
    /// The asking process has read the question (`status_for`): a key before that answers nothing, so no press can
    /// trust a publisher whose question was never put in front of the owner.
    shown: bool,
    /// When it read it: an Enter down within `DWELL_MS` of that is not counted (the question may not be on the glass yet,
    /// and a bouncing or repeated tap must not arm it).
    shown_ms: u64,
    /// The asking process ended while the package was being read: the read's end ends the job (`asker_ended`).
    orphan: bool,
    /// The record the question was decided against (`record_digest`), and whether the second read is awaited.
    judged_record: [u8; 32],
    rereading: bool,
    /// Whose package the question was about: still trusted when the second read ends.
    judged_publisher: [u8; ID_LEN],
}

impl Default for InstallJob {
    fn default() -> Self {
        Self::new()
    }
}

impl InstallJob {
    /// No publisher is trusted until one is confirmed or the saved store is restored (`with_gate`).
    pub const fn new() -> Self {
        Self::with_gate(TrustGate::new())
    }
    pub const fn with_gate(gate: TrustGate) -> Self {
        Self {
            gate,
            phase: Phase::Idle,
            id: [0; NAME_MAX],
            id_len: 0,
            place: Place::Folder,
            reason: "",
            ask: None,
            judged: [0; 32],
            judged_len: 0,
            announced: false,
            shown: false,
            shown_ms: 0,
            orphan: false,
            judged_record: [0; 32],
            rereading: false,
            judged_publisher: [0; ID_LEN],
        }
    }
    pub fn phase(&self) -> Phase {
        self.phase
    }
    pub fn id(&self) -> &str {
        core::str::from_utf8(&self.id[..usize::from(self.id_len)]).unwrap_or("")
    }
    /// Why the job failed (empty otherwise).
    pub fn reason(&self) -> &'static str {
        self.reason
    }
    /// True once per question, the first time the kernel asks (it logs the ask and, on a console install, reads the
    /// question). Every later serve pass and key edge that finds the question open gets false (#911).
    pub fn announce_ask(&mut self) -> bool {
        self.phase == Phase::Asking && !core::mem::replace(&mut self.announced, true)
    }
    /// The open question's name in the log.
    pub fn ask_reason(&self) -> &'static str {
        match self.ask().map(|a| a.question) {
            Some(Question::NewApp) => "allow_app",
            Some(Question::MoreRights) => "more_rights",
            _ => "trust_publisher",
        }
    }
    pub fn ask(&self) -> Option<&Ask> {
        self.ask.as_ref().filter(|_| self.phase == Phase::Asking)
    }
    pub fn store(&self) -> &apppkg::TrustStore {
        self.gate.store()
    }
    /// The status as the system service reports it; the question's title and version are copied into `val` (the
    /// reply's own buffer), so the reply borrows nothing of the job.
    pub fn status<'v>(&self, val: &'v mut [u8; 160]) -> lichen_abi::svc::pkginstall::PkgStatus<'v> {
        use lichen_abi::svc::pkginstall::{Phase as P, PkgStatus};
        let phase = match self.phase {
            Phase::Idle => P::Idle,
            Phase::Reading => P::Reading,
            Phase::Asking => P::Asking,
            Phase::Writing => P::Writing,
            Phase::Done => P::Done,
            Phase::Failed => P::Failed,
        };
        let (mut publisher, mut caps, mut tl, mut vl) = ([0; ID_LEN], 0, 0, 0);
        let (mut question, mut heap, mut shm, mut services) = (Question::Publisher, 0, 0, 0);
        if let Some(a) = self.ask() {
            (publisher, caps) = (a.publisher, a.caps);
            (question, heap, shm, services) = (a.question, a.heap, a.shm, a.services);
            let (t, v) = (a.title().as_bytes(), a.version().as_bytes());
            (tl, vl) = (t.len(), v.len());
            val[..tl].copy_from_slice(t);
            val[tl..tl + vl].copy_from_slice(v);
        }
        let (t, v) = val.split_at(tl);
        // both are the whole strings just copied from `str`s
        let (title, version) = (core::str::from_utf8(t).unwrap_or(""), core::str::from_utf8(&v[..vl]).unwrap_or(""));
        PkgStatus { phase, reason: self.reason, publisher, title, version, caps, question, heap, shm, services }
    }
    /// The status for the process that started the install (`asker`): reading the question is what makes it answerable.
    pub fn status_for<'v>(
        &mut self,
        asker: bool,
        now_ms: u64,
        val: &'v mut [u8; 160],
    ) -> lichen_abi::svc::pkginstall::PkgStatus<'v> {
        if asker && self.phase == Phase::Asking && self.ask.is_some() && !self.shown {
            (self.shown, self.shown_ms) = (true, now_ms);
        }
        self.status(val)
    }
    /// Settings' revoke: the caller saves the store and reports a failed save.
    pub fn revoke(&mut self, id: &[u8; ID_LEN]) -> bool {
        self.gate.revoke(id)
    }
    /// Settings' revoke with its save: `save` writes the changed store; when it reports failure the publisher is trusted
    /// again, so what is shown, what is kept and what the next boot reads never disagree.
    pub fn revoke_saved(
        &mut self,
        id: &[u8; ID_LEN],
        save: impl FnOnce(&apppkg::TrustStore) -> bool,
    ) -> Result<(), Revoke> {
        let before = *self.gate.store();
        if !self.gate.revoke(id) {
            return Err(Revoke::NotTrusted);
        }
        if save(self.gate.store()) {
            return Ok(());
        }
        self.restore(before);
        Err(Revoke::SaveFailed)
    }
    /// Replace the store with what was saved (a failed revoke's rollback).
    pub fn restore(&mut self, store: apppkg::TrustStore) {
        self.gate.set_store(store);
    }

    fn fail(&mut self, reason: &'static str) -> Step {
        (self.phase, self.reason, self.ask) = (Phase::Failed, reason, None);
        Step::Ended
    }

    /// Start a job for `id` (its package is at `pkg_path`). Refused while another runs or for a bad name.
    pub fn begin(&mut self, id: &str) -> Result<(), &'static str> {
        if matches!(self.phase, Phase::Reading | Phase::Asking | Phase::Writing) {
            return Err("busy");
        }
        if !crate::procman::sd_name_ok(id) || id.starts_with('.') || id.len() > NAME_MAX {
            return Err("app_name");
        }
        self.id[..id.len()].copy_from_slice(id.as_bytes());
        (self.id_len, self.phase, self.reason, self.ask) = (id.len() as u8, Phase::Reading, "", None);
        (self.orphan, self.announced, self.rereading, self.place) = (false, false, false, Place::Folder);
        Ok(())
    }

    /// The package the dev console just wrote is the one to install, whatever lies in the owner's folder.
    pub fn take_uploaded(&mut self) {
        self.place = Place::App;
    }

    /// Where the package is to be read now.
    pub fn pkg_path(&self, out: &mut [u8; JOB_PATH_MAX]) -> Option<usize> {
        appinstall::pkg_path(self.place, self.id(), out)
    }

    /// The read of `pkg_path` ended with `status`. True when the card has no file there (`packages` may be missing, or be
    /// a file itself) and there is another place to read, which `pkg_path` then names. Never for the read after the
    /// question: a file that is gone by then is not replaced by another one. Any other failure of a read is the
    /// install's end (`arrived_with`), not a reason to take what lies elsewhere.
    pub fn absent(&mut self, status: i32) -> bool {
        let more = matches!(status as Errno, err::ENOENT | err::ENOTDIR)
            && self.phase == Phase::Reading
            && !self.orphan
            && self.place == Place::Folder;
        if more {
            self.place = Place::App;
        }
        more
    }

    /// The card read ended: `staged` is the package (None: the read failed).
    #[cfg(test)]
    pub fn arrived(&mut self, staged: Option<&[u8]>, old: Option<&AppRecord<'_>>, abi: u32, now_ms: u64) -> Step {
        self.arrived_with(staged, old, abi, now_ms, &mut Prepared::empty())
    }

    // Out of line: the signature check below is the deepest call in the kernel, and inlined it would put its frame under
    // every caller's later steps too (tools/stack_depth.py counts frames, not time).
    #[inline(never)]
    pub fn arrived_with(
        &mut self,
        staged: Option<&[u8]>,
        old: Option<&AppRecord<'_>>,
        abi: u32,
        now_ms: u64,
        prep: &mut Prepared,
    ) -> Step {
        if self.phase == Phase::Writing && self.rereading {
            return self.reread(staged, old);
        }
        if self.phase != Phase::Reading {
            return Step::Wait;
        }
        if self.orphan {
            return self.fail("asker_ended");
        }
        let Some(pkg) = staged else { return self.fail("pkg_read") };
        let signed = match apppkg::signed(pkg, abi) {
            Ok(s) => s,
            Err(e) => return self.fail(e.name()),
        };
        let plan = match appinstall::plan_signed(&signed, pkg.len(), self.id(), old) {
            Ok(p) => p,
            Err(e) => return self.fail(plan_reason(e)),
        };
        let Some((na, nb)) = plan.encode(&mut prep.first, &mut prep.second) else { return self.fail("pkg_format") };
        let r = &plan.installing;
        prep.span = plan.span;
        (prep.na, prep.nb, prep.publisher, prep.sha) = (na as u8, nb as u8, r.publisher, r.elf_sha256);
        prep.secrets = r.grants.caps & lichen_abi::manifest::cap::APP_SECRETS != 0;
        let grants = &plan.installing.grants;
        let (judged, ask) = match self.gate.judge(&signed, now_ms) {
            Judge::Trusted => match appinstall::unapproved(old, grants) {
                None => {
                    self.phase = Phase::Writing;
                    return Step::Write;
                }
                Some(u) => (self.gate.ask_trusted(&signed, now_ms), ask_of(&signed, u)),
            },
            // one question, not two: it shows every right the app gets
            j => (j, ask_of(&signed, appinstall::all_of(grants, Question::Publisher))),
        };
        match judged {
            Judge::Asked => self.post(ask, pkg, old),
            Judge::IdConflict => self.fail("publisher_conflict"),
            // `ask_trusted` posts or is busy
            Judge::Busy | Judge::Trusted => self.fail("busy"),
        }
    }

    /// The question is open: what it is about, kept to compare with what is there at the confirm.
    #[inline(never)]
    fn post(&mut self, ask: Ask, pkg: &[u8], old: Option<&AppRecord<'_>>) -> Step {
        (self.phase, self.ask, self.shown, self.announced) = (Phase::Asking, Some(ask), false, false);
        (self.judged, self.judged_len) = (sha256_parts(&[pkg]), pkg.len());
        self.judged_record = record_digest(old);
        self.judged_publisher = self.ask.map_or([0; ID_LEN], |a| a.publisher);
        Step::Wait
    }

    /// The second read, after the confirm: the writes start only over the package and the record the owner was asked
    /// about (a card swapped, or a record rewritten, meanwhile ends the job).
    #[inline(never)]
    fn reread(&mut self, staged: Option<&[u8]>, old: Option<&AppRecord<'_>>) -> Step {
        self.rereading = false;
        let Some(pkg) = staged else { return self.fail("pkg_read") };
        if pkg.len() != self.judged_len || sha256_parts(&[pkg]) != self.judged {
            return self.fail("package_changed");
        }
        if record_digest(old) != self.judged_record {
            return self.fail("record_changed");
        }
        // revoked between the confirm and the end of this read
        if self.gate.store().find(&self.judged_publisher).is_none() {
            return self.fail("publisher_revoked");
        }
        Step::Write
    }

    /// A key event of the kernel's own scan (`origin` says whether the matrix produced it). `staged` is the staging block now, for the binding check.
    pub fn input(
        &mut self,
        now_ms: u64,
        (origin, key, down): (Origin, Key, bool),
        focus: bool,
        staged: &[u8],
        save: impl FnOnce(&apppkg::TrustStore, &apppkg::TrustStore, Option<PublisherKey>) -> bool,
    ) -> Step {
        if self.phase != Phase::Asking || !self.shown {
            return Step::Wait;
        }
        // an Enter that goes down right after the question was read may have been aimed at the screen before it
        if key == Key::Enter && down && now_ms < self.shown_ms.saturating_add(DWELL_MS) {
            return Step::Wait;
        }
        let before = *self.gate.store();
        let out = self.gate.input(now_ms, origin, key, down, focus);
        self.answered(out, staged, before, save)
    }

    /// Silence ends the question.
    pub fn tick(&mut self, now_ms: u64, staged: &[u8]) -> Step {
        if self.phase != Phase::Asking {
            return Step::Wait;
        }
        let out = self.gate.tick(now_ms);
        self.answered(out, staged, *self.gate.store(), |_, _, _| true)
    }

    fn answered(
        &mut self,
        out: Option<Outcome>,
        staged: &[u8],
        before: apppkg::TrustStore,
        save: impl FnOnce(&apppkg::TrustStore, &apppkg::TrustStore, Option<PublisherKey>) -> bool,
    ) -> Step {
        match out {
            None => Step::Wait,
            Some(Outcome::Cancelled) => self.fail("not_confirmed"),
            Some(Outcome::StoreFull) => self.fail("publishers_full"),
            Some(Outcome::Untrusted) => self.fail("publisher_revoked"),
            Some(Outcome::Allowed) => {
                let now = sha256_parts(&[staged]);
                if now != self.judged {
                    return self.fail(self.mismatch(staged, &now));
                }
                self.confirmed()
            }
            Some(Outcome::Confirmed(key, injected)) => {
                // the owner confirmed what they were shown: not this, or not savable, takes the key back out
                let now = sha256_parts(&[staged]);
                if now != self.judged {
                    self.restore(before);
                    return self.fail(self.mismatch(staged, &now));
                }
                if !save(&before, self.gate.store(), injected.then_some(key)) {
                    self.restore(before);
                    return self.fail("save_failed");
                }
                self.confirmed()
            }
        }
    }

    fn confirmed(&mut self) -> Step {
        (self.phase, self.ask, self.rereading) = (Phase::Writing, None, true);
        Step::Reread
    }

    /// Why a confirm's bytes are not the judged ones, for the log: the hold is gone (another length), the same read twice
    /// gives two hashes (the memory is not stable), or the bytes differ and stay so.
    fn mismatch(&self, staged: &[u8], first: &[u8; 32]) -> &'static str {
        if staged.len() != self.judged_len {
            "staging_lost"
        } else if sha256_parts(&[staged]) != *first {
            "staging_unstable"
        } else {
            "staging_changed"
        }
    }

    /// The process that started the job ended. A question it had asked ends with it, so it is never answered, never shown
    /// to whatever runs at that place next (the Updater and Apps share one, #864) and never carries over; while the
    /// package is still being read, the read's end ends the job. Once the writes began there is no question left.
    pub fn asker_ended(&mut self) -> Step {
        match self.phase {
            Phase::Asking => {
                self.gate.cancel();
                self.fail("asker_ended")
            }
            Phase::Reading => {
                self.orphan = true;
                Step::Wait
            }
            _ => Step::Wait,
        }
    }

    /// The job cannot go on (the card service is gone, a read was refused): it ends with `reason`.
    pub fn cancel(&mut self, reason: &'static str) {
        if matches!(self.phase, Phase::Reading | Phase::Asking | Phase::Writing) {
            self.gate.cancel();
            self.fail(reason);
        }
    }

    /// The writes ended.
    pub fn finished(&mut self, ok: bool) {
        if self.phase == Phase::Writing {
            (self.phase, self.reason) = if ok { (Phase::Done, "") } else { (Phase::Failed, "write_failed") };
        }
    }

    /// The app is installed, but the kernel could not write that it vouches for it: it cannot read what the app kept. The
    /// person is told, because installing it again is what helps (`appinstall::unfinished`).
    pub fn unstamped(&mut self) {
        if self.phase == Phase::Done {
            self.reason = NO_STAMP;
        }
    }
}

/// The reason of a `Done` whose app the kernel does not vouch for.
pub const NO_STAMP: &str = "secret_pin";

fn plan_reason(e: PlanError) -> &'static str {
    e.name()
}

/// One record's identity (the encoding is the only one of a value); zeros for none.
fn record_digest(old: Option<&AppRecord<'_>>) -> [u8; 32] {
    let mut b = [0u8; MAX_LEN];
    old.and_then(|r| r.encode(&mut b).ok()).map_or([0; 32], |n| sha256_parts(&[&b[..n]]))
}

/// The publisher's title as one line: a break in it would write into the rows below the title. What comes out is never
/// longer than what went in (a blank of any size is one space, at most).
fn one_line(s: &str, out: &mut [u8; TITLE_MAX]) -> u8 {
    let (mut n, mut gap) = (0, false);
    for c in s.chars() {
        match glyph(c) {
            Glyph::Blank => gap = n > 0,
            Glyph::Invisible => {}
            Glyph::Shown => {
                let at = n + usize::from(gap);
                let Some(room) = out.get_mut(at..at + c.len_utf8()) else { break };
                c.encode_utf8(room);
                if gap {
                    out[n] = b' ';
                }
                (n, gap) = (at + c.len_utf8(), false);
            }
        }
    }
    n as u8
}

fn ask_of(s: &Signed<'_>, u: Unapproved) -> Ask {
    let m = s.manifest();
    let mut a = Ask {
        publisher: m.publisher,
        title: [0; TITLE_MAX],
        title_len: 0,
        version: [0; VERSION_MAX],
        version_len: m.version.len() as u8,
        question: u.question,
        caps: u.caps,
        heap: u.heap,
        shm: u.shm,
        services: u.services,
    };
    a.title_len = one_line(m.title, &mut a.title);
    a.version[..m.version.len()].copy_from_slice(m.version.as_bytes());
    a
}

#[cfg(test)]
mod tests;
