//! The install job of a production badge (#863, #864): app `<id>`'s package read from the card, judged, the owner asked
//! when its publisher is unknown, then written. Pure logic over `apppkg`, `appinstall` and `pubtrust`; the kernel
//! feeds it the staged bytes and its own input events and does the card writes (`appinstall::Flow`).
//!
//! Order, which is the safety argument: the signature, then every refusal that does not depend on trust (name, ABI,
//! ELF admission, version floor, publisher rule), then the trust question, and only a press at the badge answers it.
//! The bytes judged are the bytes installed: the package's SHA-256 is taken at the question and compared before the
//! write begins, so a staging block changed meanwhile cancels the install.
use crate::appinstall::{self, PlanError};
use crate::apppkg::{self, Signed, ID_LEN, TITLE_MAX};
use crate::pubtrust::{Judge, Key, Origin, Outcome, TrustGate};
use crate::sha::sha256_parts;
use lichen_abi::apprec::AppRecord;
use lichen_abi::manifest::VERSION_MAX;
use lichen_abi::svc::proc::NAME_MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    /// The package is being read from the card into staging.
    Reading,
    /// The owner is asked about an unknown publisher.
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
    pub caps: u32,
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
    /// The publisher is trusted (known, or just confirmed): run `appinstall::plan` over the staged bytes with
    /// `InstallJob::store` and begin the writes.
    Write,
    /// The job ended; `reason` says why.
    Ended,
}

pub struct InstallJob {
    gate: TrustGate,
    phase: Phase,
    id: [u8; NAME_MAX],
    id_len: u8,
    reason: &'static str,
    ask: Option<Ask>,
    judged: [u8; 32],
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
        Self { gate, phase: Phase::Idle, id: [0; NAME_MAX], id_len: 0, reason: "", ask: None, judged: [0; 32] }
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
    pub fn ask(&self) -> Option<&Ask> {
        self.ask.as_ref().filter(|_| self.phase == Phase::Asking)
    }
    pub fn store(&self) -> &apppkg::TrustStore {
        self.gate.store()
    }
    /// Settings' revoke: the caller saves the store and reports a failed save.
    pub fn revoke(&mut self, id: &[u8; ID_LEN]) -> bool {
        self.gate.revoke(id)
    }
    /// Replace the store with what was saved (a failed revoke's rollback).
    pub fn restore(&mut self, store: apppkg::TrustStore) {
        self.gate = TrustGate::with_store(store);
    }

    fn fail(&mut self, reason: &'static str) -> Step {
        (self.phase, self.reason, self.ask) = (Phase::Failed, reason, None);
        Step::Ended
    }

    /// Start a job for `id` (the package is `/apps/<id>/app.pkg`). Refused while another runs or for a bad name.
    pub fn begin(&mut self, id: &str) -> Result<(), &'static str> {
        if matches!(self.phase, Phase::Reading | Phase::Asking | Phase::Writing) {
            return Err("busy");
        }
        if !crate::procman::sd_name_ok(id) || id.starts_with('.') || id.len() > NAME_MAX {
            return Err("app_name");
        }
        self.id[..id.len()].copy_from_slice(id.as_bytes());
        (self.id_len, self.phase, self.reason, self.ask) = (id.len() as u8, Phase::Reading, "", None);
        Ok(())
    }

    /// The card read ended: `staged` is the package (None: the read failed).
    pub fn arrived(&mut self, staged: Option<&[u8]>, old: Option<&AppRecord<'_>>, abi: u32, now_ms: u64) -> Step {
        if self.phase != Phase::Reading {
            return Step::Wait;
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
        let ask = ask_of(&signed, plan.installing.grants.caps);
        match self.gate.judge(&signed, now_ms) {
            Judge::Trusted => {
                self.phase = Phase::Writing;
                Step::Write
            }
            Judge::Asked => {
                (self.phase, self.ask, self.judged) = (Phase::Asking, Some(ask), sha256_parts(&[pkg]));
                Step::Wait
            }
            Judge::IdConflict => self.fail("publisher_conflict"),
            Judge::Busy => self.fail("busy"),
        }
    }

    /// A key event of the kernel's own matrix scan. `staged` is the staging block now, for the binding check.
    pub fn input(&mut self, now_ms: u64, key: Key, down: bool, focus: bool, staged: &[u8]) -> Step {
        if self.phase != Phase::Asking {
            return Step::Wait;
        }
        let out = self.gate.input(now_ms, Origin::Matrix, key, down, focus);
        self.answered(out, staged)
    }

    /// Silence ends the question.
    pub fn tick(&mut self, now_ms: u64, staged: &[u8]) -> Step {
        if self.phase != Phase::Asking {
            return Step::Wait;
        }
        let out = self.gate.tick(now_ms);
        self.answered(out, staged)
    }

    fn answered(&mut self, out: Option<Outcome>, staged: &[u8]) -> Step {
        match out {
            None => Step::Wait,
            Some(Outcome::Cancelled) => self.fail("not_confirmed"),
            Some(Outcome::StoreFull) => self.fail("publishers_full"),
            Some(Outcome::Confirmed(key)) => {
                if sha256_parts(&[staged]) != self.judged {
                    // the owner confirmed what they were shown, not this: take the key back out
                    self.gate.revoke(&apppkg::publisher_id(&key));
                    return self.fail("staging_changed");
                }
                self.phase = Phase::Writing;
                Step::Write
            }
        }
    }

    /// The writes ended.
    pub fn finished(&mut self, ok: bool) {
        if self.phase == Phase::Writing {
            (self.phase, self.reason) = if ok { (Phase::Done, "") } else { (Phase::Failed, "write_failed") };
        }
    }
}

fn plan_reason(e: PlanError) -> &'static str {
    e.name()
}

fn ask_of(s: &Signed<'_>, caps: u32) -> Ask {
    let m = s.manifest();
    let mut a = Ask {
        publisher: m.publisher,
        title: [0; TITLE_MAX],
        title_len: m.title.len() as u8,
        version: [0; VERSION_MAX],
        version_len: m.version.len() as u8,
        caps,
    };
    a.title[..m.title.len()].copy_from_slice(m.title.as_bytes());
    a.version[..m.version.len()].copy_from_slice(m.version.as_bytes());
    a
}

#[cfg(test)]
mod tests;
