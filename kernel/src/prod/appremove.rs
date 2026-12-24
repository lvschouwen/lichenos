//! Removing an installed app (#892): the glue between the system service's APP_REMOVE, the dev console's
//! `pkg app remove|forget` (`pkgapp`), the storage jobs (`jobs`) and the pure job in `lichen_kcore::rmjob`.
//!
//! A removal and an install never run beside each other: each asks the other first, and both need the one job slot. The
//! steps follow each other in the call that ends the last one, so nothing else gets the slot in between.
//!
//! Cold code (KCOLD, kernel/build.rs). Core 0 only.
use super::jobs::{queue, Why};
use super::system::{save_kernel, stored_kernel};
use crate::global::Global;
use crate::kprintln;
use core::sync::atomic::Ordering::Acquire;
use lichen_abi::apprec::{self, Part, MAX_LEN};
use lichen_abi::svc::blk::{Job, JOB_PATH_MAX};
use lichen_abi::svc::system::VALUE_MAX;
use lichen_abi::{err, Errno};
use lichen_kcore::appinstall;
use lichen_kcore::rmjob::{Ask, Do, InTheWay, Kind, RemoveJob, World, MARK};

static JOB: Global<RemoveJob> = Global::new(RemoveJob::new());
/// This start has looked for a removal that was cut.
static RESUMED: Global<bool> = Global::new(false);

/// An install wants to start (`RemoveJob::make_way`).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn make_way() -> bool {
    // SAFETY: core 0 only (the system service's cold entry and the serve pass); the reference ends with this call.
    unsafe { JOB.get() }.make_way()
}

/// An install of `id` wrote its last record (`RemoveJob::installed`). From the serve pass, as a removal's own steps.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn installed(id: &str) {
    // SAFETY: as `make_way`.
    unsafe { JOB.get() }.installed(id, &mut Badge);
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn in_the_way(id: &str) -> InTheWay {
    InTheWay { running: super::sdapps::running(id), card: super::pkginstall::busy() || queue().card_held() }
}

/// Read the record of the removal that `job` just began, or call it off.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn read(job: &mut RemoveJob) -> Result<(), Errno> {
    let ready = if super::blk::FS_PID.load(Acquire) == 0 {
        Err(err::ENODEV)
    } else if !super::jobs::stage_ready() {
        Err(err::EAGAIN)
    } else {
        super::jobs::read_record(job.id(), Why::Remove).map_err(|_| err::EAGAIN)
    };
    ready.inspect_err(|_| job.cancel())
}

/// `read` for a removal that was asked for. Until `tick` knows the note of an earlier one, that has to wait. The note is
/// not read here: this runs inside the system service's own call, which has the settings log.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn start(job: &mut RemoveJob) -> Result<(), Errno> {
    // SAFETY: as `make_way`.
    if super::blk::FS_PID.load(Acquire) != 0 && !*unsafe { RESUMED.get() } {
        job.cancel();
        return Err(err::EAGAIN);
    }
    read(job)
}

/// APP_REMOVE from process `pid`: EINPROGRESS until the app is gone (`RemoveJob::ask`).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn ask(pid: u32, id: &str) -> Result<(), Errno> {
    // SAFETY: as `make_way`.
    let job = unsafe { JOB.get() };
    match job.ask(pid, id, in_the_way(id))? {
        Ask::Removed => Ok(()),
        Ask::Start => start(job).and(Err(err::EINPROGRESS)),
    }
}

/// The dev console's removal or forget.
#[cfg(feature = "dev-pkgapp")]
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn begin(kind: Kind, id: &str) -> Result<(), Errno> {
    // SAFETY: as `make_way`.
    let job = unsafe { JOB.get() };
    job.begin(kind, 0, id, in_the_way(id))?;
    start(job)
}

/// The serve pass: once per start, finish the removal the last one was cut in. A card that is not there or cannot be
/// read leaves the note for a later start.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn tick() {
    // SAFETY: as `make_way`.
    let (job, resumed) = unsafe { (JOB.get(), RESUMED.get()) };
    if *resumed || job.busy() || super::blk::FS_PID.load(Acquire) == 0 {
        return;
    }
    let mut v = [0u8; VALUE_MAX];
    let id = stored_kernel(MARK, &mut v).and_then(|n| core::str::from_utf8(&v[..n]).ok());
    job.learn(id.unwrap_or(""));
    *resumed = match id.map(|id| job.begin(Kind::Resume, 0, id, InTheWay::default())) {
        // the slot is taken for now: the next pass tries again
        Some(Ok(())) => read(job).is_ok(),
        _ => true,
    };
}

/// The record a removal reads has arrived (`status` 0) or failed.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn record_arrived(status: i32) {
    // SAFETY: as `make_way`.
    let job = unsafe { JOB.get() };
    let mut rec = [0u8; MAX_LEN];
    if let Some(step) = job.record(status, super::jobs::record(), &mut rec) {
        act(job, step, &rec);
    }
}

/// A put or remove finished: true when it was a removal's step, and the next one is started. False for any other job.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn step_done(kind: Job, status: i32) -> bool {
    // SAFETY: as `make_way`.
    let job = unsafe { JOB.get() };
    let Some(step) = job.stepped(kind, queue().path(), status) else { return false };
    act(job, step, &[0; MAX_LEN]);
    true
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn act(job: &mut RemoveJob, step: Do, rec: &[u8; MAX_LEN]) {
    // `told`: what the one that asked hears
    let (e, _told) = match job.act(step, rec, &mut Badge) {
        None | Some(Do::Done { gone: false }) => return,
        Some(Do::Next) => match read(job) {
            Ok(()) => return,
            Err(e) => {
                let _ = job.fail(e);
                (e, e)
            }
        },
        Some(Do::Failed(e)) => (e, e),
        Some(Do::Unfinished(e)) => (e, err::EAGAIN),
        Some(_) => (0, 0),
    };
    kprintln!("pkg remove errno={e} id={}", job.id());
    #[cfg(feature = "dev-pkgapp")]
    if job.by() == 0 {
        super::pkgapp::ended(job.asked(), _told);
    }
}

struct Badge;

impl World for Badge {
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn mark(&mut self, id: &str) -> bool {
        save_kernel(MARK, id.as_bytes())
    }
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn unmark(&mut self) {
        // one that stays is looked at again at the next start, which finds nothing left to do
        let _ = save_kernel(MARK, &[]);
    }
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn put(&mut self, id: &str, rec: &[u8]) -> Result<(), Errno> {
        let mut b = [0u8; JOB_PATH_MAX];
        let path = path_of(id, Part::Rec, &mut b);
        // the slot is reserved before the first byte is copied: a job holding the staging memory (an install's question,
        // an update window) is refused with its bytes untouched (#912)
        let (q, staging) = super::jobs::slot();
        let put = q.stage_bytes(staging, path, rec, |d| lichen_kcore::sha::sha256_parts(&[d]));
        put.map(drop).map_err(|_| err::EAGAIN)
    }
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn remove(&mut self, id: &str, part: Part) -> Result<(), Errno> {
        let mut b = [0u8; JOB_PATH_MAX];
        queue().request_step(Job::Remove, path_of(id, part, &mut b)).map_err(|_| err::EAGAIN)
    }
    #[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
    fn purge(&mut self, id: &str) -> bool {
        let ok = super::appsecrets::removed(id);
        if !ok {
            kprintln!("pkg remove err reason=secrets_kept id={id}");
        }
        ok
    }
}

/// The app's file as a job path; empty, which every job refuses, when it does not fit.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn path_of<'b>(id: &str, part: Part, b: &'b mut [u8; JOB_PATH_MAX]) -> &'b str {
    let n = match part {
        Part::Elf => appinstall::elf_path(id, b),
        Part::Rec => apprec::path(id, apprec::REC_FILE, b),
    };
    n.and_then(|n| core::str::from_utf8(&b[..n]).ok()).unwrap_or("")
}
