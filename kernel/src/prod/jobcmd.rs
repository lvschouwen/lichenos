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
use lichen_abi::apprec::{self, AppRecord, Part, MAX_LEN};
use lichen_abi::svc::blk::Job;
use lichen_abi::svc::fs::Volume;
use lichen_kcore::appinstall::{self, Tombstone};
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

/// A remove in progress: the tombstone record, then the ELF (or `pkg app forget`'s one remove).
struct Removal {
    next: Todo,
    id: [u8; lichen_abi::svc::blk::APP_MAX],
    id_len: u8,
}

/// What a removal does next; `None` is the zero value, so the static stays in .bss.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Todo {
    None,
    /// The record is being read for `pkg app remove` / `pkg app forget`.
    ReadRemove,
    ReadForget,
    /// The tombstone's put is in flight, then the ELF's remove.
    Tomb,
    Elf,
    /// `pkg app forget`'s remove of the record.
    Forget,
}

static REMOVAL: Global<Removal> =
    Global::new(Removal { next: Todo::None, id: [0; lichen_abi::svc::blk::APP_MAX], id_len: 0 });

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
    // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
    let rem = unsafe { REMOVAL.get() };
    // the finished job must be the step the kernel started: its path says (a console job that slipped in is not ours)
    let path = queue().path();
    let mine = |id: &[u8], n: u8, part| {
        core::str::from_utf8(&id[..n as usize]).is_ok_and(|id| lichen_kcore::appinstall::is_step(path, id, part))
    };
    // an uploaded package is on the card: the production install job takes it from there (#864)
    if job == Job::Put
        && status == 0
        && let Some(id) = fscmd::app_package(path)
    {
        super::pkginstall::begin_dev(id);
    }
    if job == Job::Put && rem.next == Todo::Tomb && mine(&rem.id, rem.id_len, Part::Rec)
        || job == Job::Remove && rem.next == Todo::Elf && mine(&rem.id, rem.id_len, Part::Elf)
        || job == Job::Remove && rem.next == Todo::Forget && mine(&rem.id, rem.id_len, Part::Rec)
    {
        remove_step(status);
        true
    } else {
        false
    }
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

/// A record read the console asked for has arrived (`status` 0) or failed (the record is `jobs::record`).
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn record_arrived(why: Why, status: i32) {
    let missing = status as isize == lichen_abi::err::ENOENT;
    match why {
        Why::Info => info_reply(status, missing),
        Why::Remove | Why::Forget => removal_start(why, status, missing),
        _ => put_ready(status, missing),
    }
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn put_ready(status: i32, missing: bool) {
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

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn info_reply(status: i32, missing: bool) {
    // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
    let w = unsafe { REMOVAL.get() };
    let id = core::str::from_utf8(&w.id[..w.id_len as usize]).unwrap_or("");
    if status != 0 && !missing {
        return kreplyln!("pkg app info err reason=rec_read");
    }
    match super::jobs::record().map(AppRecord::decode) {
        None => kreplyln!("pkg app info id={id} record=none"),
        Some(Err(_)) => kreplyln!("pkg app info id={id} record=bad"),
        Some(Ok(r)) => kreplyln!(
            "pkg app info id={id} phase={} version={} floor={} title={} elf_len={} caps={:#x} services={:#x} heap={} \
             heap_block={} shm={} handles={} cpu_permille={}",
            match r.phase {
                apprec::Phase::Installed => "installed",
                apprec::Phase::Installing => "installing",
                apprec::Phase::Removed => "removed",
            },
            r.version,
            r.floor,
            r.title,
            r.elf_len,
            r.grants.caps,
            r.grants.services,
            r.grants.limits.heap_max,
            r.grants.heap_block,
            r.grants.limits.shm_max,
            r.grants.limits.handles,
            r.grants.limits.cpu_permille
        ),
    }
    // the ELF's own length and CRC (`fs sum ok len=.. crc=..`, or `err` when it is gone: a dangling record)
    let mut dest = [0u8; lichen_abi::svc::blk::JOB_PATH_MAX];
    if let Some(n) = appinstall::elf_path(id, &mut dest) {
        let _ = queue().request(Job::Sum, 0, core::str::from_utf8(&dest[..n]).unwrap_or(""));
    }
}

/// A removal's previous step finished with `status`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn remove_step(status: i32) {
    // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
    let rem = unsafe { REMOVAL.get() };
    let next = rem.next;
    let id = core::str::from_utf8(&rem.id[..rem.id_len as usize]).unwrap_or("");
    // a file that was not there is as good as removed (a remove that was cut is finished by running it again); the
    // tombstone's own write has to work
    let gone = status as isize == lichen_abi::err::ENOENT && next != Todo::Tomb;
    if status != 0 && !gone {
        rem.next = Todo::None;
        return kreplyln!("pkg app remove err errno={status} id={id}");
    }
    if next == Todo::Tomb {
        rem.next = Todo::Elf;
        remove_part(id, Part::Elf);
    } else {
        rem.next = Todo::None;
        let verb = if next == Todo::Forget { "forget" } else { "remove" };
        super::appsecrets::removed(id);
        kreplyln!("pkg app {verb} ok id={id}");
    }
}

/// The record `pkg app remove` / `forget` asked for arrived. Remove writes the tombstone first (the floor must outlive
/// the app) and then deletes the ELF; forget clears a tombstone (or a record nothing can read) from the dev console.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn removal_start(why: Why, status: i32, missing: bool) {
    // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
    let rem = unsafe { REMOVAL.get() };
    let id = core::str::from_utf8(&rem.id[..rem.id_len as usize]).unwrap_or("");
    let verb = if why == Why::Forget { "forget" } else { "remove" };
    rem.next = Todo::None;
    if status != 0 && !missing {
        return kreplyln!("pkg app {verb} err reason=rec_read id={id}");
    }
    let rec = super::jobs::record();
    if why == Why::Forget {
        // a record that reads and says anything but Removed is an app: remove it first
        let is_tomb = rec.map(AppRecord::decode).is_none_or(|r| r.map_or(true, |r| r.phase == apprec::Phase::Removed));
        if missing || !is_tomb {
            return kreplyln!("pkg app forget err reason=not_removed id={id}");
        }
        rem.next = Todo::Forget;
        return remove_part(id, Part::Rec);
    }
    let mut t = [0u8; MAX_LEN];
    match lichen_kcore::appinstall::tombstone(rec, &mut t) {
        Tombstone::BadRecord => kreplyln!("pkg app remove err reason=rec_bad id={id}: pkg app forget clears it"),
        Tombstone::ElfOnly => {
            rem.next = Todo::Elf;
            remove_part(id, Part::Elf);
        }
        Tombstone::Write(n) => {
            rem.next = Todo::Tomb;
            if let Err(why) = put_tombstone(id, &t[..n]) {
                rem.next = Todo::None;
                kreplyln!("pkg app remove err reason={why} id={id}");
            }
        }
    }
}

/// Stage the tombstone record and start its put.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn put_tombstone(id: &str, bytes: &[u8]) -> Result<(), &'static str> {
    let mut dest = [0u8; lichen_abi::svc::blk::JOB_PATH_MAX];
    let n = apprec::path(id, apprec::REC_FILE, &mut dest).ok_or("pkg_path")?;
    let path = core::str::from_utf8(&dest[..n]).map_err(|_| "pkg_path")?;
    // the slot is reserved before the first byte is copied: a job holding the staging memory (an install's question, an
    // update window) is refused with its bytes untouched (#912)
    let (q, staging) = super::jobs::slot();
    q.stage_bytes(staging, path, bytes, |d| lichen_kcore::sha::sha256_parts(&[d])).map(drop).map_err(Refusal::name)
}

#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
fn remove_part(id: &str, part: Part) {
    let mut dest = [0u8; lichen_abi::svc::blk::JOB_PATH_MAX];
    let n = match part {
        Part::Elf => appinstall::elf_path(id, &mut dest),
        Part::Rec => apprec::path(id, apprec::REC_FILE, &mut dest),
    };
    let path = n.and_then(|n| core::str::from_utf8(&dest[..n]).ok()).unwrap_or("");
    if let Err(e) = queue().request_step(Job::Remove, path) {
        // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
        unsafe { REMOVAL.get() }.next = Todo::None;
        kreplyln!("pkg app remove err reason={} id={id}", e.name());
    }
}

/// `pkg app info|remove <id>`.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
fn app_word(cmd: PkgCmd<'_>) {
    if super::blk::FS_PID.load(Acquire) == 0 || !stage_ready() {
        return kreplyln!("pkg app err reason=nofs");
    }
    // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
    let rem = unsafe { REMOVAL.get() };
    if rem.next != Todo::None {
        return kreplyln!("pkg app err reason=busy");
    }
    match cmd {
        PkgCmd::AppInfo(id) => {
            if let Err(e) = super::jobs::read_record(id, Why::Info) {
                return kreplyln!("pkg app info err reason={}", e.name());
            }
            rem.id[..id.len()].copy_from_slice(id.as_bytes());
            rem.id_len = id.len() as u8;
        }
        PkgCmd::AppRemove(id) if super::sdapps::running(id) => kreplyln!("pkg app remove err reason=running id={id}"),
        PkgCmd::AppRemove(id) | PkgCmd::AppForget(id) => {
            let (why, next) = if matches!(cmd, PkgCmd::AppForget(_)) {
                (Why::Forget, Todo::ReadForget)
            } else {
                (Why::Remove, Todo::ReadRemove)
            };
            if let Err(e) = super::jobs::read_record(id, why) {
                return kreplyln!("pkg app err reason={}", e.name());
            }
            rem.id[..id.len()].copy_from_slice(id.as_bytes());
            rem.id_len = id.len() as u8;
            rem.next = next;
        }
        _ => {}
    }
}

/// One `pkg ...` line of the dev console (#640): the publisher words, and an app's info and removal.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
pub(crate) fn pkg_word(line: &str) {
    match pkgcmd::parse(line) {
        Err(reason) => kreplyln!("pkg err reason={reason}"),
        Ok(cmd @ (PkgCmd::AppInfo(_) | PkgCmd::AppRemove(_) | PkgCmd::AppForget(_))) => app_word(cmd),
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
