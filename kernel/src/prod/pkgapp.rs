//! The dev console's app words (#640), `pkg app info|remove|forget`: an installed app's record, and its removal. A
//! `dev-pkgapp` build only (#944): rarely used, and no dev image with a card has the KCOLD for it.
//!
//! Replies, one line each: `pkg app info id=<id> ...`, `pkg app remove|forget ok id=<id>`, or `... err reason=<r>`.
//!
//! Cold code (KCOLD, kernel/build.rs): a person typing. Core 0 only.
use super::jobs::{queue, stage_ready, Why};
use crate::global::Global;
use crate::kreplyln;
use core::sync::atomic::Ordering::Acquire;
use lichen_abi::apprec::{self, AppRecord, Part, MAX_LEN};
use lichen_abi::svc::blk::Job;
use lichen_kcore::appinstall::{self, Tombstone};
use lichen_kcore::ingress::Refusal;
use lichen_kcore::pkgcmd::PkgCmd;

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

/// Whether the finished job's `path` is this removal's file. Inlined into its cold caller: as a closure it was a resident
/// function of its own at opt-level z, calling straight into cold code (#959).
#[inline(always)]
fn mine(path: &str, id: &[u8], n: u8, part: Part) -> bool {
    // a `match`, not `is_ok_and`: the combinator's instance was resident in its own right
    match core::str::from_utf8(&id[..n as usize]) {
        Ok(id) => lichen_kcore::appinstall::is_step(path, id, part),
        Err(_) => false,
    }
}

/// A removal's put or remove finished: true, and the next step started. False for any other job.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
#[inline(never)]
pub(super) fn step_done(job: Job, status: i32) -> bool {
    // SAFETY: core 0 only (the console words and the serve pass); no other reference to this is live.
    let rem = unsafe { REMOVAL.get() };
    // the finished job must be the step the kernel started: its path says (a console job that slipped in is not ours)
    let path = queue().path();
    if job == Job::Put && rem.next == Todo::Tomb && mine(path, &rem.id, rem.id_len, Part::Rec)
        || job == Job::Remove && rem.next == Todo::Elf && mine(path, &rem.id, rem.id_len, Part::Elf)
        || job == Job::Remove && rem.next == Todo::Forget && mine(path, &rem.id, rem.id_len, Part::Rec)
    {
        remove_step(status);
        true
    } else {
        false
    }
}

/// The record `pkg app info|remove|forget` asked for has arrived (`status` 0) or failed.
#[cfg_attr(feature = "kcold", unsafe(link_section = ".kcold.text"))]
pub(super) fn record_arrived(why: Why, status: i32) {
    let missing = status as isize == lichen_abi::err::ENOENT;
    match why {
        Why::Info => info_reply(status, missing),
        _ => removal_start(why, status, missing),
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
pub(super) fn word(cmd: PkgCmd<'_>) {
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
