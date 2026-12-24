//! The install decision of one signed package (#640, #864): what `apppkg` verifies, what the card's record says of the
//! app already there (`lichen_abi::apprec`), and the two records the install writes around the ELF. Pure logic; the
//! kernel feeds it the staged package and the old record, and does the three writes in the order `apprec` fixes.
//!
//! Nothing here grants anything: the grants it records are the ELF's own manifest cut to the SD ceiling
//! (`Grants::of`), the same cut every launch makes, shown to the owner at install.
use crate::apppkg::{self, Install, TrustStore};
use crate::elf;
use crate::sha::sha256_parts;
use lichen_abi::apprec::{self, Action, AppRecord, Grants, Part, Phase, Refusal, MAX_LEN};
use lichen_abi::manifest::{told_services, Manifest, SD_LIMITS};
use lichen_abi::svc::blk::JOB_PATH_MAX;
use lichen_abi::svc::pkginstall::Question;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanError {
    /// The package itself (publisher, signature, hash, ABI, name, the ELF's admission).
    Package(apppkg::Error),
    /// The decision against what is installed (downgrade, other publisher, same version).
    Refused(Refusal),
}

impl PlanError {
    /// The console reply's `reason=`.
    pub const fn name(self) -> &'static str {
        match self {
            PlanError::Package(e) => e.name(),
            PlanError::Refused(r) => r.name(),
        }
    }
}

/// An install that may go ahead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan<'a> {
    pub action: Action,
    /// Where the ELF is in the package.
    pub span: Install,
    /// Written first (phase `Installing`, floor unchanged), then the ELF, then `committed()`.
    pub installing: AppRecord<'a>,
}

/// Judge `pkg` uploaded for `id` against the trusted `store`, a kernel running `abi`, and `old` (the record on the card,
/// None when there is none). The signature is checked before the record is consulted. The ELF's manifest must name `id`
/// and gives the grants; the ELF's admission as a launch makes it (`elf::load_installed`) is the caller's next check, with
/// its place's memory, before anything is written.
#[inline(never)]
pub fn plan<'a>(
    pkg: &'a [u8],
    id: &str,
    store: &TrustStore,
    abi: u32,
    old: Option<&AppRecord<'a>>,
) -> Result<Plan<'a>, PlanError> {
    let s = apppkg::signed(pkg, abi).map_err(PlanError::Package)?;
    if !s.trusted_by(store) {
        return Err(PlanError::Package(apppkg::Error::UnknownPublisher));
    }
    plan_signed(&s, pkg.len(), id, old)
}

/// Everything `plan` decides except trust, for a genuine package of `pkg_len` bytes: the name, the ELF's admission
/// and the record rule. The trust question (#864) is asked only after this passes, so the owner is never asked about an
/// install that would be refused anyway.
#[inline(never)]
pub fn plan_signed<'a>(
    v: &apppkg::Signed<'a>,
    pkg_len: usize,
    id: &str,
    old: Option<&AppRecord<'a>>,
) -> Result<Plan<'a>, PlanError> {
    let m = v.manifest();
    if m.name != id {
        return Err(PlanError::Package(apppkg::Error::NameMismatch));
    }
    // three refusals, told apart (#934): no manifest to read, one this kernel does not define a capability of (the package is
    // newer than the OS), and one that is refused for another reason
    let bytes = elf::manifest_of(v.elf()).map_err(|_| PlanError::Package(apppkg::Error::Elf))?;
    let app = Manifest::decode(bytes).map_err(|_| {
        PlanError::Package(if Manifest::refused_for_unknown_caps(bytes) {
            apppkg::Error::UnknownCap
        } else {
            apppkg::Error::ElfManifest
        })
    })?;
    if app.name != id {
        return Err(PlanError::Package(apppkg::Error::NameMismatch));
    }
    let action = apprec::decide(old, &m.publisher, m.version).map_err(PlanError::Refused)?;
    let new = AppRecord {
        phase: Phase::Installed,
        publisher: m.publisher,
        elf_len: m.elf_len,
        elf_sha256: m.elf_sha256,
        grants: Grants::of(&app),
        floor: m.version,
        version: m.version,
        title: m.title,
    };
    let elf_len = v.elf().len();
    let span = Install { elf_offset: pkg_len - elf_len, elf_len, publisher: m.publisher };
    Ok(Plan { action, span, installing: apprec::installing(old, new) })
}

impl<'a> Plan<'a> {
    /// Written last: the record that says `Installed` (computed on demand, so the plan on the stack holds one record).
    pub fn committed(&self) -> AppRecord<'a> {
        apprec::committed(&self.installing)
    }

    /// The two records, encoded (their lengths); they fit `MAX_LEN` by construction.
    pub fn encode(&self, first: &mut [u8; MAX_LEN], second: &mut [u8; MAX_LEN]) -> Option<(usize, usize)> {
        Some((self.installing.encode(first).ok()?, self.committed().encode(second).ok()?))
    }
}

/// The record an install is judged against. An installed app that keeps secrets and that the kernel does not vouch for
/// (its stamp could not be written, or the card comes from another badge) counts as an install that was not finished: the
/// same version may be installed again, an older one still may not.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub fn unfinished(old: &mut AppRecord<'_>, vouched: impl FnOnce(&[u8; 32]) -> bool) {
    let secrets = old.grants.caps & lichen_abi::manifest::cap::APP_SECRETS != 0;
    if old.phase == Phase::Installed && secrets && !vouched(&old.elf_sha256) {
        old.phase = Phase::Installing;
    }
}

/// What the owner has not allowed yet (#968): `question` and what its page shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unapproved {
    pub question: Question,
    /// All the rights of a new app; only the new ones of an update.
    pub caps: u32,
    /// The heap block past the default heap and the graphics memory, in bytes; of an update only one that grew, else 0.
    pub heap: u32,
    pub shm: u32,
    /// The services that give something without a capability; of an update only new ones.
    pub services: u32,
}

/// The heap a start gives: the block of a grant past the default, else the default heap (not what was asked).
fn granted_heap(g: &Grants) -> u32 {
    if g.heap_block == 0 {
        SD_LIMITS.heap_max
    } else {
        g.heap_block
    }
}

/// Whether an install of an app with the grants `new` over the record `old` needs the owner's word, also when the
/// publisher is trusted: always for an app that is not installed, and for an update that gets a right or more memory than
/// the record has. None: the same or less.
pub fn unapproved(old: Option<&AppRecord<'_>>, new: &Grants) -> Option<Unapproved> {
    let Some(old) = old.filter(|o| o.phase != Phase::Removed) else {
        return Some(all_of(new, Question::NewApp));
    };
    let grown = |new: u32, old: u32| if new > old { new } else { 0 };
    let u = Unapproved {
        question: Question::MoreRights,
        caps: new.caps & !old.grants.caps,
        heap: grown(granted_heap(new), granted_heap(&old.grants)),
        shm: grown(new.limits.shm_max, old.grants.limits.shm_max),
        services: told_services(new.services & !old.grants.services, new.caps),
    };
    (u.caps | u.heap | u.shm | u.services != 0).then_some(u)
}

/// Everything the grants `new` give, as `question` shows it.
pub fn all_of(new: &Grants, question: Question) -> Unapproved {
    Unapproved {
        question,
        caps: new.caps,
        heap: new.heap_block,
        shm: new.limits.shm_max,
        services: told_services(new.services, new.caps),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchRefusal {
    /// The record is unreadable (corrupt): fail closed rather than launch as if unregistered.
    BadRecord,
    /// An install was cut (`Installing`) or the ELF is not the length the record signed.
    Torn,
    /// The ELF's SHA-256 is not the signed one.
    Hash,
}

/// Whether the ELF `elf` may start given the record file's bytes (None: there is no record file, an app placed by hand).
/// A registered app must be whole and hash to what the package signed: this is what keeps a half-written or swapped
/// file from running, and a record that was edited to match a swapped file gains nothing the file itself did not (see
/// docs/sdk.md: the record is a cache; the install is where the signature is checked).
pub fn launch_gate(rec: Option<&[u8]>, elf: &[u8]) -> Result<(), LaunchRefusal> {
    let Some(bytes) = rec else { return Ok(()) };
    let r = AppRecord::decode(bytes).map_err(|_| LaunchRefusal::BadRecord)?;
    if r.phase != Phase::Installed || u32::try_from(elf.len()).ok() != Some(r.elf_len) {
        return Err(LaunchRefusal::Torn);
    }
    if sha256_parts(&[elf]) != r.elf_sha256 {
        return Err(LaunchRefusal::Hash);
    }
    Ok(())
}

/// Whether `path` is `/apps/<id>/<the file of part>`: the job that finished is the step the kernel started (#864 review M1),
/// not some other job of the console's.
pub fn is_step(path: &str, id: &str, part: Part) -> bool {
    let mut b = [0u8; 96];
    let file = if part == Part::Elf { apprec::ELF_FILE } else { apprec::REC_FILE };
    apprec::path(id, file, &mut b).and_then(|n| core::str::from_utf8(&b[..n]).ok()) == Some(path)
}

/// What a remove does with the app's record file (`old`: its bytes, None when there is none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tombstone {
    /// Write the tombstone (its length is in `out`), then delete the ELF.
    Write(usize),
    /// No record, or already a tombstone: only the ELF goes.
    ElfOnly,
    /// The record does not decode: there is no floor to keep (`rmjob` removes the app completely).
    BadRecord,
}

/// The tombstone for remove (`apprec::removed`, the floor and publisher kept), encoded into `out`.
pub fn tombstone(old: Option<&[u8]>, out: &mut [u8; MAX_LEN]) -> Tombstone {
    let Some(bytes) = old else { return Tombstone::ElfOnly };
    let Ok(rec) = AppRecord::decode(bytes) else { return Tombstone::BadRecord };
    if rec.phase == Phase::Removed {
        return Tombstone::ElfOnly;
    }
    apprec::removed(&rec).encode(out).map_or(Tombstone::BadRecord, Tombstone::Write)
}

/// The parts of a path into `out` (the install's paths; `fscmd` stays the dev console's): its length, None when it does
/// not fit a job path.
fn join(parts: [&str; 3], out: &mut [u8; JOB_PATH_MAX]) -> Option<usize> {
    let mut n = 0;
    for part in parts {
        out.get_mut(n..n + part.len())?.copy_from_slice(part.as_bytes());
        n += part.len();
    }
    Some(n)
}

/// Where a package lies on the card (#985).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// `/packages/<id>.pkg`, on the part of the card that a computer sees: the owner's place, looked at first.
    Folder,
    /// `/apps/<id>/app.pkg`, on the system volume: the dev console's.
    App,
}

/// The path of `id`'s package at `place`.
pub fn pkg_path(place: Place, id: &str, out: &mut [u8; JOB_PATH_MAX]) -> Option<usize> {
    let parts = match place {
        Place::Folder => ["/packages/", id, ".pkg"],
        Place::App => ["/apps/", id, "/app.pkg"],
    };
    join(parts, out)
}

/// `/apps/<id>/app.elf`.
pub fn elf_path(id: &str, out: &mut [u8; JOB_PATH_MAX]) -> Option<usize> {
    join(["/apps/", id, "/app.elf"], out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// First, so that an idle flow is all zeros (a static in .bss, not .data).
    Done,
    Rec1,
    Elf,
    Rec2,
}

/// One storage put the kernel starts: `len` bytes from the staging memory's start, whose SHA-256 is `digest`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Put {
    pub part: Part,
    pub len: u32,
    pub digest: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Put(Put),
    Done,
    /// The put of this part failed; the install stops where it is (the record says `Installing`).
    Failed(Part),
}

/// The three writes of one install, in `apprec`'s order, over one staging memory: record (`Installing`), ELF, record
/// (`Installed`). The kernel runs one put at a time and calls `next` with how it went.
#[derive(Clone, Copy, Debug)]
pub struct Flow {
    step: Step,
    elf_len: u32,
    /// Where the ELF waits in the staging memory while the first record is written from its start.
    elf_at: u32,
    /// The ELF's SHA-256 as the signed package says it (`Verified`): the digest of the ELF's put, so bytes that change in
    /// the staging memory between the confirm and the put are refused by the install, not found by the first launch (#917).
    elf_sha: [u8; 32],
    second: [u8; MAX_LEN],
    second_len: u8,
}

impl Flow {
    /// A flow that does nothing: every `next` is `Done`.
    pub const IDLE: Flow =
        Flow { step: Step::Done, elf_len: 0, elf_at: 0, elf_sha: [0; 32], second: [0; MAX_LEN], second_len: 0 };

    /// `staging` holds the package whose ELF is at `span`; `first` and `second` are the encoded records. Lays out the
    /// first put and returns it. None when something does not fit (the caller refuses the install).
    pub fn begin(
        span: &Install,
        first: &[u8],
        second: &[u8],
        elf_sha: &[u8; 32],
        staging: &mut [u8],
    ) -> Option<(Flow, Put)> {
        let end = span.elf_offset.checked_add(span.elf_len)?;
        // The ELF stays where the package has it when the record fits before it (a package without an icon has a short
        // header, and a large ELF then needs no room for a move); else it moves up just far enough, so a package that fits
        // the staging memory is refused only when the record really leaves no room for it.
        let at = span.elf_offset.max(first.len());
        if span.elf_len == 0 || at.checked_add(span.elf_len)? > staging.len() || end > staging.len() {
            return None;
        }
        let mut sec = [0u8; MAX_LEN];
        sec.get_mut(..second.len())?.copy_from_slice(second);
        staging.copy_within(span.elf_offset..end, at);
        staging[..first.len()].copy_from_slice(first);
        let flow = Flow {
            step: Step::Rec1,
            elf_len: span.elf_len as u32,
            elf_at: at as u32,
            elf_sha: *elf_sha,
            second: sec,
            second_len: second.len() as u8,
        };
        let put = Put { part: Part::Rec, len: first.len() as u32, digest: sha256_parts(&[first]) };
        Some((flow, put))
    }

    /// The previous put finished (`ok`) or failed: what to do next.
    pub fn next(&mut self, ok: bool, staging: &mut [u8]) -> Next {
        let was = self.step;
        if !ok || was == Step::Done {
            self.step = Step::Done;
            return if ok { Next::Done } else { Next::Failed(if was == Step::Elf { Part::Elf } else { Part::Rec }) };
        }
        match was {
            Step::Rec1 => {
                let (n, at) = (self.elf_len as usize, self.elf_at as usize);
                staging.copy_within(at..at + n, 0);
                self.step = Step::Elf;
                Next::Put(Put { part: Part::Elf, len: self.elf_len, digest: self.elf_sha })
            }
            Step::Elf => {
                let n = self.second_len as usize;
                staging[..n].copy_from_slice(&self.second[..n]);
                self.step = Step::Rec2;
                Next::Put(Put { part: Part::Rec, len: n as u32, digest: sha256_parts(&[&self.second[..n]]) })
            }
            Step::Rec2 | Step::Done => {
                self.step = Step::Done;
                Next::Done
            }
        }
    }
}

#[cfg(test)]
mod tests;
