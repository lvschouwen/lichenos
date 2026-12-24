//! The dev console's storage words (#836, `lichen_kcore::fscmd`), the first data source of the storage jobs (`jobs`).
//! A `sys-dev` image only (check.sh keeps its symbols and texts out of every other image): these words format and
//! damage the card without the key hold a release will ask for.
//!
//! Replies, one line each: `fs <verb> ok <report>` or `fs <verb> err errno=<n> <report>` once fs is done; at once for a
//! refused word, `fs err reason=<r>`; for an upload, `fs put ready len=<n>`, `fs data ok off=<n>` and
//! `fs commit ok len=<n>`.
//!
//! Cold code (KCOLD, kernel/build.rs): a person or the bench typing, never a fast path. Core 0 only.
use super::jobs::Why;
use super::jobs::{queue, stage_ready, staging, STAGE_LEN};
use crate::global::Global;
use crate::kreplyln;
use core::sync::atomic::Ordering::Acquire;
use lichen_abi::svc::blk::Job;
use lichen_abi::svc::fs::Volume;
use lichen_kcore::fscmd::{self, FsCmd};
use lichen_kcore::ingress::{Ingress, Refusal};
use lichen_kcore::pkgcmd::{self, PkgCmd};

const fn verb(job: Job) -> &'static str {
    match job {
        Job::Check => "check",
        Job::Format => "format",
        Job::Put => "put",
        Job::Append => "append",
        Job::Sum => "sum",
        Job::Remove => "rm",
        Job::Window => "window",
        Job::Load | Job::None => "none",
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn report(job: Job, status: i32, text: &str) {
    // `text` is fs's: kept to printable ASCII so that it cannot forge a line of its own
    let clean = text.bytes().all(|b| (0x20..=0x7e).contains(&b));
    let text = if clean { text } else { "report refused" };
    // a removal's own steps are not the console's replies
    if matches!(job, Job::Put | Job::Remove) && step_done(job, status) {
        return;
    }
    match status {
        // the bus both the card and the C6 are on (#830): 0 and 0 while it works
        0 if job == Job::Check => {
            let (waits, resets) = crate::sdhost::host().map_or((0, 0), |h| h.troubles());
            kreplyln!("fs check ok {text} bus_waits={waits} bus_resets={resets}");
        }
        0 => kreplyln!("fs {} ok {text}", verb(job)),
        e => kreplyln!("fs {} err errno={e} {text}", verb(job)),
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn lost(job: Job) {
    // an install or a removal whose job fs lost has failed like one fs refused
    if step_done(job, lichen_abi::err::EIO as i32) {
        return;
    }
    kreplyln!("fs {} err reason=lost", verb(job));
}

const fn state_name(v: Volume) -> &'static str {
    match v {
        Volume::Blank => "blank",
        Volume::Foreign => "foreign",
        Volume::Corrupt => "corrupt",
        Volume::Ok | Volume::Failed => "?",
    }
}

/// An app image uploaded raw (`/apps/<id>/app.elf`, the dev way): checked as the launch will check it before it may
/// replace the installed one. A bad one is dropped and the old app stays. (An app with a record is refused earlier,
/// at the upload's start: `record_arrived`.)
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn validate(q: &mut Ingress, len: u32) -> Result<(), &'static str> {
    let Some(id) = fscmd::app_image(q.path()) else { return Ok(()) };
    let ok = lichen_kcore::procman::sd_name_ok(id) && super::svc::load_card(&staging()[..len as usize], id).is_ok();
    if !ok {
        q.abort();
        return Err("image");
    }
    Ok(())
}

/// An upload waiting for the record read that decides whether it may begin.
struct Waiting {
    on: bool,
    len: u32,
    path: [u8; lichen_abi::svc::blk::JOB_PATH_MAX],
    path_len: u8,
}

static WAITING: Global<Waiting> =
    Global::new(Waiting { on: false, len: 0, path: [0; lichen_abi::svc::blk::JOB_PATH_MAX], path_len: 0 });

/// A put or remove of an install or a removal finished: go on at once, in the same call, so nothing else (a launch's
/// record read, a console word) can take the job slot and the staging memory between two steps. False for the console's
/// own jobs, which print their own reply.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn step_done(job: Job, status: i32) -> bool {
    // an uploaded package is on the card: the production install job takes it from there (#864)
    if job == Job::Put
        && status == 0
        && let Some(id) = fscmd::app_package(queue().path())
    {
        super::pkginstall::begin_dev(id);
    }
    #[cfg(feature = "dev-pkgapp")]
    return super::pkgapp::step_done(job, status);
    #[cfg(not(feature = "dev-pkgapp"))]
    false
}

/// An upload for an app: first the app's record is read (the answer is `record_arrived`), because what the upload may
/// be depends on it. No reply until then.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn begin_app_put(id: &str, len: u32, path: &str) -> Result<(), &'static str> {
    // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
    let w = unsafe { WAITING.get() };
    if w.on || !lichen_kcore::procman::sd_name_ok(id) || path.len() > w.path.len() {
        return Err(if w.on { "busy" } else { "app_name" });
    }
    super::jobs::read_record(id, Why::Install).map_err(Refusal::name)?;
    w.path[..path.len()].copy_from_slice(path.as_bytes());
    (w.on, w.len, w.path_len) = (true, len, path.len() as u8);
    Ok(())
}

/// The record an upload waited for has arrived (`status` 0) or failed (the record is `jobs::record`).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
pub(super) fn record_arrived(status: i32) {
    let missing = status as isize == lichen_abi::err::ENOENT;
    // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
    let w = unsafe { WAITING.get() };
    if !core::mem::take(&mut w.on) {
        return;
    }
    let path = core::str::from_utf8(&w.path[..w.path_len as usize]).unwrap_or("");
    if status != 0 && !missing {
        return kreplyln!("fs err reason=pkg_rec_read");
    }
    // a registered app (it has a record, even a broken one) takes a signed package, never a raw image: the version
    // floor and the publisher rule live in the package path
    if fscmd::app_image(path).is_some() && !missing {
        return kreplyln!("fs err reason=registered");
    }
    match queue().begin_put(w.len, STAGE_LEN, path) {
        Ok(()) => kreplyln!("fs put ready len={}", w.len),
        Err(e) => kreplyln!("fs err reason={}", e.name()),
    }
}

/// One `pkg ...` line of the dev console (#640): the publisher words, and an app's info and removal.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
pub(crate) fn pkg_word(line: &str) {
    match pkgcmd::parse(line) {
        Err(reason) => kreplyln!("pkg err reason={reason}"),
        #[cfg(feature = "dev-pkgapp")]
        Ok(cmd @ (PkgCmd::AppInfo(_) | PkgCmd::AppRemove(_) | PkgCmd::AppForget(_))) => super::pkgapp::word(cmd),
        #[cfg(not(feature = "dev-pkgapp"))]
        Ok(PkgCmd::AppInfo(_) | PkgCmd::AppRemove(_) | PkgCmd::AppForget(_)) => {
            kreplyln!("pkg app err reason=not_in_image")
        }
        // the publisher words act on the production install job's own store (this boot's keys, never saved)
        Ok(cmd) => super::pkginstall::dev_word(cmd),
    }
}

/// One `fs ...` line of the dev console.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
pub(crate) fn command(line: &str) {
    if let Err(reason) = run(line) {
        kreplyln!("fs err reason={reason}");
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn run(line: &str) -> Result<(), &'static str> {
    let cmd = fscmd::parse(line)?;
    let (q, stage) = super::jobs::slot();
    // a new job needs a running fs to take it
    let starts =
        !matches!(cmd, FsCmd::Data { .. } | FsCmd::Commit(_) | FsCmd::Abort | FsCmd::Wipe(_) | FsCmd::Eject(_));
    if starts && super::blk::FS_PID.load(Acquire) == 0 {
        return Err("nofs");
    }
    let refused = Refusal::name;
    match cmd {
        FsCmd::Check { deep } => q.request(Job::Check, u32::from(deep), "").map_err(refused),
        FsCmd::Format(state) => q.request(Job::Format, state as u32, "").map_err(refused),
        FsCmd::Sum(path) => q.request(Job::Sum, 0, path).map_err(refused),
        FsCmd::Remove(path) => q.request(Job::Remove, 0, path).map_err(refused),
        FsCmd::Eject(on) => {
            super::blkdrv::set_ejected(on);
            kreplyln!("fs {} ok", if on { "eject" } else { "insert" });
            Ok(())
        }
        // the kernel writes it itself: fs sees the damage at its next boot or probe
        FsCmd::Wipe(state) => {
            // the one write that does not go through the job slot (#951)
            if q.card_held() {
                return Err("busy");
            }
            match super::blkdrv::svc().wipe(state) {
                Ok(()) => kreplyln!("fs wipe ok state={}", state_name(state)),
                Err(e) => kreplyln!("fs wipe err errno={e}"),
            }
            Ok(())
        }
        FsCmd::Put { len, path } => {
            if !stage_ready() {
                return Err("notready");
            }
            // an app's upload waits for its record (`begin_app_put`); its `fs put ready` comes from the serve pass
            if let Some(id) = fscmd::app_package(path).or_else(|| fscmd::app_image(path)) {
                return begin_app_put(id, len, path);
            }
            q.begin_put(len, STAGE_LEN, path).map_err(refused)?;
            kreplyln!("fs put ready len={len}");
            Ok(())
        }
        FsCmd::Append { len, path } => {
            if !stage_ready() {
                return Err("notready");
            }
            // an app image is installed whole (`put`, checked first), never in pieces
            if fscmd::app_image(path).is_some() {
                return Err("app_append");
            }
            q.begin_append(len, STAGE_LEN, path).map_err(refused)?;
            kreplyln!("fs append ready len={len}");
            Ok(())
        }
        FsCmd::Data { bytes, len, at } => {
            let off = match at {
                Some(at) => q.push_at(stage, at, &bytes[..len]),
                None => q.push(stage, &bytes[..len]),
            }
            .map_err(refused)?;
            kreplyln!("fs data ok off={off}");
            Ok(())
        }
        FsCmd::Commit(digest) => {
            let hash = |d: &[u8]| lichen_kcore::sha::sha256_parts(&[d]);
            let len = q.commit(staging(), &digest, hash).map_err(refused)?;
            validate(q, len)?;
            // the data is the job's now: `fs put ok|err` follows when fs has written it
            kreplyln!("fs commit ok len={len}");
            Ok(())
        }
        FsCmd::Abort => {
            if !q.abort() {
                return Err("busy");
            }
            kreplyln!("fs abort ok");
            Ok(())
        }
    }
}
